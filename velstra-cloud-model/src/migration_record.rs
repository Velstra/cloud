//! What is left of a move: its record, and the disks that nobody runs a guest from.
//!
//! A finished move is history. It is kept for a while, because somebody asks where a
//! guest was last week, and then it goes: nothing else would ever take it away, and
//! every evacuation leaves one for each guest.
//!
//! A move that has not finished stays, however old it is. It may still be under way,
//! and only a person can say that it is not. The one exception is a move whose guest
//! does not exist any more: that one can never finish.
//!
//! # The disks
//!
//! A cold move between two machines with disks of their own copies the root disk. One
//! that arrived leaves the old disk where the guest was. One that was deleted on the way
//! may leave a copy where it did not get to. Either is a tenant's data on a machine that
//! has nothing to do with the guest, and the record is what tells that machine so. So the
//! record stays until the machine has said that nothing is left ([`waits_for_a_disk`]):
//! the source by leaving the guest out of `status.oldDisks`, the destination by
//! [`COPY_GONE`] on the move itself, because its list may be from before the move ended.
//!
//! A machine that says nothing has not said that.

use crate::{
    handover,
    meta::{ConditionStatus, Timestamp, condition},
    migration::Migration,
    resources::{Instance, Node},
    unread::{Told, Unread},
};

/// How long the record of a move is kept once it is over.
pub const KEPT_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// For how long after its end something of a move may still be on its way: a pass that
/// began before, or the last bytes of a copy.
pub const SETTLES_MS: u64 = 60 * 1000;

/// On a cold move that was deleted, from the destination: whether nothing of the guest's
/// disk is there.
pub const COPY_GONE: &str = "CopyGone";

/// When the record of this move has been kept long enough, or `None` while the move
/// may still happen.
pub fn runs_out_at(migration: &Migration, guest_exists: bool) -> Option<Timestamp> {
    let over = match migration.status.completed_at {
        Some(at) => at.0,
        None if guest_exists => return None,
        // Nobody wrote down when the guest went. After its deadline the move was
        // given up at the latest.
        None => {
            let deadline = u64::from(migration.spec.timeout_s) * 1000;
            migration.meta.created_at.0.saturating_add(deadline)
        }
    };
    Some(Timestamp(over.saturating_add(KEPT_MS)))
}

/// Whether the guest of this move may not be deleted because of it. Until the move is
/// over, both machines act on what the guest says. After that it is a record, which stays
/// for its time whether there is such a guest or not.
///
/// One that is being deleted is not over for that: its machines may still be at it.
pub fn holds_its_guest(migration: &Migration) -> bool {
    migration.status.completed_at.is_none()
}

/// The same of one nobody can read. Only an end that it names is one.
pub fn may_hold_its_guest(migration: &Unread) -> bool {
    !matches!(migration.number("status/completed_at"), Told::Is(_))
}

/// The machine that has not said yet that nothing is left there of the disk of this
/// guest, for a move that is over or is being deleted.
///
/// `source` and `destination` are `None` when they are not in the cell any more. Such a
/// machine reads no record.
pub fn waits_for_a_disk<'a>(
    migration: &'a Migration,
    instance: Option<&Instance>,
    source: Option<&Node>,
    destination: Option<&Node>,
    now: Timestamp,
) -> Option<&'a str> {
    // A guest that was made later only has the same name.
    let from_a_volume = instance.is_some_and(|i| {
        !i.spec.boot_volume.is_empty() && i.meta.created_at <= migration.meta.created_at
    });
    if handover::is_transfer(migration) || from_a_volume {
        return None;
    }
    let is_over = migration.status.completed_at.is_some();
    let copy = !is_over && destination.is_some_and(has_its_own_disks);
    if copy && !copy_is_gone(migration, instance, now) {
        return Some(migration.destination());
    }
    // When the guest was deleted on its way, both may have one.
    let old = (is_over || instance.is_none()) && source.is_some_and(has_its_own_disks);
    if old && !source.is_some_and(|node| old_disk_is_gone(migration, node)) {
        return Some(migration.source());
    }
    None
}

fn has_its_own_disks(node: &Node) -> bool {
    !node.status.shared_state
}

/// Whether nothing is, or comes, to where this deleted move did not get.
fn copy_is_gone(migration: &Migration, instance: Option<&Instance>, now: Timestamp) -> bool {
    // It has never taken up the move, so nothing was copied there.
    if migration.status.node.is_none() {
        return true;
    }
    let to = Some(migration.destination());
    let is_there = |i: &Instance| i.spec.node.as_deref() == to || i.status.node.as_deref() == to;
    // The guest got there after all, and what is there is its disk.
    if instance.is_some_and(is_there) {
        return false;
    }
    let said = condition(&migration.status.conditions, COPY_GONE);
    said.is_some_and(|c| c.status == ConditionStatus::True)
        && migration
            .meta
            .deleted_at
            .is_some_and(|at| has_settled(at, now))
}

fn has_settled(over: Timestamp, now: Timestamp) -> bool {
    now.0.saturating_sub(over.0) >= SETTLES_MS
}

/// Whether the source has said, since this move is over, that the guest's old root disk
/// is gone.
fn old_disk_is_gone(migration: &Migration, source: &Node) -> bool {
    let over = migration.status.completed_at.or(migration.meta.deleted_at);
    let has_looked = over.is_some_and(|at| has_settled(at, source.status.last_heartbeat));
    let left = source.status.old_disks.as_ref();
    has_looked && left.is_some_and(|guests| !guests.iter().any(|g| g == migration.guest()))
}

/// Whether this machine says that it still has a disk of the guest of this cold move.
pub fn old_disk_is_left(migration: &Migration, machine: &Node) -> bool {
    let left = machine.status.old_disks.as_ref();
    !handover::is_transfer(migration)
        && left.is_some_and(|guests| guests.iter().any(|g| g == migration.guest()))
}

/// Whether the guest has proven that it needs nothing of a copy that a deleted move left
/// elsewhere: it was started again where it is, after the destination had taken it.
///
/// Its machine may be gone by the time the move is deleted, and then the copy is all
/// there is. What it said before the guest went down proves nothing.
pub fn runs_without_the_copy(migration: &Migration, instance: &Instance) -> bool {
    let taken = condition(&migration.status.conditions, handover::TAKES_THE_GUEST)
        .filter(|c| c.status == ConditionStatus::True)
        .map_or(migration.meta.created_at, |c| c.last_transition);
    let since = instance.status.started_at;
    instance.status.state == crate::resources::InstanceState::Running
        && since.is_some_and(|at| at > taken)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        meta::{Condition, Meta, Placement, ResourceName},
        migration::{MigrationMode, MigrationSpec, MigrationStatus},
        resources::{InstanceState, NodeSpec, NodeStatus},
    };

    const GUEST: &str = "projects/p1/instances/i1";
    const DELETED: Timestamp = Timestamp(5_000);
    const SETTLED: Timestamp = Timestamp(DELETED.0 + SETTLES_MS);

    fn meta(name: &str) -> Meta {
        Meta::new(ResourceName::parse(name).unwrap(), Placement::new("", ""))
    }

    fn moved(mode: MigrationMode, completed_at: Option<u64>) -> Migration {
        let mut meta = meta("projects/p1/migrations/m");
        meta.created_at = Timestamp(1_000);
        let spec = MigrationSpec {
            instance: GUEST.into(),
            from_node: "a".into(),
            to_node: "b".into(),
            mode,
            timeout_s: 60,
            ..Default::default()
        };
        let status = MigrationStatus {
            node: Some("b".into()),
            completed_at: completed_at.map(Timestamp),
            ..Default::default()
        };
        Migration::new(meta, spec, status)
    }

    fn deleted(says_gone: Option<ConditionStatus>) -> Migration {
        let mut cold = moved(MigrationMode::Reboot, None);
        cold.meta.deleted_at = Some(DELETED);
        let said = says_gone.map(|status| Condition::new(COPY_GONE, status, "R", "", 1));
        cold.status.conditions.extend(said);
        cold
    }

    /// A machine with disks of its own that has just been heard from.
    fn node(id: &str, old_disks: Option<&[&str]>) -> Node {
        let status = NodeStatus {
            old_disks: old_disks.map(|left| left.iter().map(|g| g.to_string()).collect()),
            last_heartbeat: SETTLED,
            ..Default::default()
        };
        Node::new(meta(&format!("nodes/{id}")), NodeSpec::default(), status)
    }

    fn guest(on: &str) -> Instance {
        let mut guest = Instance::new(meta(GUEST), Default::default(), Default::default());
        guest.meta.created_at = Timestamp(500);
        guest.spec.node = Some(on.into());
        guest.status.node = Some(on.into());
        guest
    }

    /// What it was moved from stays a tenant's data, whoever has its name by now.
    #[test]
    fn a_later_guest_of_the_same_name_answers_for_no_disk() {
        let done = moved(MigrationMode::Reboot, Some(DELETED.0));
        let (from, to) = (node("a", Some(&[GUEST])), node("b", Some(&[])));
        let mut boots_from_a_volume = guest("b");
        boots_from_a_volume.spec.boot_volume = "projects/p1/volumes/root".into();
        for (made_at, waits) in [(500, false), (9_000, true)] {
            boots_from_a_volume.meta.created_at = Timestamp(made_at);
            let guest = Some(&boots_from_a_volume);
            let on = waits_for_a_disk(&done, guest, Some(&from), Some(&to), SETTLED);
            assert_eq!(on, waits.then_some("a"), "{made_at}");
        }
    }

    #[test]
    fn only_the_end_of_a_move_lets_go_of_its_guest() {
        let mut live = moved(MigrationMode::Live, None);
        assert!(holds_its_guest(&live) && holds_its_guest(&deleted(None)));
        live.meta.deleted_at = Some(DELETED);
        assert!(holds_its_guest(&live));
        live.status.completed_at = Some(DELETED);
        assert!(!holds_its_guest(&live));
    }

    #[test]
    fn a_record_runs_out_a_while_after_the_move_is_over() {
        let done = moved(MigrationMode::Live, Some(5_000));
        for guest_exists in [true, false] {
            let at = runs_out_at(&done, guest_exists);
            assert_eq!(at, Some(Timestamp(5_000 + KEPT_MS)));
        }
    }

    /// However old it is. It may still be under way.
    #[test]
    fn an_open_move_never_runs_out_while_its_guest_exists() {
        let open = moved(MigrationMode::Live, None);
        assert_eq!(runs_out_at(&open, true), None);
        let at = runs_out_at(&open, false);
        assert_eq!(at, Some(Timestamp(1_000 + 60_000 + KEPT_MS)));
    }

    #[test]
    fn a_finished_cold_move_waits_until_its_source_says_that_the_disk_is_gone() {
        let done = moved(MigrationMode::Reboot, Some(DELETED.0));
        let (there, to) = (guest("b"), node("b", Some(&[])));
        let waits = |m: &Migration, i: &Instance, from: Option<&Node>| {
            waits_for_a_disk(m, Some(i), from, Some(&to), SETTLED).map(str::to_string)
        };
        let a = Some("a".to_string());
        assert_eq!(waits(&done, &there, Some(&node("a", Some(&[GUEST])))), a);
        // One that has not looked, or is too old to say, has not said so.
        assert_eq!(waits(&done, &there, Some(&node("a", None))), a);
        let mut before = node("a", Some(&[]));
        before.status.last_heartbeat = Timestamp(SETTLED.0 - 1);
        assert_eq!(waits(&done, &there, Some(&before)), a);

        let mine = "projects/p1/instances/other";
        assert_eq!(waits(&done, &there, Some(&node("a", Some(&[mine])))), None);
        assert_eq!(waits(&done, &there, None), None, "it is not in the cell");
        let mut shared = node("a", None);
        shared.status.shared_state = true;
        assert_eq!(waits(&done, &there, Some(&shared)), None);
        let mut from_a_volume = there.clone();
        from_a_volume.spec.boot_volume = "projects/p1/volumes/v".into();
        assert_eq!(waits(&done, &from_a_volume, Some(&node("a", None))), None);
        let live = moved(MigrationMode::Live, Some(DELETED.0));
        assert_eq!(waits(&live, &there, Some(&node("a", None))), None);
    }

    #[test]
    fn a_deleted_cold_move_waits_until_its_destination_says_that_nothing_is_left() {
        use ConditionStatus::{False, True, Unknown};
        let (stays, from) = (guest("a"), node("a", None));
        // What it lists says nothing: the list may be from before.
        let to = node("b", Some(&[]));
        let waits = |m: &Migration, i: &Instance, to: Option<&Node>, now| {
            waits_for_a_disk(m, Some(i), Some(&from), to, now).map(str::to_string)
        };
        let b = Some("b".to_string());
        for said in [None, Some(False), Some(Unknown)] {
            assert_eq!(waits(&deleted(said), &stays, Some(&to), SETTLED), b);
        }
        let gone = deleted(Some(True));
        assert_eq!(waits(&gone, &stays, Some(&to), SETTLED), None);
        // The last of the copy may still be on its way.
        let early = Timestamp(SETTLED.0 - 1);
        assert_eq!(waits(&gone, &stays, Some(&to), early), b);
        // The guest got there: that is its disk, and the source has the old one.
        assert_eq!(waits(&gone, &guest("b"), Some(&to), SETTLED), b);
        assert_eq!(waits(&deleted(None), &stays, None, SETTLED), None);
        let mut never_taken_up = deleted(None);
        never_taken_up.status.node = None;
        assert_eq!(waits(&never_taken_up, &stays, Some(&to), SETTLED), None);
    }

    #[test]
    fn both_may_have_a_disk_of_a_guest_that_was_deleted_on_its_way() {
        let to = node("b", Some(&[]));
        let waits = |m: &Migration, from: &Node| {
            waits_for_a_disk(m, None, Some(from), Some(&to), SETTLED).map(str::to_string)
        };
        let gone = deleted(Some(ConditionStatus::True));
        assert_eq!(waits(&gone, &node("a", None)), Some("a".into()));
        assert_eq!(
            waits(&deleted(None), &node("a", Some(&[]))),
            Some("b".into())
        );
        assert_eq!(waits(&gone, &node("a", Some(&[]))), None);
    }

    #[test]
    fn a_guest_needs_no_copy_once_it_was_started_again() {
        let mut cold = deleted(None);
        let mut taken = Condition::new(
            handover::TAKES_THE_GUEST,
            ConditionStatus::True,
            "Ready",
            "",
            1,
        );
        taken.last_transition = Timestamp(3_000);
        cold.status.conditions.push(taken);
        for (state, started_at, does) in [
            (InstanceState::Running, Some(3_001), true),
            // It has not gone down for the move, or nobody has said so yet.
            (InstanceState::Running, Some(3_000), false),
            (InstanceState::Running, None, false),
            (InstanceState::Failed, Some(3_001), false),
            (InstanceState::Stopped, None, false),
        ] {
            let mut stays = guest("a");
            stays.status.state = state;
            stays.status.started_at = started_at.map(Timestamp);
            assert_eq!(runs_without_the_copy(&cold, &stays), does, "{state:?}");
        }
    }
}
