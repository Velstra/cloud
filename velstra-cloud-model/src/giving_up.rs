//! When a cold move is given up: because its destination does not answer any more, or
//! because the guest's root disk cannot follow it.
//!
//! A cold move stops the guest before anything starts it elsewhere. If the machine that is
//! to start it goes silent in between, the guest would stay off until somebody deletes the
//! move. So the control plane does that, and the guest is started where it was: its disk
//! there is whole for as long as the destination has not taken the guest.
//!
//! A move is asked for while both nodes share their storage or the source can copy the
//! disk. An agent that has lost that setting since gives no guest away, and nothing but a
//! change of its configuration would let the move go on.
//!
//! # Two steps that exclude each other
//!
//! Assigning the guest to the destination is a write to the instance, and deleting a move
//! one to the migration. Two controllers, of which one does not know yet that it leads no
//! more, could do one each. So it is decided on the instance: with [`GIVEN_UP_LABEL`] on
//! it, it is not assigned to the destination of that move any more, and it does not get the
//! label once it is. The store takes one of the two writes. The migration is deleted
//! afterwards, by whoever sees the label.

use crate::{
    handover::{is_accepted, is_open, is_transfer},
    meta::Timestamp,
    migration::{Migration, MigrationMode},
    reconcile::NODE_SILENT_AFTER_MS,
    resources::{Instance, Node},
};

/// On an instance the uid of the last move of it that was given up, and on that move when
/// that was, in milliseconds.
pub const GIVEN_UP_LABEL: &str = "velstra.io/move-given-up";

/// Beside [`GIVEN_UP_LABEL`] on both, if the root disk could not follow: the node that is
/// not told that it shares its storage. Without it the destination was silent.
pub const NOT_SHARING_LABEL: &str = "velstra.io/move-given-up-not-sharing";

/// How long the record of such a move stays at least, for whoever asks what became of it.
pub const TOLD_FOR_MS: u64 = 24 * 60 * 60 * 1000;

/// Whether it is decided that this move is given up.
pub fn is_decided(migration: &Migration, instance: &Instance) -> bool {
    let decided = instance.meta.labels.get(GIVEN_UP_LABEL);
    decided.is_some_and(|uid| *uid == migration.meta.uid)
}

/// When this move was given up, if it was.
pub fn given_up_at(migration: &Migration) -> Option<Timestamp> {
    let at = migration.meta.labels.get(GIVEN_UP_LABEL)?;
    Some(Timestamp(at.parse().unwrap_or_default()))
}

/// Whether the guest is, or is about to be, down for a move that can still be taken back:
/// the destination has said yes, and nobody but the source has the guest. A transfer is
/// never given up here, because its guest may run at the other end.
pub fn is_possible(migration: &Migration, instance: &Instance) -> bool {
    let from = migration.source();
    !is_transfer(migration)
        && is_open(migration)
        && is_accepted(migration)
        && instance.spec.node.as_deref() == Some(from)
        && instance.status.node.as_deref().is_none_or(|on| on == from)
}

/// Whether nothing has come from this node for too long. One that is not in the cell any
/// more does not answer either.
pub fn is_silent(node: Option<&Node>, now: Timestamp) -> bool {
    node.is_none_or(|node| {
        let quiet = node.status.last_heartbeat.age(now);
        quiet.as_millis() > u128::from(NODE_SILENT_AFTER_MS)
    })
}

/// The node of the two because of which the root disk of this guest cannot follow it, if
/// there is one. What is on a volume follows with it. Two nodes that share their storage
/// have one disk, and a cold move can take it along if the source has a transfer to the
/// destination.
///
/// Like the agent of the source, which copies nothing once it is told to share.
pub fn node_that_keeps_the_disk<'a>(
    instance: &Instance,
    mode: MigrationMode,
    from: &'a Node,
    to: &'a Node,
) -> Option<&'a str> {
    let targets = &from.status.local_migration_targets;
    let is_copied = mode == MigrationMode::Reboot
        && !from.status.shared_state
        && targets.iter().any(|node| node == to.meta.name.id());
    if !instance.spec.boot_volume.is_empty() || is_copied {
        return None;
    }
    let mut both = [from, to].into_iter();
    let node = both.find(|node| !node.status.shared_state)?;
    Some(node.meta.name.id())
}

/// Whether a cold move whose disk cannot follow can be ended: the source has the guest, so
/// it has let go of nothing. Once it has, the disk was copied, or both had it.
pub fn is_refusable(migration: &Migration, instance: &Instance) -> bool {
    let from = Some(migration.source());
    !is_transfer(migration)
        && is_open(migration)
        && instance.spec.node.as_deref() == from
        && instance.status.node.as_deref() == from
}

/// What there is to do about a root disk that cannot follow, because `node` is not told
/// that it shares its storage.
pub fn cannot_follow(migration: &Migration, node: &str) -> String {
    let (from, to) = (migration.source(), migration.destination());
    format!(
        "the guest stays on {from}: its root disk cannot follow it to {to}. {node} is not told \
         that it shares its storage, and {from} has no disk transfer to {to} that this move \
         could use. If both nodes have the same storage, set `VELSTRA_SHARED_STATE=1` on both; \
         if each has its own, set `VELSTRA_DISK_TRANSFER_CONFIG` on {from} and move the guest \
         in `Reboot` mode"
    )
}

/// The reason of `Moved` for it.
pub const DISK_CANNOT_FOLLOW: &str = "RootDiskIsNotShared";

/// The word and the sentence for whoever asks.
pub fn reason(migration: &Migration) -> (&'static str, String) {
    match migration.meta.labels.get(NOT_SHARING_LABEL) {
        Some(node) => (DISK_CANNOT_FOLLOW, cannot_follow(migration, node)),
        None => ("GivenUp", went_silent(migration)),
    }
}

fn went_silent(migration: &Migration) -> String {
    format!(
        "{} stopped answering before it had taken the guest, so the move was given up and the \
         guest stays on {}",
        migration.destination(),
        migration.source()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handover::TAKES_THE_GUEST,
        meta::{Condition, ConditionStatus, Meta, Placement, ResourceName},
        migration::{MigrationMode, MigrationSpec, MigrationStatus, should_reassign},
    };

    const GUEST: &str = "projects/p1/instances/i1";

    fn meta(name: &str) -> Meta {
        Meta::new(ResourceName::parse(name).unwrap(), Placement::new("", ""))
    }

    /// One whose destination has said yes.
    fn moved(mode: MigrationMode) -> Migration {
        let spec = MigrationSpec {
            instance: GUEST.into(),
            from_node: "a".into(),
            to_node: "b".into(),
            mode,
            ..Default::default()
        };
        let yes = Condition::new(TAKES_THE_GUEST, ConditionStatus::True, "Ready", "", 1);
        let status = MigrationStatus {
            node: Some("b".into()),
            conditions: vec![yes],
            ..Default::default()
        };
        Migration::new(meta("projects/p1/migrations/m"), spec, status)
    }

    fn guest(assigned: &str, on: Option<&str>) -> Instance {
        let mut guest = Instance::new(meta(GUEST), Default::default(), Default::default());
        guest.spec.node = Some(assigned.into());
        guest.status.node = on.map(str::to_string);
        guest
    }

    /// Whatever the two ends have done, a guest is assigned or kept, never both.
    #[test]
    fn once_it_is_given_up_the_guest_is_not_assigned() {
        let cold = moved(MigrationMode::Reboot);
        let mut waits = guest("a", None);
        assert!(should_reassign(&cold, &waits));
        let labels = &mut waits.meta.labels;
        labels.insert(GIVEN_UP_LABEL.into(), cold.meta.uid.clone());
        assert!(!should_reassign(&cold, &waits));
        // The next move is another one.
        let mut next = cold;
        next.meta.uid = "another".into();
        assert!(should_reassign(&next, &waits));
    }

    #[test]
    fn a_guest_that_somebody_else_may_have_is_not_taken_back() {
        let cold = moved(MigrationMode::Reboot);
        assert!(is_possible(&cold, &guest("a", Some("a"))));
        assert!(is_possible(&cold, &guest("a", None)));
        assert!(!is_possible(&cold, &guest("b", None)));
        assert!(!is_possible(&cold, &guest("b", Some("b"))));
        assert!(!is_possible(&cold, &guest("a", Some("b"))));
        for mode in [MigrationMode::Live, MigrationMode::PostCopy] {
            assert!(!is_possible(&moved(mode), &guest("a", None)));
        }
        let mut over = [cold.clone(), cold.clone(), cold];
        over[0].status.completed_at = Some(Timestamp(1));
        over[1].meta.deleted_at = Some(Timestamp(1));
        // Until it has said yes, nothing is stopped for it.
        over[2].status.conditions.clear();
        for over in over {
            assert!(!is_possible(&over, &guest("a", None)));
        }
    }

    #[test]
    fn a_node_is_silent_after_a_while() {
        let mut node = Node::new(meta("nodes/b"), Default::default(), Default::default());
        node.status.last_heartbeat = Timestamp(1_000);
        let silent = |by| is_silent(Some(&node), Timestamp(1_000 + by));
        assert!(!silent(NODE_SILENT_AFTER_MS));
        assert!(silent(NODE_SILENT_AFTER_MS + 1));
        assert!(is_silent(None, Timestamp(0)));
    }
}
