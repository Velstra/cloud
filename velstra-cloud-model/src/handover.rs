//! Who may run a guest while it moves between two nodes.
//!
//! # The invariant
//!
//! **At any moment at most one node may run or start a given instance, and only
//! the control plane's record says which.**
//!
//! The record is the instance: `status.node` names the node that holds it, and
//! when nobody holds it, `spec.node` names the one node that may claim it. A
//! node that is neither does not start it. A node that cannot tell where the
//! guest is does nothing and says so.
//!
//! A live migration is the one time a guest appears on a second machine without
//! anybody starting it there, so for as long as one is open the record alone is
//! not enough: the holder may be looking at an empty machine because the guest
//! left, or because it died. This module is how that is settled without
//! guessing.
//!
//! # The order
//!
//! | | who | writes |
//! |---|---|---|
//! | 1 | controller | [`MIGRATION_FINALIZER`] on the migration |
//! | 2 | destination | `Waiting`: it listens |
//! | 3 | source | `Sending` on the instance, **before the first byte** |
//! | 4 | source | nothing; the hypervisor copies |
//! | 5 | destination | `Holding`: the guest runs here |
//! | 6 | source | ends what it has left of the guest, then `status.node = None` |
//! | 7 | controller | `spec.node` = the destination |
//! | 8 | destination | `status.node`, `completed_at` |
//!
//! Between 2 and 3 there is one more for a guest that was once taken from its new
//! destination because that node was fenced. Until the controller has taken that
//! mark off, what runs there is an old copy to be ended and not a guest that has
//! arrived, so the destination does not say that it is ready. That it listens is
//! the proof that no old copy is left; see [`is_free_of_the_old_copy`].
//!
//! Every step is written down before the next one depends on it, so any of the
//! participants can be stopped between any two and its successor reads on from
//! there. Three of the words are final and are what makes that safe:
//!
//! * `Holding` — the guest has run on the destination. Whatever the source still
//!   has of it is older than the disk, so it is ended and never resumed. If the
//!   guest dies on the destination, the destination starts it again. If the
//!   destination itself is proven dead, whoever is assigned the guest starts it
//!   from its disk.
//! * `Closed` — nothing of the guest is on the destination and nothing will be:
//!   it does not listen for this migration again. Given only once the transfer
//!   is over or the source has asked, never as a passing observation, so a
//!   source that reads it may start the guest itself.
//! * `Stayed` — the source has that answer. It does not send again.
//!
//! A deleted migration stays until `Closed` and `Stayed` are both there, or
//! until the guest has been handed over; see [`may_forget`].
//!
//! # A move with a restart
//!
//! Nothing is copied from memory, so there is no receiver. Instead the destination
//! says beforehand whether it takes the guest ([`TAKES_THE_GUEST`]): it has the memory,
//! the disk is there and the ports are set up. Until it has, the guest is the source's
//! like any other. Then the source stops it, copies its disk if need be, and lets go.
//!
//! # What counts as evidence
//!
//! Only a positive statement: about the process from whatever supervises it, or
//! about the guest from its hypervisor. A hypervisor that did not answer has
//! said nothing, in particular not that the guest is gone. Nothing is ended,
//! given up or written down because of it.
//!
//! # A node that does not answer
//!
//! Silence is not proof: an unreachable node may be running the guest. Nothing
//! is started elsewhere and the migration says whom it waits for. An operator
//! ends the wait by switching the machine off and recording it
//! ([`crate::ha::FENCED_HEARTBEAT_LABEL`]); the controller copies that onto the
//! migration, and the other side takes it for the missing answer.

use serde::{Deserialize, Serialize};

use crate::{
    meta::{Condition, ConditionStatus, Meta, ResourceName, Timestamp},
    migration::{Migration, MigrationMode},
    resources::{Instance, InstanceState, Node},
    unread::{Told, Unread},
};

/// Holds a migration until both nodes agree where the guest is.
///
/// Without it a delete takes the object away at once. A transfer that lands in
/// the same moment then leaves a guest running on the destination that is still
/// assigned to the source, and the source starts it a second time from the same
/// disk.
pub const MIGRATION_FINALIZER: &str = "migration.velstra.io/handover";

/// On a migration: the source was fenced, so what it does not say will not
/// come. The value is the heartbeat the fencing was confirmed for.
pub const SOURCE_FENCED_LABEL: &str = "velstra.io/source-fenced";

/// On a migration: the destination was fenced, so nothing runs there.
pub const DESTINATION_FENCED_LABEL: &str = "velstra.io/destination-fenced";

/// On an instance: the node it was handed over to while running, until that node
/// has reported it.
///
/// In between the status names no state, and the migration may be deleted and
/// gone. If the node dies then, this is what says that the guest was running.
pub const HANDED_OVER_LABEL: &str = "velstra.io/handed-over";

/// Labels that say who may run a guest. Controllers write them, and nobody else
/// may: without one of them two nodes could.
///
/// `ha::FENCED_HEARTBEAT_LABEL` is not among them. That one is for operators and
/// for whatever fences on their behalf.
pub fn is_kept_by_the_cell(label: &str) -> bool {
    [
        SOURCE_FENCED_LABEL,
        DESTINATION_FENCED_LABEL,
        HANDED_OVER_LABEL,
        crate::ha::FENCED_FROM_LABEL,
        crate::giving_up::GIVEN_UP_LABEL,
        crate::giving_up::NOT_SHARING_LABEL,
    ]
    .contains(&label)
}

/// Every label only controllers write. Beside [those](is_kept_by_the_cell) the one
/// that says which attachment has a volume, which its project may read.
pub fn is_written_by_the_cell(label: &str) -> bool {
    is_kept_by_the_cell(label) || label == crate::resources::HELD_BY
}

/// How long a destination waits for a guest that was arriving when the source's
/// hypervisor ended. What was on the wire takes seconds to load; what never
/// comes would hold the guest's memory for ever.
pub const LAST_BYTES_GRACE_MS: u64 = 60_000;

/// What the destination has of the guest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReceiverState {
    /// Nothing said. Either not claimed yet, or an agent too old to say it, to
    /// which nothing is sent: it could not answer when it matters.
    #[default]
    Unreported,
    /// Nothing is listening at the moment. Not an answer to anything.
    Preparing,
    /// Listening, and nobody has connected.
    Waiting,
    /// A guest is arriving. It does not run here yet.
    Receiving,
    /// The guest runs here, or has. Final.
    Holding,
    /// Nothing of the guest is here and nothing will be. Final.
    Closed,
}

impl ReceiverState {
    pub fn is_unreported(&self) -> bool {
        *self == Self::Unreported
    }
}

/// What the source says about a transfer, on the instance — the destination
/// owns the migration's status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestTransfer {
    /// The migration's uid, so an answer about an earlier one is never taken
    /// for an answer about this one.
    pub migration: String,
    pub state: TransferState,
    pub since: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferState {
    /// The guest is about to be sent, or is being sent.
    Sending,
    /// The guest no longer runs on the source. The destination has to say
    /// whether it arrived.
    Gone,
    /// The migration is over and the guest did not leave. Final.
    Stayed,
}

/// Whether this migration moves a running guest over the network, as opposed to
/// stopping it here and starting it there.
pub fn is_transfer(migration: &Migration) -> bool {
    migration.mode() != MigrationMode::Reboot
}

/// Whether this migration still says something about where its guest is, so that
/// no other one of the same guest may begin. A live one that is being deleted
/// does, until it is gone.
pub fn is_open(migration: &Migration) -> bool {
    migration.status.completed_at.is_none()
        && (is_transfer(migration) || !migration.meta.is_deleting())
}

/// The same of one nobody can read. Only what it says of an end is an end.
pub fn may_be_open(migration: &Unread) -> bool {
    let has_ended = |end| matches!(migration.number(end), Told::Is(_));
    let is_cold = migration.part("spec/mode") == Told::Is(MigrationMode::Reboot);
    !has_ended("status/completed_at") && !(is_cold && has_ended("meta/deleted_at"))
}

pub fn is_guarded(meta: &Meta) -> bool {
    meta.finalizers.iter().any(|f| f == MIGRATION_FINALIZER)
}

/// Whether a transfer has used up its time. A cold move has no such limit: its
/// `timeout_s` is how long the guest gets to shut down.
pub fn overdue(migration: &Migration, now: Timestamp) -> bool {
    is_transfer(migration)
        && migration.status.completed_at.is_none()
        && now.0
            >= migration
                .meta
                .created_at
                .0
                .saturating_add(u64::from(migration.spec.timeout_s) * 1000)
}

/// For how long a destination waits for the filters of the guest's ports.
///
/// Fabric's agent needs about two seconds for a new port. The wait comes before the
/// receiver listens, so the guest runs on at the source all the while.
pub const FILTER_CONFIRMED_WITHIN_MS: u64 = 60_000;

/// On a live migration, from the destination: whether the filters of the guest's ports
/// are confirmed there. Only there while it waits for one, and after it gave up.
pub const PORTS_FILTERED_CONDITION: &str = "PortsFiltered";

/// The reason of that condition, and of `Moved` because of it.
pub const PORT_NOT_FILTERED: &str = "PortNotFiltered";

/// What the destination says when the filter of `port` is not confirmed.
///
/// `Unknown` while it waits. `last_transition` is when that began, whichever port it was
/// for, so an agent that is restarted goes on waiting and does not begin again. `False`
/// once the time is up, which ends the transfer.
pub fn filter_condition(migration: &Migration, port: &str, now: Timestamp) -> Condition {
    let began = crate::meta::condition(&migration.status.conditions, PORTS_FILTERED_CONDITION)
        .filter(|c| c.status == ConditionStatus::Unknown)
        .map_or(now, |c| c.last_transition);
    let is_over = now.0.saturating_sub(began.0) >= FILTER_CONFIRMED_WITHIN_MS;
    let (status, last_transition) = match is_over {
        true => (ConditionStatus::False, now),
        false => (ConditionStatus::Unknown, began),
    };
    let to = migration.destination();
    Condition {
        last_transition,
        ..Condition::new(
            PORTS_FILTERED_CONDITION,
            status,
            PORT_NOT_FILTERED,
            &format!("Fabric's agent on {to} has not confirmed the filter of port {port}"),
            migration.meta.generation,
        )
    }
}

/// Whether the destination has waited long enough for a filter. Nothing was sent then,
/// and nothing will be.
fn gave_up_on_a_filter(migration: &Migration) -> bool {
    crate::meta::condition(&migration.status.conditions, PORTS_FILTERED_CONDITION)
        .is_some_and(|c| c.status == ConditionStatus::False)
}

/// Whether a node is known to be down, as opposed to not being heard from.
pub fn proven_dead(node: &Node) -> Option<Timestamp> {
    crate::ha::confirmed_heartbeat(&node.meta.labels)
        .filter(|confirmed| *confirmed == node.status.last_heartbeat)
}

/// Whether the guest was once taken from this migration's destination and the mark
/// is still there. Whatever that node runs of it is the old copy: nothing may be
/// sent there, and nothing there may be taken for the guest that arrives.
pub fn is_marked_at_the_destination(migration: &Migration, instance: &Instance) -> bool {
    crate::ha::taken_from(
        &instance.meta.labels,
        instance.spec.node.as_deref(),
        migration.destination(),
    )
}

/// Whether the mark that this guest was taken from the destination has done its
/// work and has to go, because the guest is about to return there.
///
/// `Waiting` is said by a node with an empty receiver, and it opens none beside a
/// hypervisor of the same guest. Nothing is sent before the mark is gone, so what
/// runs there afterwards has come with this migration. A destination that was
/// fenced since has the mark for a reason that is newer than what it said.
pub fn is_free_of_the_old_copy(migration: &Migration, instance: &Instance) -> bool {
    let to = Some(migration.destination());
    is_transfer(migration)
        && migration.status.completed_at.is_none()
        && migration.status.node.as_deref() == to
        && migration.status.receiver_state == ReceiverState::Waiting
        && !destination_is_out(migration)
        // It would be the holder again.
        && instance.status.node.as_deref() != to
        && is_marked_at_the_destination(migration, instance)
}

/// Whether a cold move has to wait before the guest is stopped where it runs.
///
/// Its destination may still run the old copy, which writes to the same disk. A
/// cold move has no receiver that would say that nothing old is left. There, the
/// destination says so by taking up the migration: see
/// [`may_take_up_a_cold_move`].
pub fn waits_for_the_destination(migration: &Migration, instance: &Instance) -> bool {
    !is_transfer(migration)
        && migration.status.completed_at.is_none()
        && migration.status.node.as_deref() != Some(migration.destination())
        && is_marked_at_the_destination(migration, instance)
}

/// Whether the destination of a cold move may take it up. Not beside a hypervisor
/// of the guest from before: once the guest is assigned to this node, what runs
/// here is taken for the guest.
pub fn may_take_up_a_cold_move(
    migration: &Migration,
    instance: Option<&Instance>,
    absent: bool,
) -> bool {
    absent || was_given(migration, instance)
}

/// The condition by which a destination says whether it can start the guest of a cold
/// move.
pub const TAKES_THE_GUEST: &str = "TakesTheGuest";

/// Whether the destination has said that it takes the guest of this cold move. The source
/// stops nothing and gives nothing away before that. No answer is not one.
pub fn is_accepted(migration: &Migration) -> bool {
    let said = crate::meta::condition(&migration.status.conditions, TAKES_THE_GUEST);
    migration.status.node.as_deref() == Some(migration.destination())
        && said.is_some_and(|c| c.status == ConditionStatus::True)
}

/// Whether the destination of a cold move has to say, or say again, whether it takes the
/// guest: for as long as the source has it.
///
/// A yes stands once the guest is down there. Its disk is on the way then, and a source
/// that was told no would start the guest again beside the copy.
pub fn has_to_answer(migration: &Migration, instance: &Instance) -> bool {
    let is_down = instance.status.state != InstanceState::Running;
    !is_transfer(migration)
        && migration.status.completed_at.is_none()
        && !migration.meta.is_deleting()
        && instance.status.node.as_deref() == Some(migration.source())
        && !(is_down && is_accepted(migration))
}

fn source_fenced(migration: &Migration) -> bool {
    migration.meta.labels.contains_key(SOURCE_FENCED_LABEL)
}

/// Whether the guest can neither run on the destination nor arrive there any
/// more. A destination that was fenced after the guest had arrived is out as
/// well: it ran there and ended with the machine.
pub fn destination_is_out(migration: &Migration) -> bool {
    migration.status.receiver_state == ReceiverState::Closed
        || migration.meta.labels.contains_key(DESTINATION_FENCED_LABEL)
}

pub(crate) fn said_by_source(migration: &Migration, instance: &Instance) -> Option<GuestTransfer> {
    instance
        .status
        .transfer
        .clone()
        .filter(|t| t.migration == migration.meta.uid)
}

/// Whether it names a guest of another project, which is nobody's to move. None is
/// begun, and one that was is brought to its end like one that was cancelled: the
/// guest may be on its way.
pub fn is_of_another_project(migration: &Migration) -> bool {
    ResourceName::parse(migration.guest())
        .is_ok_and(|guest| guest.project() != migration.meta.name.project())
}

/// Nobody wants this transfer any more.
fn unwanted(migration: &Migration, instance: Option<&Instance>, now: Timestamp) -> bool {
    migration.meta.is_deleting()
        || is_of_another_project(migration)
        || instance.is_none_or(|i| i.meta.is_deleting())
        || overdue(migration, now)
        || gave_up_on_a_filter(migration)
}

/// The migration whose transfer of this guest has begun and is not settled.
///
/// While there is one, a guest that is not running here is not to be started
/// here, whether or not this node can still find the migration.
pub fn unsettled(instance: &Instance) -> Option<&str> {
    instance
        .status
        .transfer
        .as_ref()
        .filter(|t| t.state != TransferState::Stayed)
        .map(|t| t.migration.as_str())
}

/// An earlier migration of this guest that is still there and needs what the
/// source has written about it. The next one waits until it has been read.
pub fn owed_to<'a>(
    migration: &Migration,
    instance: &Instance,
    all: &'a [Migration],
) -> Option<&'a Migration> {
    let said = instance.status.transfer.as_ref()?;
    all.iter()
        .find(|m| m.meta.uid == said.migration && m.meta.uid != migration.meta.uid && is_open(m))
}

// ---- the source ------------------------------------------------------------

/// What the source's own machine shows of the guest.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SourceView {
    pub running: bool,
    /// The hypervisor says a transfer is under way.
    pub sending: bool,
    /// There is a hypervisor, and it did not answer. The other two then say
    /// nothing.
    pub unclear: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceStep {
    /// Nothing to do for this migration. The guest is an ordinary guest of this
    /// node, to be started if it is not running.
    Nothing,
    /// Write `Sending` down. Sending comes a pass later, once that is stored.
    Announce,
    Send,
    Cancel,
    /// Under way, or waiting for the destination. Leave the guest as it is.
    Watch,
    /// The guest is not running here and nothing proves that it is there. Start
    /// nothing, and ask.
    Ask,
    /// The guest runs on the destination. End what is left of it here and give
    /// it up.
    LetGo,
    /// End the copy here and keep holding the guest: it is started from its
    /// disk afterwards.
    End,
    /// The destination does not have it. It is this node's, now and for good.
    Stay,
}

/// The source's half of a transfer. Only for the node that holds the instance.
pub fn source_step(
    migration: &Migration,
    instance: &Instance,
    seen: SourceView,
    now: Timestamp,
) -> SourceStep {
    if migration.status.completed_at.is_some() {
        return SourceStep::Nothing;
    }
    let receiver = migration.status.receiver_state;
    let said = said_by_source(migration, instance).map(|t| t.state);
    if said.is_none() && unsettled(instance).is_some() {
        // One guest, one transfer. The record holds one answer, and the one
        // that is still open must not be written over.
        return SourceStep::Nothing;
    }
    // An agent from before this record began it.
    let said = said.or(seen.sending.then_some(TransferState::Sending));
    let post_copy = migration.mode() == MigrationMode::PostCopy;
    if said == Some(TransferState::Stayed) {
        return SourceStep::Nothing;
    }
    // Also when it runs here as well. The last message of a transfer can be
    // lost after the destination has resumed the guest; the source's hypervisor
    // takes that for a failure and resumes its own copy.
    if receiver == ReceiverState::Holding && !destination_is_out(migration) {
        // Under post-copy the guest runs there while part of its memory is
        // still only here. Ending this side before the hypervisor says that it
        // is done would take that memory away.
        return if post_copy && (seen.sending || seen.unclear) {
            SourceStep::Watch
        } else {
            SourceStep::LetGo
        };
    }
    // It arrived, and then the destination died with it. The guest is started
    // here again, from its disk: what is left of it in memory is from before
    // the destination wrote to that disk.
    if receiver == ReceiverState::Holding && said.is_some() {
        return if seen.running || seen.sending || seen.unclear {
            SourceStep::End
        } else {
            SourceStep::Stay
        };
    }
    let unwanted = unwanted(migration, Some(instance), now);
    let can_send = is_guarded(&migration.meta)
        && receiver == ReceiverState::Waiting
        && migration.status.receiver_ready
        && migration.status.receiver_url.is_some()
        && !is_marked_at_the_destination(migration, instance);

    let Some(said) = said else {
        // Never sent, so it can be nowhere else. One exception: an agent from
        // before this record sent it, and was replaced while it was on its way.
        if !seen.running && !seen.unclear && receiver == ReceiverState::Receiving {
            return SourceStep::Ask;
        }
        return match () {
            // Said even though nothing was sent, because the migration can only
            // go once this node will not begin with it any more.
            _ if migration.meta.is_deleting() => SourceStep::Stay,
            _ if unwanted || destination_is_out(migration) => SourceStep::Nothing,
            _ if seen.running && can_send => SourceStep::Announce,
            _ => SourceStep::Nothing,
        };
    };

    if seen.sending {
        return if unwanted && !post_copy {
            SourceStep::Cancel
        } else {
            SourceStep::Watch
        };
    }
    if destination_is_out(migration) {
        return SourceStep::Stay;
    }
    if seen.unclear {
        return SourceStep::Watch;
    }
    // Once asked, the question stands: the destination may already have closed
    // its receiver because of it.
    if !seen.running || said == TransferState::Gone {
        return SourceStep::Ask;
    }
    if can_send && !unwanted {
        return SourceStep::Send;
    }
    // Running here with nothing in flight looks like the end of it, but only
    // the destination can say that no transfer is still landing.
    SourceStep::Watch
}

// ---- the destination -------------------------------------------------------

/// How far a receiver on this machine has got.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReceiverPhase {
    #[default]
    Waiting,
    Receiving,
    /// It took no guest and will not take one any more.
    Failed,
}

/// What the destination's own machine shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DestinationView {
    pub running: bool,
    pub receiver: Option<ReceiverPhase>,
    /// No hypervisor process of this guest exists here, of either kind. Asked
    /// of the machine separately: a hypervisor that does not answer is not
    /// running the guest as far as anybody can see, and may be all the same.
    pub absent: bool,
    /// For how long this node has known that the source has nothing left to
    /// send. By its own clock: the source writes a time as well, by another one.
    pub asked_for_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DestinationStep {
    Nothing,
    Listen,
    /// End the receiver, and any hypervisor here that says it is not running
    /// the guest.
    Close,
    /// End it although a guest may have been arriving: the source is gone, and
    /// what it sent has had the time to load.
    Abandon,
    /// End the guest. This machine was fenced and the other side was told that
    /// nothing runs here; that it does means the fencing did not work.
    Kill,
}

/// Whether the source has nothing left to send and asks what became of it.
pub fn is_asked(migration: &Migration, instance: Option<&Instance>) -> bool {
    instance
        .and_then(|i| said_by_source(migration, i))
        .is_some_and(|t| t.state == TransferState::Gone)
}

/// Whether a hypervisor at the destination that does not answer cannot be this guest,
/// because nothing was sent there.
///
/// The source says before it sends, and sends nothing once it has said `Stayed`. Of a
/// transfer that had begun it says that only when the destination is out. A receiver
/// that was ready until now may have been taken by a source that is about to say so.
pub fn nothing_was_sent(migration: &Migration, instance: &Instance) -> bool {
    let said = said_by_source(migration, instance).map(|t| t.state);
    is_transfer(migration)
        && instance.status.node.as_deref() == Some(migration.source())
        && !migration.status.receiver_ready
        && !destination_is_out(migration)
        && matches!(said, None | Some(TransferState::Stayed))
}

/// Whether the source is done with this guest and it is this node's to run, by
/// starting it if it did not survive its arrival.
pub fn was_given(migration: &Migration, instance: Option<&Instance>) -> bool {
    let to = Some(migration.destination());
    instance.is_some_and(|i| match i.status.node.as_deref() {
        None => i.spec.node.as_deref() == to,
        holder => holder == to,
    })
}

/// The destination's half of a transfer.
pub fn destination_step(
    migration: &Migration,
    instance: Option<&Instance>,
    seen: DestinationView,
    now: Timestamp,
) -> DestinationStep {
    if migration.status.completed_at.is_some() {
        return DestinationStep::Nothing;
    }
    let state = migration.status.receiver_state;
    let close_unless_arriving = || match seen.receiver {
        None | Some(ReceiverPhase::Receiving) => DestinationStep::Nothing,
        Some(_) => DestinationStep::Close,
    };
    // Left from before this node was fenced, and never the guest that is to
    // arrive.
    if instance.is_some_and(|i| is_marked_at_the_destination(migration, i))
        && (seen.running || (seen.receiver.is_none() && !seen.absent))
    {
        return DestinationStep::Kill;
    }
    if was_given(migration, instance)
        || (state == ReceiverState::Holding && !destination_is_out(migration))
    {
        return close_unless_arriving();
    }
    // Said, and done with. Whatever is here now came with a later migration.
    if state == ReceiverState::Closed {
        return DestinationStep::Nothing;
    }
    if destination_is_out(migration) {
        // Whatever is left, answering or not: the other side was told that there
        // is nothing.
        return if seen.absent {
            DestinationStep::Nothing
        } else {
            DestinationStep::Kill
        };
    }
    if seen.running {
        return close_unless_arriving();
    }
    let asked = is_asked(migration, instance);
    let over = unwanted(migration, instance, now) || source_fenced(migration) || asked;
    match seen.receiver {
        // It cannot be used again: this hypervisor stopped listening when the
        // transfer failed.
        Some(ReceiverPhase::Failed) => DestinationStep::Close,
        // Not while a guest is arriving, even one nobody wants any more. It may
        // be about to run here, with the source already done with it. The
        // source cancels, and that ends this receiver as well. Only a source
        // that is gone leaves this side to end it.
        Some(ReceiverPhase::Receiving) => {
            let nothing_follows =
                source_fenced(migration) || (asked && seen.asked_for_ms >= LAST_BYTES_GRACE_MS);
            if nothing_follows {
                DestinationStep::Abandon
            } else {
                DestinationStep::Nothing
            }
        }
        Some(ReceiverPhase::Waiting) if over => DestinationStep::Close,
        Some(ReceiverPhase::Waiting) => DestinationStep::Nothing,
        None if over && !seen.absent => DestinationStep::Close,
        None if over => DestinationStep::Nothing,
        None => DestinationStep::Listen,
    }
}

/// What the destination reports, from what its machine shows after acting.
pub fn receiver_state(
    migration: &Migration,
    instance: Option<&Instance>,
    seen: DestinationView,
    now: Timestamp,
) -> ReceiverState {
    let before = migration.status.receiver_state;
    if matches!(before, ReceiverState::Holding | ReceiverState::Closed) {
        return before;
    }
    let out = destination_is_out(migration);
    let old = instance.is_some_and(|i| is_marked_at_the_destination(migration, i));
    if seen.running && !out && !old {
        return ReceiverState::Holding;
    }
    let over = out
        || unwanted(migration, instance, now)
        || source_fenced(migration)
        || is_asked(migration, instance);
    match seen.receiver {
        Some(ReceiverPhase::Waiting) => ReceiverState::Waiting,
        Some(ReceiverPhase::Receiving) => ReceiverState::Receiving,
        None if over && seen.absent && !seen.running => ReceiverState::Closed,
        Some(ReceiverPhase::Failed) | None => ReceiverState::Preparing,
    }
}

// ---- the controller --------------------------------------------------------

/// Whether nothing depends on this migration any more, so that a deleted one
/// may really go.
pub fn may_forget(migration: &Migration, instance: Option<&Instance>) -> bool {
    let Some(instance) = instance else {
        return true;
    };
    if migration.status.completed_at.is_some() || !is_transfer(migration) {
        return true;
    }
    waiting_for(migration, instance).is_none()
}

/// Which node still owes an answer about where the guest is.
pub fn waiting_for<'a>(migration: &'a Migration, instance: &Instance) -> Option<&'a str> {
    let from = migration.source();
    if instance.spec.node.as_deref() != Some(from) && instance.status.node.as_deref() != Some(from)
    {
        // Handed over, or taken from the source by somebody else.
        return None;
    }
    if migration.status.receiver_state == ReceiverState::Holding && !destination_is_out(migration) {
        return Some(from);
    }
    let said = said_by_source(migration, instance).map(|t| t.state);
    // It says that something is there, of which nobody has sent anything: a
    // hypervisor from before that does not answer, and may never do.
    let is_beside_the_point = migration.status.receiver_state == ReceiverState::Receiving
        && said == Some(TransferState::Stayed)
        && nothing_was_sent(migration, instance);
    // A destination that never claimed the migration never listened for it.
    if migration.status.node.is_some() && !destination_is_out(migration) && !is_beside_the_point {
        return Some(migration.destination());
    }
    match said {
        Some(TransferState::Stayed) => None,
        // Also of a source that is down: the guest is still its own, and when it
        // comes back it has nothing else to learn from that the guest never left.
        Some(_) => Some(from),
        None => (!source_fenced(migration)).then_some(from),
    }
}

/// Whether the source is known to be down while the guest runs on the
/// destination. It cannot let go any more, so the controller does it for it.
pub fn taken_from_a_dead_source(migration: &Migration, instance: &Instance) -> bool {
    let from = Some(migration.source());
    is_transfer(migration)
        && migration.status.completed_at.is_none()
        && source_fenced(migration)
        && migration.status.receiver_state == ReceiverState::Holding
        && !destination_is_out(migration)
        && instance.spec.node.as_deref() == from
        && instance.status.node.as_deref() == from
}

/// Whether this migration could still hand the guest back to its destination,
/// because it has not been told yet that this node is dead.
///
/// Recovery may put the guest on the node it came from. There, a migration that is
/// open and says that the destination has the guest, or is to have it, takes it away
/// from that node once more.
pub fn may_hand_back(migration: &Migration, node: &str) -> bool {
    migration.destination() == node
        && migration.status.completed_at.is_none()
        && !destination_is_out(migration)
}

/// Whether this migration leaves open where the guest is, so that a guest whose
/// node was lost must not be started anywhere yet.
pub fn holds_back_recovery(migration: &Migration) -> bool {
    is_transfer(migration)
        && migration.status.completed_at.is_none()
        && migration.status.node.is_some()
        && !destination_is_out(migration)
}

#[cfg(test)]
#[path = "handover_tests.rs"]
mod tests;
