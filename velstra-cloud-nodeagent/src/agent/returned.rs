//! Whether the guests on this machine are still this node's.
//!
//! A node nobody has heard from for long enough can lose its guests: an
//! operator confirms that the machine is off, and the control plane starts them
//! on another node. If the machine was not off after all, or comes back with
//! its guests running, there are two copies of each on one disk, and only the
//! cell can tell this node so.
//!
//! So being heard again is not enough for such a node. Until it has read whose
//! its guests are, it starts nothing, it says so on its own object, and the
//! deadline by which a node stops its guests goes on running for them. What
//! cannot be read about a single guest keeps only that one in doubt.
//!
//! An agent that is restarted without such a silence has nothing to doubt. It
//! has to be so: otherwise one object nobody can read would stop guests on
//! every node of a cell that is being upgraded.

use std::{collections::BTreeSet, path::PathBuf, sync::Mutex};

use velstra_cloud_model::{
    ha::{self, OnNodeLoss},
    meta::{Condition, ConditionStatus, Timestamp, condition, set_condition},
    recovery,
    resources::{Instance, InstanceState, Node},
};

use super::{
    Agent,
    known::listing,
    reading::CellView,
    remembered::{Doubt, Record, Remembered},
};
use crate::{
    clock::{self, Moment},
    host::HostState,
};

/// What this agent makes of its guests.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Standing {
    /// It has not seen its own node object yet, and so not how long the node
    /// was away.
    Unasked,
    /// They are its own, as far as it was read. With the heartbeat the cell had
    /// stored at that moment: a confirmation that the node was fenced at it has
    /// been dealt with.
    Known {
        heartbeat: Timestamp,
    },
    Doubted(Doubt),
}

pub(super) struct Returned {
    standing: Mutex<Standing>,
    remembered: Remembered,
    /// When this agent was started, which is when it began to ask.
    started: Mutex<Moment>,
    /// The guests that ran here when this pass looked, for what is said about
    /// them. Nothing until the first one has.
    running: Mutex<Option<BTreeSet<String>>>,
    /// Those of them that would not be ended at the deadline, and since the pass
    /// before.
    endless: Mutex<(BTreeSet<Endless>, BTreeSet<Endless>)>,
    /// And those that something here was waiting for, or taking in.
    arriving: Mutex<BTreeSet<String>>,
}

/// A guest that would run on after the deadline, and why.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Endless {
    NotFound(String),
    OutOfReach(String),
}

/// In one sentence for each reason, with the guests it is about.
fn why_not_ended(guests: &BTreeSet<Endless>) -> Option<(&'static str, String)> {
    let (mut unfound, mut out_of_reach) = (BTreeSet::new(), BTreeSet::new());
    for guest in guests {
        match guest {
            Endless::NotFound(name) => unfound.insert(name.clone()),
            Endless::OutOfReach(name) => out_of_reach.insert(name.clone()),
        };
    }
    let mut why = Vec::new();
    if !out_of_reach.is_empty() {
        why.push(format!(
            "the kernel of this node cannot end a control group at once (there is no \
             cgroup.kill, which Linux has from 5.14 on), so these guests would not be ended at \
             the fencing deadline: {}",
            listing(&out_of_reach)
        ));
    }
    if !unfound.is_empty() {
        why.push(format!(
            "these guests run and are not found among the control groups of this node's guests, \
             so they would not be ended at the fencing deadline: {}",
            listing(&unfound)
        ));
    }
    let reason = match out_of_reach.is_empty() {
        true => "NotFound",
        false => "CannotBeKilled",
    };
    (!why.is_empty()).then(|| (reason, why.join("; ")))
}

impl Returned {
    pub fn new(file: Option<PathBuf>, cell: &str, node: &str) -> Self {
        Self {
            standing: Mutex::new(Standing::Unasked),
            remembered: Remembered::open(file, cell, node),
            started: Mutex::new(Moment::now()),
            running: Mutex::default(),
            endless: Mutex::default(),
            arriving: Mutex::default(),
        }
    }

    pub fn remembered(&self) -> Record {
        self.remembered.get()
    }

    /// When this node was last heard from, as far as it is known before anybody
    /// was asked, and otherwise when this agent was started.
    pub fn last_heard(&self) -> Moment {
        let record = self.remembered();
        let known = record.heartbeat.0 > 0;
        let at = known.then(|| sent_at(&record, record.heartbeat));
        at.map_or(self.started(), |at| at.min(self.started()))
    }

    fn standing(&self) -> Standing {
        self.standing
            .lock()
            .expect("the value is never poisoned")
            .clone()
    }

    fn becomes(&self, next: Standing) {
        self.remembered.change(|record| match &next {
            Standing::Doubted(doubt) => {
                if let Some(guests) = &doubt.guests
                    && doubt.heard
                {
                    record.stopped.retain(|guest| guests.contains(guest));
                }
                record.doubt = Some(doubt.clone());
            }
            Standing::Known { .. } | Standing::Unasked => {
                record.doubt = None;
                record.stopped.clear();
            }
        });
        *self.standing.lock().expect("the value is never poisoned") = next;
    }

    fn running(&self) -> BTreeSet<String> {
        self.running
            .lock()
            .expect("the set is never poisoned")
            .clone()
            .unwrap_or_default()
    }

    pub fn arriving(&self) -> BTreeSet<String> {
        self.arriving
            .lock()
            .expect("the set is never poisoned")
            .clone()
    }

    pub fn is_in_doubt(&self) -> bool {
        matches!(self.standing(), Standing::Doubted(_))
    }

    /// Write down what is not written yet.
    pub fn keep(&self) {
        self.remembered.keep();
    }

    /// A pass begins, and this is what is here. What an earlier pass had read
    /// before the node was heard does not count for this one.
    pub fn begin(&self, host: &HostState) {
        let running = running_here(host);
        *self.arriving.lock().expect("the set is never poisoned") = arriving_here(host);
        *self.running.lock().expect("the set is never poisoned") = Some(running);
        self.keep();
        if let Standing::Doubted(doubt) = self.standing()
            && !doubt.heard
        {
            self.becomes(Standing::Doubted(Doubt {
                guests: None,
                ..doubt
            }));
        }
    }

    /// Hold the guests that run here against those the deadline would find, both
    /// as they are now. One that ends in between looks like one that is not found,
    /// so it takes two passes.
    pub fn compare(&self, host: &HostState, found: &[String], out_of_reach: &[String]) {
        let running = host.vms.iter();
        let running = running.filter(|(_, vm)| vm.state == InstanceState::Running);
        let now: BTreeSet<Endless> = running
            .filter_map(|(name, _)| {
                if out_of_reach.contains(name) {
                    return Some(Endless::OutOfReach(name.clone()));
                }
                (!found.contains(name)).then(|| Endless::NotFound(name.clone()))
            })
            .collect();
        let mut endless = self.endless.lock().expect("the sets are never poisoned");
        let twice = endless.0.intersection(&now).cloned().collect();
        *endless = (now, twice);
        if let Some((_, why)) = why_not_ended(&endless.1) {
            tracing::error!("{why}");
        }
    }

    /// Work out whether there was a silence that may have cost guests. Asked
    /// before the first thing a pass does and before every heartbeat, because
    /// the heartbeat is what hides the silence.
    ///
    /// A node that is in doubt already is asked as well. It may have settled
    /// that for all guests but one, and a new silence, or a new confirmation,
    /// can have cost any of them.
    ///
    /// `last_report` is when the last heartbeat was sent that the cell has taken
    /// from this agent. Returns it for one that has not been heard from yet: from
    /// the node object, because the cell counts from there however often the agent
    /// was restarted since.
    pub fn judge(&self, node: Option<&Node>, last_report: Moment, now: Moment) -> Option<Moment> {
        let standing = self.standing();
        let Some(node) = node else {
            // Not registered: nobody was ever given a guest of this node's.
            if standing == Standing::Unasked {
                self.becomes(Standing::Known {
                    heartbeat: Timestamp(0),
                });
            }
            return None;
        };
        let stored = node.status.last_heartbeat;
        if stored.0 == 0 && standing != Standing::Unasked {
            // Never heard from at all, as a node that may not write its status:
            // there is no heartbeat to confirm, and so no way to give its guests
            // away.
            return None;
        }
        let fenced = stored.0 > 0 && ha::confirmed_heartbeat(&node.meta.labels) == Some(stored);
        let fence_after_s = node.spec.fence_after_s;
        let silent = |heard| ha::silence_may_have_cost_guests(fence_after_s, now.since(heard));
        match standing {
            Standing::Unasked => {
                let record = self.remembered();
                let sent = sent_at(&record, stored);
                // By this machine's own heartbeat it knows how long the silence
                // was, whatever has become of the time of day.
                let is_wrong = record.heartbeat != stored
                    && ha::is_from_a_wrong_clock(stored, clock::time_of_day());
                self.wakes_up(
                    node,
                    stored,
                    fenced,
                    stored.0 > 0 && (silent(sent) || is_wrong),
                );
                if stored.0 == 0 {
                    return None;
                }
                let sent = sent.min(self.started());
                self.remembered.change(|record| {
                    record.heartbeat = stored;
                    record.heard_at = Some(sent);
                });
                return Some(sent);
            }
            Standing::Known { heartbeat } => {
                if silent(last_report) || (fenced && heartbeat != stored) {
                    self.doubt(last_report, stored);
                }
            }
            Standing::Doubted(doubt) => {
                if doubt.heard && silent(last_report) {
                    self.doubt(last_report, stored);
                } else if fenced && doubt.heartbeat != stored {
                    let since = if doubt.heard {
                        last_report
                    } else {
                        doubt.since
                    };
                    self.doubt(since, stored);
                }
            }
        }
        None
    }

    /// The first look at the node's own object since this agent was started.
    fn wakes_up(&self, node: &Node, stored: Timestamp, fenced: bool, silent: bool) {
        let remembered = self.remembered();
        // An earlier agent was in doubt. One that is restarted again and again
        // must not put the deadline off each time, and one that had settled it
        // for all but one guest does not begin again with all of them.
        let earlier = remembered.doubt.clone();
        if let Some(doubt) = &earlier
            && doubt.heard
            && !silent
            && !(fenced && doubt.heartbeat != stored)
        {
            self.becomes(Standing::Doubted(doubt.clone()));
            return;
        }
        // The node's condition says the same, for an agent that lost its file.
        let doubted_before = match earlier {
            Some(doubt) => Some(doubt.since),
            None if remembered.heartbeat.0 > 0 => None,
            None => condition(&node.status.conditions, ha::GUESTS_KNOWN)
                .filter(|c| c.status == ConditionStatus::False)
                .map(|c| Moment::when(c.last_transition)),
        };
        if doubted_before.is_none() && !fenced && !silent {
            self.becomes(Standing::Known { heartbeat: stored });
            return;
        }
        // The guests get the time to be read from now on. A node that is not
        // heard either stops them by the other deadline, which has been running
        // since the last heartbeat.
        let since = doubted_before.map_or(self.started(), |before| before.min(self.started()));
        self.doubt(since, stored);
    }

    /// The same when the node's own object does not answer, with the deadline
    /// it last had.
    pub fn judge_unread(&self, fence_after_s: u32, last_report: Moment, now: Moment) {
        let heartbeat = match self.standing() {
            Standing::Known { heartbeat } => heartbeat,
            Standing::Doubted(doubt) if doubt.heard => doubt.heartbeat,
            Standing::Doubted(_) | Standing::Unasked => return,
        };
        if ha::silence_may_have_cost_guests(fence_after_s, now.since(last_report)) {
            self.doubt(last_report, heartbeat);
        }
    }

    fn doubt(&self, since: Moment, heartbeat: Timestamp) {
        tracing::warn!(
            "this node was not heard from for long enough that its guests may have been given \
             to another one; it starts none until it has read whose they are"
        );
        self.becomes(Standing::Doubted(Doubt {
            since,
            heartbeat,
            heard: false,
            guests: None,
        }));
    }

    fn is_heard(&self) -> bool {
        !matches!(
            self.standing(),
            Standing::Doubted(Doubt { heard: false, .. })
        )
    }

    /// A heartbeat was taken, or a report with the one the cell had: then there is
    /// no moment it was sent. The first one after a silence makes everything that
    /// was read before it worthless.
    pub fn was_heard(&self, at: Timestamp, sent: Option<Moment>) {
        if let Standing::Doubted(doubt) = self.standing()
            && !doubt.heard
            && at != doubt.heartbeat
        {
            self.becomes(Standing::Doubted(Doubt {
                heard: true,
                guests: None,
                ..doubt
            }));
        }
        self.remembered.change(|record| {
            if sent.is_some() || record.heartbeat != at {
                record.heard_at = sent;
            }
            record.heartbeat = at;
        });
    }

    /// Before this node says that it shares the directory of its guests: from then on
    /// recovery may start them elsewhere. `false` if that could not be kept. An agent that
    /// is started next would not know it, so it is not said yet.
    pub fn may_say_that_it_shares(&self) -> bool {
        self.remembered
            .change(|record| record.does_not_share = false);
        self.remembered.is_kept(|record| !record.does_not_share)
    }

    /// The cell has taken from this node whether it shares that directory.
    pub fn has_said_whether_it_shares(&self, is_shared: bool) {
        self.remembered
            .change(|record| record.does_not_share = !is_shared);
    }

    pub fn remember_deadline(&self, fence_after_s: u32) {
        self.remembered
            .change(|record| record.fence_after_s = fence_after_s);
    }

    /// Keep which of this node's guests can be started on another one while it
    /// is away: those recovery may start, and those that are being moved, which
    /// may have arrived whatever recovery may do. What cannot be read now stays
    /// as it was. Beside it, which of them recovery refuses for their root disk.
    ///
    /// Whoever looks at the guest sees what this node has said that it does, and
    /// may rely on it. So a guest is only left alone once the cell has taken that from this node, and what it says
    /// of the opposite is kept here before it is said: this runs before anything
    /// is reported. An answer from an old copy does not take it back, nor does
    /// anything that is read while nobody hears this node.
    fn remember_guests(&self, cell: &CellView, me: &str) {
        let running = self.running();
        let heard = self.is_heard();
        self.remembered.change(|record| {
            let mut guests = std::mem::take(&mut record.guests);
            guests.retain(|name, _| {
                running.contains(name)
                    || cell.is_unread_guest(name)
                    || record.stopped.contains(name)
            });
            for instance in &cell.instances {
                let name = instance.meta.name.to_string();
                let mine = [&instance.spec.node, &instance.status.node]
                    .into_iter()
                    .any(|node| node.as_deref() == Some(me));
                if !mine || cell.may_be_moved(&name) {
                    forget_its_disk(record, instance);
                }
                if !mine || cell.untouchable(&name).is_some() {
                    continue;
                }
                remember_its_disk(record, instance, me, heard);
                let moving = cell.is_being_moved(&name);
                let left = instance.spec.on_node_loss == OnNodeLoss::Leave
                    && ha::policy_on_the_node(instance) == Some(OnNodeLoss::Leave);
                let at = instance.meta.revision;
                if moving || !left {
                    record.elsewhere_at.insert(name.clone(), at);
                    guests.insert(name, true);
                } else if heard && record.elsewhere_at.get(&name).is_none_or(|then| at > *then) {
                    record.elsewhere_at.remove(&name);
                    guests.insert(name, false);
                }
            }
            record
                .elsewhere_at
                .retain(|name, _| guests.contains_key(name));
            record
                .not_by_their_disk_at
                .retain(|name, _| guests.contains_key(name));
            record
                .by_their_disk
                .retain(|name| guests.contains_key(name));
            record.guests = guests;
        });
    }

    /// Why this guest may not be started now, if so.
    pub fn may_not_start(&self, guest: &str) -> Option<&'static str> {
        match self.standing() {
            Standing::Unasked => Some(
                "this node has not read its own object yet, and so not whether it was away for so \
                 long that its guests may be another one's",
            ),
            Standing::Doubted(Doubt { heard: false, .. }) => Some(
                "this node was silent for so long that its guests may be given to another one, \
                 and it has not been heard from since; it starts none until it is",
            ),
            Standing::Doubted(Doubt { guests, .. })
                if guests.as_ref().is_none_or(|guests| guests.contains(guest)) =>
            {
                Some(WHOSE_IS_IT)
            }
            Standing::Known { .. } | Standing::Doubted(_) => None,
        }
    }

    /// Whether this guest can run on another node while nobody hears this one, as
    /// far as was last read. One nothing is known about can.
    ///
    /// The rest are alone however long nobody hears this node or can read them,
    /// and stopping them would be an outage for nothing.
    pub fn can_run_elsewhere(&self, guest: &str) -> bool {
        let record = self.remembered();
        let is_kept_by_its_disk = record.does_not_share && record.by_their_disk.contains(guest);
        !is_kept_by_its_disk && record.guests.get(guest).copied().unwrap_or(true)
    }

    fn started(&self) -> Moment {
        *self.started.lock().expect("the value is never poisoned")
    }

    /// Whether this agent was started too late to have been heard in time, and
    /// may still try.
    pub fn may_try_again(&self, fence_after_s: u32, quiet_ms: u64, now: Moment) -> bool {
        ha::may_try_again(fence_after_s, quiet_ms, now.since(self.started()))
    }

    /// Whether the doubt about this guest has lasted for the whole deadline.
    pub fn is_overdue(&self, guest: &str, fence_after_s: u32, now: Moment) -> bool {
        let Standing::Doubted(Doubt { since, guests, .. }) = self.standing() else {
            return false;
        };
        guests.is_none_or(|guests| guests.contains(guest))
            && ha::should_self_fence(fence_after_s, now.since(since))
    }

    /// Only noted. Whoever calls this has more guests to end.
    pub fn was_stopped(&self, guest: &str) {
        if self.is_in_doubt() {
            self.remembered.note(|record| {
                record.stopped.insert(guest.to_string());
            });
        }
    }

    /// Why this guest does not run, if it was stopped because of the doubt.
    pub fn why_stopped(&self, guest: &str) -> Option<&'static str> {
        self.remembered()
            .stopped
            .contains(guest)
            .then_some(WHOSE_IS_IT)
    }

    pub fn pretend_time_passed(&self, by: u64) {
        let earlier = |at: Timestamp| Timestamp(at.0.saturating_sub(by));
        let next = match self.standing() {
            Standing::Unasked => Standing::Unasked,
            Standing::Known { heartbeat } => Standing::Known {
                heartbeat: earlier(heartbeat),
            },
            Standing::Doubted(doubt) => Standing::Doubted(Doubt {
                since: doubt.since.earlier_by(by),
                heartbeat: earlier(doubt.heartbeat),
                ..doubt
            }),
        };
        let started = self.started().earlier_by(by);
        *self.started.lock().expect("the value is never poisoned") = started;
        *self.standing.lock().expect("the value is never poisoned") = next;
        self.remembered.change(|record| {
            record.heartbeat = earlier(record.heartbeat);
            record.heard_at = record.heard_at.map(|at| at.earlier_by(by));
            if let Some(doubt) = &mut record.doubt {
                doubt.since = doubt.since.earlier_by(by);
                doubt.heartbeat = earlier(doubt.heartbeat);
            }
        });
    }

    pub fn pretend_doubted_for(&self, ago: std::time::Duration) {
        if let Standing::Doubted(doubt) = self.standing() {
            let since = Moment::now().earlier_by(ago.as_millis() as u64);
            self.becomes(Standing::Doubted(Doubt { since, ..doubt }));
        }
    }

    /// Put on the node whether it would find its guests at the deadline, once it
    /// did not.
    pub fn say_whether_they_can_be_ended(&self, node: &mut Node) {
        let endless = self.endless.lock().expect("the sets are never poisoned");
        let was_said = condition(&node.status.conditions, ha::GUESTS_CAN_BE_ENDED).is_some();
        let (status, reason, message) = match why_not_ended(&endless.1) {
            None if !was_said => return,
            None => (
                ConditionStatus::True,
                "Found",
                "every guest that runs here is found, and can be ended".to_string(),
            ),
            Some((reason, why)) => (ConditionStatus::False, reason, why),
        };
        let at = node.meta.generation;
        let said = Condition::new(ha::GUESTS_CAN_BE_ENDED, status, reason, &message, at);
        set_condition(&mut node.status.conditions, said);
    }

    /// Put on the node whether it knows whose its guests are: once there was a
    /// time it did not, and from then on both ways.
    pub fn say(&self, node: &mut Node) {
        let generation = node.meta.generation;
        let stopped = self.remembered().stopped;
        let standing = self.standing();
        // One that neither runs nor was stopped is only not started. It is in
        // no danger, and nobody has to look at it.
        let about = |guests: &Option<BTreeSet<String>>| -> BTreeSet<String> {
            let running = self.running();
            match guests {
                Some(guests) => running.intersection(guests).cloned().collect(),
                None => running,
            }
        };
        let next = match &standing {
            // It has read everything, and this may be the heartbeat it waits for.
            Standing::Doubted(Doubt {
                heard: false,
                guests: Some(guests),
                ..
            }) if guests.is_empty() => return,
            Standing::Doubted(Doubt {
                since,
                heard,
                guests,
                ..
            }) if !heard
                || guests.is_none()
                || !stopped.is_empty()
                || !about(guests).is_empty() =>
            {
                let running: BTreeSet<String> =
                    about(guests).difference(&stopped).cloned().collect();
                let mut whose = Vec::new();
                if !running.is_empty() {
                    whose.push(format!("may run twice: {}", listing(&running)));
                }
                if !stopped.is_empty() {
                    whose.push(format!("stopped because of it: {}", listing(&stopped)));
                }
                if whose.is_empty() {
                    let looked = self.running.lock().expect("the set is never poisoned");
                    whose.push(match *looked {
                        Some(_) => "none is running here, and it starts none until then".into(),
                        None => "it starts none until then".to_string(),
                    });
                }
                let mut said = Condition::new(
                    ha::GUESTS_KNOWN,
                    ConditionStatus::False,
                    ha::OWNERSHIP_UNKNOWN,
                    &format!(
                        "this node was silent for so long that its guests may have been given to \
                         another one, and it cannot read whose they are; {}",
                        whose.join("; ")
                    ),
                    generation,
                );
                said.last_transition = since.as_time_of_day();
                said
            }
            _ if condition(&node.status.conditions, ha::GUESTS_KNOWN).is_none() => return,
            _ => Condition::new(
                ha::GUESTS_KNOWN,
                ConditionStatus::True,
                "Read",
                "this node has read whose its guests are",
                generation,
            ),
        };
        set_condition(&mut node.status.conditions, next);
    }
}

const WHOSE_IS_IT: &str = "this node was silent for so long that this guest may have been given to \
     another one, and it cannot read whose it is; it does not run here until that can be read";

/// When the heartbeat was sent that the cell has stored. This machine's own note
/// of it if there is one: the time of day may have been put right since. One the
/// cell has taken without this node hearing of it is later than the noted one.
fn sent_at(record: &Record, stored: Timestamp) -> Moment {
    match record.heard_at {
        Some(at) if stored == record.heartbeat => at,
        Some(at) if stored > record.heartbeat => Moment::when(stored).max(at),
        _ => Moment::when(stored),
    }
}

/// Keep whether recovery is certain to leave this guest here because of its root disk.
/// Taken as the guest is in the cell, and by the same order of reading as what its policy
/// says: see [`Returned::remember_guests`].
///
/// Whether the node shares the disk is kept apart, as that changes for all at once.
fn remember_its_disk(record: &mut Record, guest: &Instance, me: &str, heard: bool) {
    let is_only_here = [&guest.spec.node, &guest.status.node]
        .into_iter()
        .all(|node| node.as_deref() == Some(me));
    if !is_only_here || !recovery::is_kept_by_its_root_disk(guest, false) {
        return forget_its_disk(record, guest);
    }
    let name = guest.meta.name.to_string();
    let then = record.not_by_their_disk_at.get(&name);
    if heard && then.is_none_or(|then| guest.meta.revision > *then) {
        record.not_by_their_disk_at.remove(&name);
        record.by_their_disk.insert(name);
    }
}

/// Something else than recovery may decide where it runs, or there is no such disk.
fn forget_its_disk(record: &mut Record, guest: &Instance) {
    let name = guest.meta.name.to_string();
    record.by_their_disk.remove(&name);
    let at = guest.meta.revision;
    let then = record.not_by_their_disk_at.entry(name).or_insert(at);
    *then = at.max(*then);
}

/// The guests whose hypervisor runs on this machine.
pub(super) fn running_here(host: &HostState) -> BTreeSet<String> {
    host.vms
        .iter()
        .filter(|(_, vm)| vm.state == InstanceState::Running)
        .map(|(name, _)| name.clone())
        // Not answering is not being stopped.
        .chain(host.unanswered.iter().cloned())
        .collect()
}

pub(super) fn arriving_here(host: &HostState) -> BTreeSet<String> {
    let running = running_here(host);
    let arriving = host.receivers.keys();
    arriving
        .filter(|guest| !running.contains(*guest))
        .cloned()
        .collect()
}

/// Whether both say the same about where the guest runs.
fn agree(one: &Instance, other: &Instance) -> bool {
    one.spec.node == other.spec.node
        && one.status.node == other.status.node
        && one.meta.labels == other.meta.labels
        && one.meta.is_deleting() == other.meta.is_deleting()
}

impl Agent {
    /// Settle the doubt about this node's guests from what this pass has read,
    /// as far as that goes. `false` when nothing may be done on this pass.
    ///
    /// Only what is read after a heartbeat was taken settles it: until then the
    /// guests can be given away a moment after they were read. So a node that
    /// reads everything and has not been heard sends its heartbeat here, and
    /// asks once more.
    pub(super) async fn settle_doubt(&self, cell: &CellView, host: &HostState) -> bool {
        loop {
            let standing = self.returned.standing();
            let Standing::Doubted(doubt) = &standing else {
                self.returned.remember_guests(cell, &self.config.node);
                return true;
            };
            let only = doubt.guests.clone().filter(|_| doubt.heard);
            let Some(unread) = self.whose_are_they(cell, host, only).await else {
                return false;
            };
            if self.returned.standing() != standing {
                // Something was learned while asking, and the answers may be
                // from before it.
                continue;
            }
            if doubt.heard && unread.is_empty() {
                tracing::info!("this node has read whose its guests are");
                self.returned.becomes(Standing::Known {
                    heartbeat: doubt.heartbeat,
                });
                continue;
            }
            self.returned.becomes(Standing::Doubted(Doubt {
                guests: Some(unread),
                ..doubt.clone()
            }));
            if doubt.heard {
                self.returned.remember_guests(cell, &self.config.node);
                return true;
            }
            self.touch_heartbeat().await;
            if !self.returned.is_heard() {
                // The pass goes on: what is here is still looked after and
                // reported, and nothing is started.
                self.returned.remember_guests(cell, &self.config.node);
                return true;
            }
        }
    }

    /// Ask for each guest by name whether the cell still says what this pass has
    /// read, and return those nobody can read: they are neither started nor
    /// believed, and the others are not held up by them. `None` if the cell says
    /// something else, and what was read is not to be acted on.
    ///
    /// The lists are answered from a copy that may be half a minute behind,
    /// which on any other day costs a pass; here it is the difference between
    /// knowing that a guest was given away and starting it a second time.
    async fn whose_are_they(
        &self,
        cell: &CellView,
        host: &HostState,
        only: Option<BTreeSet<String>>,
    ) -> Option<BTreeSet<String>> {
        let me = Some(self.config.node.as_str());
        let assigned = cell
            .instances
            .iter()
            .filter(|i| i.spec.node.as_deref() == me || i.status.node.as_deref() == me)
            .map(|i| i.meta.name.to_string());
        let asked: BTreeSet<String> = host.vms.keys().cloned().chain(assigned).collect();
        let asked = only.unwrap_or(asked);

        let mut unread = BTreeSet::new();
        for name in asked {
            if cell.is_unread_guest(&name) || cell.untouchable(&name).is_some() {
                unread.insert(name);
                continue;
            }
            let listed = cell
                .instances
                .iter()
                .find(|i| i.meta.name.to_string() == name);
            let agrees = match self.cell.instance(&name).await {
                Ok(Some(now)) => listed.is_none_or(|listed| agree(listed, &now)),
                Ok(None) => listed.is_none(),
                Err(e) => {
                    tracing::warn!(instance = %name, error = %e, "could not ask whose this guest is");
                    unread.insert(name);
                    continue;
                }
            };
            if !agrees {
                tracing::warn!(
                    instance = %name,
                    "what was read about this node's guests is not what the cell has now; \
                     nothing is done until both agree"
                );
                return None;
            }
        }
        Some(unread)
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName, Revision},
        resources::{InstanceSpec, InstanceStatus},
        root_disk,
    };

    use super::*;

    /// Not to know how long it was away is not to know that it was not.
    #[test]
    fn a_node_that_has_not_read_its_own_object_starts_nothing() {
        let returned = Returned::new(None, "cell-1", "node-a");
        let now = Moment::now();
        returned.judge_unread(60, now, now);
        assert!(returned.may_not_start("g").is_some());
        returned.judge(None, now, now);
        assert!(returned.may_not_start("g").is_none());
    }

    const ME: &str = "node-a";
    const GUEST: &str = "projects/p1/instances/i1";

    /// A guest that is here with a disk of its own, as it was at this revision.
    fn here(revision: u64) -> Instance {
        let name = ResourceName::parse(GUEST).unwrap();
        let mut guest = Instance::new(
            Meta::new(name, Placement::new("eu", "cell-1")),
            InstanceSpec::default(),
            InstanceStatus::default(),
        );
        guest.spec.node = Some(ME.into());
        guest.status.node = Some(ME.into());
        guest.meta.revision = Revision(revision);
        root_disk::note(&mut guest, root_disk::Seen::Here);
        guest
    }

    fn is_kept(record: &Record) -> bool {
        record.by_their_disk.contains(GUEST)
    }

    #[test]
    fn a_guest_is_kept_by_its_disk_only_where_both_say_that_it_is_here() {
        let mut record = Record::default();
        remember_its_disk(&mut record, &here(1), ME, true);
        assert!(is_kept(&record));
        for elsewhere in [None, Some("node-b".to_string())] {
            for is_spec in [false, true] {
                let mut guest = here(2);
                match is_spec {
                    true => guest.spec.node = elsewhere.clone(),
                    false => guest.status.node = elsewhere.clone(),
                }
                let mut record = record.clone();
                remember_its_disk(&mut record, &guest, ME, true);
                assert!(!is_kept(&record), "{elsewhere:?}, {is_spec}");
            }
        }
    }

    /// A list can be answered from an old copy, and a node nobody hears may have lost the
    /// guest after it has read it.
    #[test]
    fn only_something_newer_says_that_a_disk_keeps_a_guest() {
        let mut record = Record::default();
        forget_its_disk(&mut record, &here(5));
        // An older one is forgotten after it, and changes nothing.
        forget_its_disk(&mut record, &here(3));
        for (revision, heard, kept) in [
            (4, true, false),
            (5, true, false),
            (6, false, false),
            (6, true, true),
        ] {
            remember_its_disk(&mut record, &here(revision), ME, heard);
            assert_eq!(is_kept(&record), kept, "{revision}, {heard}");
        }
    }
}
