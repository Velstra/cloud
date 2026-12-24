//! Bringing a guest back after its node stops answering.
//!
//! ## The only thing that makes this safe
//!
//! A node that has gone quiet is not a node that has stopped. It may be
//! unreachable and still running every guest it holds — a switch failed, a
//! kernel is paging, the control plane's own network is down. Starting those
//! guests somewhere else then produces two of each, both writing to the same
//! shared volume, and the filesystem does not survive that. It is the failure
//! that turns an outage into a restore from backup.
//!
//! The agent attempts to stop its guests on loss of contact, but its own
//! process may be dead. Silence therefore never proves a successful fence.
//! Recovery additionally requires an operator to fence the machine externally
//! and set `velstra.io/fenced-heartbeat` to its last reported heartbeat in
//! milliseconds. The confirmation expires as soon as another heartbeat lands.
//! Keep the machine powered off or isolated until its old workloads are
//! reconciled. The deadline and margin remain minimum waiting periods.
//!
//! ## Why this is not the scheduler re-placing things
//!
//! The scheduler never re-places a guest: `needs_placement` asks whether
//! `spec.node` is empty, and a placed guest's is not. Recovery does not break
//! that rule, it *uses* it — the recovery controller clears `spec.node`, and
//! the scheduler then does what it always does with an unplaced guest. One
//! deliberate act, by one controller, that turns into ordinary placement.

use serde::{Deserialize, Serialize};

use crate::{
    meta::{ConditionStatus, Timestamp, condition},
    resources::{Instance, Node},
};

/// How long a node may fail to report before it stops its own guests.
///
/// Zero means it does not fence, and a node that does not fence is never
/// recovered from. Not a default anybody should stumble into, which is why the
/// refusal names it.
pub const DEFAULT_FENCE_AFTER_S: u32 = 60;

/// On an instance: the nodes it was taken from because they were fenced,
/// separated by commas.
///
/// A dead node cannot let go of a guest, and nobody else may write its status.
/// So the record of who holds the guest would go on naming a machine that is
/// down, and the node the guest was given to could never claim it. This label
/// says that the entry does not count any more. It is written in the same
/// update that takes the guest away from the node.
///
/// It also says that whatever such a node still runs of the guest is an old
/// copy, to be ended. So a name has to go before the guest may come back to that
/// node: see [`crate::handover::is_free_of_the_old_copy`].
pub const FENCED_FROM_LABEL: &str = "velstra.io/fenced-from";

/// Whether this node's hold on an object ended with its fencing.
///
/// Never while the object is still assigned to it: a node that comes back and
/// is given the guest again holds it like any other.
pub fn taken_from(
    labels: &std::collections::BTreeMap<String, String>,
    assigned: Option<&str>,
    owner: &str,
) -> bool {
    assigned != Some(owner) && fenced_from(labels).any(|node| node == owner)
}

/// The nodes named by [`FENCED_FROM_LABEL`], in the order they were lost.
pub fn fenced_from(
    labels: &std::collections::BTreeMap<String, String>,
) -> impl Iterator<Item = &str> {
    labels
        .get(FENCED_FROM_LABEL)
        .into_iter()
        .flat_map(|nodes| nodes.split(','))
        .filter(|node| !node.is_empty())
}

/// Add a node to [`FENCED_FROM_LABEL`], as the last one lost.
pub fn mark_fenced_from(labels: &mut std::collections::BTreeMap<String, String>, node: &str) {
    let others = fenced_from(labels).filter(|n| *n != node);
    let nodes: Vec<&str> = others.chain([node]).collect();
    let nodes = nodes.join(",");
    labels.insert(FENCED_FROM_LABEL.to_string(), nodes);
}

/// Take a node out of [`FENCED_FROM_LABEL`], and the label away with the last.
pub fn unmark_fenced_from(labels: &mut std::collections::BTreeMap<String, String>, node: &str) {
    let left: Vec<&str> = fenced_from(labels).filter(|n| *n != node).collect();
    if left.is_empty() {
        labels.remove(FENCED_FROM_LABEL);
    } else {
        let left = left.join(",");
        labels.insert(FENCED_FROM_LABEL.to_string(), left);
    }
}

/// How much longer than the node's own deadline the control plane waits.
///
/// Additional time for delayed reports and reconciliation. Elapsed time is
/// not proof that guests stopped; independent fencing confirmation is required.
pub const RECOVERY_MARGIN_S: u32 = 60;

pub const FENCED_HEARTBEAT_LABEL: &str = "velstra.io/fenced-heartbeat";

/// Only a cell operator can edit node metadata. A fresh report invalidates
/// the confirmation; a timestamp from a previous outage cannot authorize this one.
pub fn confirmed_heartbeat(
    labels: &std::collections::BTreeMap<String, String>,
) -> Option<Timestamp> {
    labels
        .get(FENCED_HEARTBEAT_LABEL)?
        .parse::<u64>()
        .ok()
        .filter(|t| *t > 0)
        .map(Timestamp)
}

/// What an instance's operator wants done if its node stops answering.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnNodeLoss {
    /// Nothing. The guest stays where it is and comes back when its node does.
    ///
    /// The default, and not out of caution alone: a guest whose disk is local
    /// to that machine has nothing to come back *to* elsewhere, and starting an
    /// empty copy of it under the same name would be worse than leaving it
    /// down.
    #[default]
    Leave,
    /// Start it on another node.
    ///
    /// Only for a guest whose storage every node can reach. A guest on local
    /// storage that is "recovered" elsewhere is a new, empty machine wearing a
    /// familiar name — which is how somebody restores from backup on top of
    /// data that was never lost.
    Restart,
}

/// Why a guest cannot be brought back.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotRecoverable {
    /// Its operator did not ask for this.
    #[error("its policy is to leave it where it is")]
    PolicyIsLeave,
    /// The minimum quiet period has not elapsed.
    #[error(
        "{node} was last heard from {quiet_s}s ago; recovery requires at least {need_s}s of silence and external fencing confirmation"
    )]
    NotQuietLongEnough {
        node: String,
        quiet_s: u64,
        need_s: u64,
    },
    /// Recovery was not enabled by configuring a fencing deadline.
    #[error(
        "{node} has no fencing deadline configured; enable one and confirm independent fencing \
         before recovery, or move this guest by hand after fencing the machine"
    )]
    NodeDoesNotFence { node: String },
    /// It holds hardware that only exists on that machine.
    #[error("it holds {devices}, which exist only on {node}")]
    HoldsDevices { node: String, devices: String },
    /// It is not running, so there is nothing to bring back.
    #[error("it is not running")]
    NotRunning,
    #[error(
        "{node} has no external fencing confirmation for its last heartbeat; fence the host and set velstra.io/fenced-heartbeat before recovery"
    )]
    FenceNotConfirmed { node: String },
}

/// One node, as this decision sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeView {
    pub name: String,
    /// When it last managed to report.
    pub last_heartbeat: Timestamp,
    /// How long it may go without reporting before it stops its own guests.
    /// Zero means it does not.
    pub fence_after_s: u32,
    /// Whether it currently says it is ready. A node that is reporting and
    /// says it is *not* ready is a different problem — a drained node, a node
    /// with a broken datapath — and is not what this is for.
    pub ready: bool,
    pub fenced_heartbeat: Option<Timestamp>,
}

impl NodeView {
    pub fn of(node: &Node) -> Self {
        Self {
            name: node.meta.name.to_string(),
            last_heartbeat: node.status.last_heartbeat,
            fence_after_s: node.spec.fence_after_s,
            ready: condition(&node.status.conditions, "Ready")
                .is_some_and(|c| c.status == ConditionStatus::True),
            fenced_heartbeat: confirmed_heartbeat(&node.meta.labels),
        }
    }
}

/// One guest, as this decision sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuestView {
    pub name: String,
    pub on_node_loss: OnNodeLoss,
    /// Whether the last thing anybody heard was that it was running.
    pub was_running: bool,
    /// PCI addresses it holds, which exist only on the machine it is on.
    pub devices: Vec<String>,
    pub deleting: bool,
}

/// What the node of this guest does with it when it loses contact, as far as it
/// has said so. `None` if it has not.
///
/// Not what the spec says: that can have been changed since the node last read
/// it. Recovery does not ask for it, because the machine is off by then. It is
/// what somebody can see before they rely on a node that ends its guests by
/// itself. So a node says that it leaves a guest running before it does, and that
/// it stops one only once it has kept that for itself.
pub fn policy_on_the_node(instance: &Instance) -> Option<OnNodeLoss> {
    if instance.status.node != instance.spec.node {
        // It has not taken it yet, and stops what it knows nothing about.
        return Some(OnNodeLoss::Restart);
    }
    instance.status.on_node_loss
}

/// Whether this guest may be brought back somewhere else.
///
/// Every refusal is a different action for whoever reads it, which is why they
/// are separate: "wait", "change the policy", "set up fencing", and "this one
/// can never move" are four different afternoons.
pub fn may_recover(
    guest: &GuestView,
    node: &NodeView,
    now: Timestamp,
    margin_s: u32,
) -> Result<(), NotRecoverable> {
    if guest.deleting || !guest.was_running {
        return Err(NotRecoverable::NotRunning);
    }
    if guest.on_node_loss != OnNodeLoss::Restart {
        return Err(NotRecoverable::PolicyIsLeave);
    }
    if !guest.devices.is_empty() {
        return Err(NotRecoverable::HoldsDevices {
            node: node.name.clone(),
            devices: guest.devices.join(", "),
        });
    }
    if node.fence_after_s == 0 {
        return Err(NotRecoverable::NodeDoesNotFence {
            node: node.name.clone(),
        });
    }
    // Saturating: a heartbeat from the future is a clock that disagrees with
    // itself, and it reads as "heard from just now" — which delays recovery
    // rather than hurrying it. That is the safe direction.
    let quiet_ms = now.0.saturating_sub(node.last_heartbeat.0);
    let need_ms = (u64::from(node.fence_after_s) + u64::from(margin_s)) * 1000;
    if quiet_ms < need_ms {
        return Err(NotRecoverable::NotQuietLongEnough {
            node: node.name.clone(),
            quiet_s: quiet_ms / 1000,
            need_s: need_ms / 1000,
        });
    }
    if node.fenced_heartbeat != Some(node.last_heartbeat) || node.last_heartbeat.0 == 0 {
        return Err(NotRecoverable::FenceNotConfirmed {
            node: node.name.clone(),
        });
    }
    Ok(())
}

/// Whether the fencing deadline has elapsed. This is an alert threshold,
/// not authorization to recover a guest; `may_recover` also requires confirmation.
///
/// The same arithmetic [`may_recover`] uses, on its own so a console can say
/// "node-b is being recovered from" without having to ask about a guest.
pub fn is_fenced(node: &NodeView, now: Timestamp, margin_s: u32) -> bool {
    node.fence_after_s > 0
        && now.0.saturating_sub(node.last_heartbeat.0)
            >= (u64::from(node.fence_after_s) + u64::from(margin_s)) * 1000
}

/// Whether *this* agent should stop the guests it holds.
///
/// Run on the node, against its own clock and its own last successful report.
/// It asks nothing of anybody: a node that cannot reach the control plane
/// cannot be told to fence, which is exactly the situation this is for.
///
/// The deadline is the node's own, without the margin — the margin belongs to
/// the control plane, which must wait *longer* than this so that by the time it
/// acts, this has already happened.
pub fn should_self_fence(fence_after_s: u32, last_report: Timestamp, now: Timestamp) -> bool {
    fence_after_s > 0 && now.0.saturating_sub(last_report.0) >= u64::from(fence_after_s) * 1000
}

/// How often a node looks whether its deadline is over, besides at the deadline
/// itself. Also how long a guest can run that appears later than that.
pub const DEADLINE_CHECK_MS: u64 = 500;

/// How long an agent that was started after its node's deadline had passed gets
/// to be heard.
pub const START_GRACE_MS: u64 = 15_000;

/// Whether an agent that has just been started may try to be heard once more
/// before it stops its guests, although the deadline is over.
///
/// It was away for longer than the deadline, and one write that is refused is
/// not an outage. This is only so for as long as nobody may have acted: the
/// control plane waits [`RECOVERY_MARGIN_S`] longer than the deadline, and half
/// of that stays for the difference between two clocks and for stopping.
pub fn may_try_again(
    fence_after_s: u32,
    last_report: Timestamp,
    started: Timestamp,
    now: Timestamp,
) -> bool {
    let until = u64::from(fence_after_s) * 1000 + u64::from(RECOVERY_MARGIN_S) * 1000 / 2;
    // One that was heard since it was started has had that moment.
    started > last_report
        && now.0.saturating_sub(last_report.0) < until
        && now.0.saturating_sub(started.0) < START_GRACE_MS
}

/// The condition a node puts on itself while it does not know whether its
/// guests are still its own, and the reason it gives.
///
/// Its `last_transition` is the moment the doubt began. It is stored, and not
/// only kept by the agent, because the heartbeat written beside it wipes out
/// the silence that caused it: an agent that is restarted once more would find
/// a node that was heard from a moment ago.
pub const GUESTS_KNOWN: &str = "GuestsKnown";
pub const OWNERSHIP_UNKNOWN: &str = "OwnershipUnknown";

/// Whether a node that was last heard from at `heard` may have lost guests to
/// another node since.
///
/// Counted without the margin, so that it is true well before the control plane
/// may act. A node without a deadline is never recovered from by the control
/// plane, and an operator who fences it can still give its guests away; the
/// default stands in. A moment in the future is a clock that is wrong, and says
/// nothing about how long the silence was.
pub fn silence_may_have_cost_guests(fence_after_s: u32, heard: Timestamp, now: Timestamp) -> bool {
    let deadline_s = match fence_after_s {
        0 => DEFAULT_FENCE_AFTER_S,
        set => set,
    };
    now.0.saturating_sub(heard.0) >= u64::from(deadline_s) * 1000
        || heard.0 > now.0.saturating_add(u64::from(RECOVERY_MARGIN_S) * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_agent_gets_a_moment_to_be_heard_and_only_while_nobody_may_act() {
        let again = |started_s, now_s| {
            may_try_again(60, Timestamp(HEARD), now_after(started_s), now_after(now_s))
        };
        assert!(again(70, 70));
        assert!(again(70, 84));
        assert!(!again(70, 85), "the moment is over");
        assert!(again(89, 89));
        assert!(!again(89, 90), "too close to what the control plane may do");
        assert!(!again(600, 600));
        assert!(!again(0, 61), "it has been trying all the time");
        let heard = Timestamp(HEARD);
        assert!(
            !may_try_again(5, heard, heard, now_after(5)),
            "it was heard"
        );
    }

    /// Everything between the deadline and the end of the last guest, at its
    /// longest: an agent that is started again just before its last moment to be
    /// heard, and only then looks and kills.
    #[test]
    fn the_last_guest_has_ended_well_before_the_margin_has() {
        // `RestartSec` of the agent's unit.
        const RESTART_MS: u64 = 5_000;
        // A killed process gives back the memory of its guest before it is gone.
        const KILLED_MS: u64 = 10_000;
        // Two clocks that are kept in step differ by far less.
        const CLOCKS_MS: u64 = 10_000;

        let margin_ms = u64::from(RECOVERY_MARGIN_S) * S;
        let last_try_ms = (0..=margin_ms)
            .rev()
            .find(|late| {
                let now = Timestamp(HEARD + 60 * S + late);
                may_try_again(60, Timestamp(HEARD), now, now)
            })
            .unwrap();
        let worst_ms = last_try_ms + RESTART_MS + DEADLINE_CHECK_MS + KILLED_MS;
        assert!(worst_ms + CLOCKS_MS <= margin_ms, "{worst_ms} ms");
    }

    #[test]
    fn a_long_silence_or_a_wrong_clock_may_have_cost_guests() {
        let lost = |fence_after_s, after_s| {
            silence_may_have_cost_guests(fence_after_s, Timestamp(HEARD), now_after(after_s))
        };
        assert!(!lost(30, 29));
        assert!(lost(30, 30));
        assert!(!lost(0, 59), "no deadline is not a deadline of nothing");
        assert!(lost(0, 60));
        let wrong = Timestamp(HEARD + 61 * S);
        assert!(silence_may_have_cost_guests(60, wrong, Timestamp(HEARD)));
    }

    const S: u64 = 1000;

    /// A node whose last report was at [`HEARD`]. How long ago that was is
    /// `now_after`'s business — one moving part per check, rather than two
    /// that have to be kept in step.
    const HEARD: u64 = 1_000_000;

    fn node(fence_after_s: u32) -> NodeView {
        NodeView {
            name: "nodes/node-b".into(),
            last_heartbeat: Timestamp(HEARD),
            fence_after_s,
            ready: false,
            fenced_heartbeat: Some(Timestamp(HEARD)),
        }
    }

    /// The moment `quiet_s` seconds after that node was last heard from.
    fn now_after(quiet_s: u64) -> Timestamp {
        Timestamp(HEARD + quiet_s * S)
    }

    fn guest() -> GuestView {
        GuestView {
            name: "projects/p1/instances/i1".into(),
            on_node_loss: OnNodeLoss::Restart,
            was_running: true,
            devices: Vec::new(),
            deleting: false,
        }
    }

    /// The whole safety argument, as arithmetic: the control plane waits longer
    /// than the node's own deadline.
    #[test]
    fn the_control_plane_waits_longer_than_the_node_stops_itself() {
        let n = node(60);

        // The node has stopped its guests by 60s. The control plane has not
        // acted yet, and that gap is the margin.
        assert!(should_self_fence(60, n.last_heartbeat, now_after(60)));
        assert!(matches!(
            may_recover(&guest(), &n, now_after(60), 60),
            Err(NotRecoverable::NotQuietLongEnough { .. })
        ));

        // At 120s both agree.
        assert!(should_self_fence(60, n.last_heartbeat, now_after(120)));
        assert_eq!(may_recover(&guest(), &n, now_after(120), 60), Ok(()));
    }

    /// A node that does not fence is never recovered from, however long it has
    /// been quiet.
    ///
    /// The refusal that keeps the feature honest. "Unreachable" and "stopped"
    /// are different statements, and treating the first as the second is how
    /// two guests come to write to one volume.
    #[test]
    fn a_node_that_does_not_fence_is_never_recovered_from() {
        let n = node(0);
        let Err(NotRecoverable::NodeDoesNotFence { .. }) =
            may_recover(&guest(), &n, now_after(86_400), 60)
        else {
            panic!("a guest was recovered from a node that never stops its own");
        };
        assert!(!is_fenced(&n, now_after(86_400), 60));

        // And the sentence offers the two things that do work.
        let said = NotRecoverable::NodeDoesNotFence {
            node: "nodes/node-b".into(),
        }
        .to_string();
        assert!(said.contains("fencing deadline"), "{said}");
        assert!(said.contains("by hand"), "{said}");
    }

    #[test]
    fn a_guest_whose_policy_is_leave_stays_where_it_is() {
        let mut g = guest();
        g.on_node_loss = OnNodeLoss::Leave;
        assert_eq!(
            may_recover(&g, &node(60), now_after(600), 60),
            Err(NotRecoverable::PolicyIsLeave)
        );
    }

    #[test]
    fn silence_and_a_confirmation_for_an_older_heartbeat_do_not_authorize_recovery() {
        let mut n = node(60);
        for confirmation in [None, Some(Timestamp(HEARD - 1))] {
            n.fenced_heartbeat = confirmation;
            assert!(matches!(
                may_recover(&guest(), &n, now_after(600), 60),
                Err(NotRecoverable::FenceNotConfirmed { .. })
            ));
        }
    }

    /// A guest holding hardware cannot be recovered, and the refusal says what
    /// it holds.
    ///
    /// The device exists on that machine and nowhere else. Starting the guest
    /// elsewhere would produce one that is missing the accelerator it was built
    /// around, which is worse than one that is down and says so.
    #[test]
    fn a_guest_holding_hardware_is_not_recovered_elsewhere() {
        let mut g = guest();
        g.devices = vec!["0000:41:00.0".into()];
        let Err(NotRecoverable::HoldsDevices { devices, .. }) =
            may_recover(&g, &node(60), now_after(600), 60)
        else {
            panic!("a guest holding a PCI device was recovered onto another machine");
        };
        assert_eq!(devices, "0000:41:00.0");
    }

    #[test]
    fn a_guest_that_was_not_running_has_nothing_to_bring_back() {
        let mut g = guest();
        g.was_running = false;
        assert_eq!(
            may_recover(&g, &node(60), now_after(600), 60),
            Err(NotRecoverable::NotRunning)
        );

        let mut going = guest();
        going.deleting = true;
        assert_eq!(
            may_recover(&going, &node(60), now_after(600), 60),
            Err(NotRecoverable::NotRunning)
        );
    }

    /// A heartbeat from the future delays recovery rather than hurrying it.
    #[test]
    fn a_clock_that_disagrees_with_itself_delays_rather_than_hurries() {
        let mut ahead = node(60);
        ahead.last_heartbeat = Timestamp(2_000_000);
        assert!(matches!(
            may_recover(&guest(), &ahead, now_after(600), 60),
            Err(NotRecoverable::NotQuietLongEnough { .. })
        ));
        assert!(!is_fenced(&ahead, now_after(600), 60));
    }

    /// An agent that has just reported does not fence itself.
    #[test]
    fn an_agent_that_is_being_heard_keeps_its_guests() {
        assert!(!should_self_fence(60, Timestamp(HEARD), now_after(0)));
        assert!(!should_self_fence(60, Timestamp(HEARD), now_after(59)));
        assert!(should_self_fence(60, Timestamp(HEARD), now_after(60)));
        // Fencing off means never.
        assert!(!should_self_fence(0, Timestamp(HEARD), now_after(99_999)));
    }

    /// The refusal says how long is left, because "not yet" without a number
    /// is a thing somebody refreshes rather than waits for.
    #[test]
    fn waiting_says_how_long_is_left() {
        let Err(NotRecoverable::NotQuietLongEnough {
            quiet_s, need_s, ..
        }) = may_recover(&guest(), &node(60), now_after(30), 60)
        else {
            panic!("a guest was recovered thirty seconds in");
        };
        assert_eq!(quiet_s, 30);
        assert_eq!(need_s, 120);
    }

    #[test]
    fn a_guest_can_have_been_taken_from_several_nodes() {
        let mut labels = std::collections::BTreeMap::new();
        let named = |labels: &_| fenced_from(labels).map(String::from).collect::<Vec<_>>();
        assert!(named(&labels).is_empty());
        for node in ["a", "b", "a"] {
            mark_fenced_from(&mut labels, node);
        }
        assert_eq!(named(&labels), ["b", "a"], "the last one lost is last");
        assert!(taken_from(&labels, Some("c"), "a"));
        assert!(taken_from(&labels, None, "b"));
        assert!(
            !taken_from(&labels, Some("b"), "b"),
            "it was given it again"
        );
        assert!(!taken_from(&labels, Some("c"), "c"));
        unmark_fenced_from(&mut labels, "b");
        assert_eq!(named(&labels), ["a"]);
        unmark_fenced_from(&mut labels, "a");
        assert!(labels.is_empty(), "and nothing is left of it");
    }
}
