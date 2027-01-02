//! The root disks that cold moves have left on this machine.
//!
//! A move copies the disk, so for a while there are two, and once it is over one of them
//! is of use to nobody: the old one here when the guest has left, or the copy when it did
//! not come. It is a tenant's data on a machine that has nothing to do with the guest. It
//! is deleted when the guest is known to need it no more, and named until it is gone.
//!
//! Nothing is deleted because something could not be read, and nothing is said to be gone.
//! Nor because of the record of a move alone: a node deletes the disk of a guest that
//! another one has only if it is written down beside it that the move has copied it, from
//! here or to here. On storage both nodes have, no move copies anything.

use std::collections::BTreeMap;

use velstra_cloud_model::{
    handover::{self, is_open},
    meta::{Condition, ConditionStatus, Timestamp, set_condition},
    migration::Migration,
    migration_record::{COPY_GONE, runs_without_the_copy},
    resources::{Instance, InstanceState},
    unread::Told,
};

use super::{Agent, Pass, reading::CellView};
use crate::{disk_transfer::DiskHere, host::HostState};

/// What became of the disk of a guest that a cold move was about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Left {
    /// Nothing of it is here.
    Nothing,
    /// It is here, and no longer needed or not known to be.
    Something,
    /// It is the disk of a guest that is this node's, or one that is being moved.
    InUse,
}

/// What the last pass has found.
#[derive(Clone, Debug, Default)]
pub(super) struct LeftDisks {
    of: BTreeMap<String, Left>,
    /// The disks that a copy to here did not replace. Their names are not those of guests,
    /// so no record of a move waits for them.
    set_aside: Vec<String>,
    /// The directories could not be looked through, or somebody's move could not be read, and it does not say whose.
    is_in_doubt: bool,
}

impl LeftDisks {
    /// The guests to name in the status of this node, or `None` when it cannot tell.
    fn named(&self) -> Option<Vec<String>> {
        let left = self.of.iter().filter(|(_, left)| **left == Left::Something);
        let left = left.map(|(guest, _)| guest.clone());
        (!self.is_in_doubt).then(|| left.chain(self.set_aside.iter().cloned()).collect())
    }
}

/// The cold moves of one guest from or to this node.
#[derive(Default)]
struct Moves<'a> {
    /// One is not over.
    is_one_open: bool,
    /// When the last one was asked for that took it away from here, and its uid.
    left: Option<(Timestamp, &'a str)>,
    /// And the last one that brought it.
    came: Option<Timestamp>,
    /// Those to here that were deleted before the guest came.
    did_not_come: Vec<&'a Migration>,
}

impl Moves<'_> {
    /// Whether the guest, which another node has, needs nothing of what is here.
    fn is_done_with(&self, guest: &Instance, here: &DiskHere) -> bool {
        let mut deleted = self.did_not_come.iter();
        self.is_one_of_two(here) && deleted.all(|migration| runs_without_the_copy(migration, guest))
    }

    /// Whether what is here was copied, so that the guest has another one.
    fn is_one_of_two(&self, here: &DiskHere) -> bool {
        self.was_sent(here) || self.is_a_copy(here)
    }

    /// Whether the move that took the guest away has copied its disk from here. It may
    /// have come back since, and gone in another way than by a move.
    fn was_sent(&self, here: &DiskHere) -> bool {
        self.left.is_some_and(|(left, by)| {
            self.came.is_none_or(|came| left > came) && here.sent_by.contains(by)
        })
    }

    /// Whether one of those that were deleted has copied here what is here. If not, it may
    /// be the very disk the guest runs from, in a directory both nodes have.
    fn is_a_copy(&self, here: &DiskHere) -> bool {
        let mut deleted = self.did_not_come.iter();
        deleted.any(|migration| here.is_copy_of(&migration.meta.uid))
    }
}

/// Write on a move to this node that was deleted whether anything of the disk is here.
pub(super) fn say_whether_the_copy_is_gone(next: &mut Migration, left: Option<&LeftDisks>) {
    let guest = next.guest().to_string();
    let (status, reason, why) = match left.and_then(|left| left.of.get(&guest)) {
        Some(Left::Nothing) => (ConditionStatus::True, "Gone", String::new()),
        Some(Left::Something) => (
            ConditionStatus::False,
            "StillThere",
            format!(
                "{} still has a copy of the guest's root disk",
                next.destination()
            ),
        ),
        Some(Left::InUse) | None => return,
    };
    let said = Condition::new(COPY_GONE, status, reason, &why, next.meta.generation);
    set_condition(&mut next.status.conditions, said);
}

impl Agent {
    /// For the status of this node. Also the files that are in the place of the root disk of
    /// a guest it has, and are not known to be that.
    pub(super) fn old_disks_seen(&self) -> Option<Vec<String>> {
        let left = self.left_disks.lock().expect("never poisoned");
        let mut named = self.other_disks.named();
        named.extend(left.as_ref().and_then(LeftDisks::named)?);
        Some(named.into_iter().collect())
    }

    /// Delete what cold moves have left here, and remember what is still there.
    pub(super) async fn clear_left_disks(
        &self,
        cell: &CellView,
        host: &HostState,
        pass: &mut Pass,
    ) {
        let mut left = LeftDisks::default();
        for (guest, moves) in self.cold_moves(cell) {
            let found = self.clear_left_disk(guest, &moves, cell, host, pass).await;
            left.of.insert(guest.to_string(), found);
        }
        for migration in cell.unread_moves().filter(|_| !self.config.shared_state) {
            match migration.text("spec/instance") {
                Told::Is(guest) => {
                    let here = self.vmm.disk_here(guest).await;
                    if here.is_ok_and(|here| here.is_none()) {
                        continue;
                    }
                    left.of.entry(guest.into()).or_insert(Left::Something);
                }
                Told::Nothing => {}
                Told::Unknown => left.is_in_doubt = true,
            }
        }
        // No move copies anything to storage that all have.
        if !self.config.shared_state {
            match self.vmm.set_aside().await {
                Ok(found) => left.set_aside = found,
                Err(error) => {
                    tracing::warn!(%error, "cannot tell whether a disk that was set aside is here");
                    left.is_in_doubt = true;
                }
            }
        }
        *self.left_disks.lock().expect("never poisoned") = Some(left);
    }

    /// By guest. None on a machine that shares its disks with others: there they are the
    /// guest's wherever it is.
    fn cold_moves<'a>(&self, cell: &'a CellView) -> BTreeMap<&'a str, Moves<'a>> {
        let me = self.config.node.as_str();
        let mut guests: BTreeMap<&str, Moves> = BTreeMap::new();
        for migration in cell.migrations.iter().filter(|_| !self.config.shared_state) {
            let is_ours = migration.source() == me || migration.destination() == me;
            if !is_ours || handover::is_transfer(migration) {
                continue;
            }
            let moves = guests.entry(migration.guest()).or_default();
            let is_from_here = migration.source() == me;
            let asked_for = migration.meta.created_at;
            match migration.status.completed_at {
                _ if is_open(migration) => moves.is_one_open = true,
                Some(_) if is_from_here => {
                    let this = Some((asked_for, migration.meta.uid.as_str()));
                    moves.left = moves.left.max(this);
                }
                Some(_) => moves.came = moves.came.max(Some(asked_for)),
                None if is_from_here => {}
                None => moves.did_not_come.push(migration),
            }
        }
        guests
    }

    async fn clear_left_disk(
        &self,
        guest: &str,
        moves: &Moves<'_>,
        cell: &CellView,
        host: &HostState,
        pass: &mut Pass,
    ) -> Left {
        let me = Some(self.config.node.as_str());
        let is_ours =
            |now: &Instance| now.status.node.as_deref() == me || now.spec.node.as_deref() == me;
        let here = match self.vmm.disk_here(guest).await {
            Ok(Some(here)) => here,
            Ok(None) => return Left::Nothing,
            Err(error) => {
                tracing::warn!(instance = %guest, %error, "cannot tell whether a disk of a guest that was moved is still here");
                return Left::Something;
            }
        };
        if cell.untouchable(guest).is_some() {
            return Left::Something;
        }
        match self.cell.instance(guest).await {
            Ok(Some(now)) if is_ours(&now) => return Left::InUse,
            // It was deleted where it went, or on its way.
            Ok(None) => {}
            // It is just arriving, or what a move that fails is started from again.
            Ok(Some(_)) if moves.is_one_open => return Left::InUse,
            // While nobody has the guest, it is not yet anybody else's.
            Ok(Some(now)) if now.status.node.is_none() || !moves.is_done_with(&now, &here) => {
                if !moves.is_one_of_two(&here) {
                    tracing::warn!(instance = %guest, "the disk of a guest that another node has is not deleted: nothing beside it says that a move has copied it. If this directory is storage that several nodes share, set VELSTRA_SHARED_STATE=1");
                }
                return Left::Something;
            }
            Ok(Some(_)) => {}
            Err(error) => {
                tracing::warn!(instance = %guest, %error, "whether this node still needs the disk of a guest that was moved cannot be read");
                return Left::Something;
            }
        }
        // To delete the disk is to end what has it open.
        let is_running = |vm: &crate::host::VmObservation| vm.state == InstanceState::Running;
        let may_run = host.vms.get(guest).is_some_and(is_running)
            || host.receivers.contains_key(guest)
            || host.unanswered.contains(guest);
        if may_run {
            tracing::warn!(instance = %guest, "a disk that a move has left here is not deleted: something still runs on it");
            return Left::Something;
        }
        match self.vmm.delete(guest).await {
            Ok(()) => {
                pass.actions += 1;
                Left::Nothing
            }
            Err(error) => {
                tracing::warn!(instance = %guest, %error, "could not delete the disk that a move has left here");
                pass.failures += 1;
                Left::Something
            }
        }
    }
}
