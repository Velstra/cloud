//! A guest gets one root disk, made from its image the first time a node takes it. What
//! it has written since is on that disk and nowhere else.
//!
//! So a guest that had one is never given another: where its disk is not, it stays down.
//! A new disk would start it as a machine that has forgotten everything, under a name
//! that is known, and a later move could take that disk for the guest's.

use crate::{
    meta::{Condition, ConditionStatus, condition, set_condition},
    resources::Instance,
};

/// What the nodes know of the root disk of a guest. It goes with the guest from node to
/// node. True once a node has seen the disk, and never taken back.
pub const ROOT_DISK: &str = "RootDisk";

/// The reason while none was made yet. Only then is one made.
pub(crate) const NOT_MADE: &str = "NotMade";

/// The reason while the guest never had a disk, and a file is in its place that is not known
/// to be one of it. Once that is gone, the guest gets its own.
pub(crate) const LEFT_THERE: &str = "LeftThere";

/// What a node sees of the root disk of a guest that is its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seen {
    Here,
    /// It is not here, and the guest runs or may run: then there was one.
    NotWhileItRuns,
    /// It is not here, and a move has brought the guest.
    NotAfterAMove,
    Not,
}

/// Note what is seen of the root disk of this guest.
///
/// One that a move has brought without a word about its disk comes from a node that says
/// nothing of it. Then it counts as one that had a disk: an old agent that could not make
/// one is rarer than one that left the disk behind.
///
/// Says nothing again that is noted already, as every change wakes who watches the guest.
pub fn note(guest: &mut Instance, seen: Seen) {
    let before = condition(&guest.status.conditions, ROOT_DISK);
    let (status, reason) = match (seen, before) {
        (Seen::Here, Some(before)) if before.status == ConditionStatus::True => return,
        (Seen::Here, _) => (ConditionStatus::True, "Made"),
        (Seen::NotWhileItRuns, before)
            if before.is_none_or(|c| [NOT_MADE, LEFT_THERE].contains(&c.reason.as_str())) =>
        {
            (ConditionStatus::False, "NotFound")
        }
        // What was in its place is gone.
        (_, Some(before)) if before.reason == LEFT_THERE => (ConditionStatus::Unknown, NOT_MADE),
        (_, Some(_)) => return,
        (Seen::Not, None) => (ConditionStatus::Unknown, NOT_MADE),
        (_, None) => (ConditionStatus::False, "NotFound"),
    };
    let said = Condition::new(ROOT_DISK, status, reason, "", guest.meta.generation);
    set_condition(&mut guest.status.conditions, said);
}

/// Or may have had one: what is in the place of its disk has to be decided on first.
fn had_one(guest: &Instance) -> bool {
    condition(&guest.status.conditions, ROOT_DISK).is_some_and(|c| c.reason != NOT_MADE)
}

/// Whether this guest has had a root disk, as far as anybody knows.
pub fn was_made(guest: &Instance) -> bool {
    guest.spec.boot_volume.is_empty() && is_known_to_be_made(guest)
}

/// Whether a node has said that there is such a disk, whatever the guest boots from by
/// now. Once that is said it is never taken back.
pub fn is_known_to_be_made(guest: &Instance) -> bool {
    had_one(guest) && !has_none_yet(guest)
}

/// Whether this guest has a root disk, and it is not where the guest is.
pub fn is_elsewhere(guest: &Instance, is_here: bool) -> bool {
    !is_here && guest.spec.boot_volume.is_empty() && had_one(guest)
}

/// Whether none was made for this guest yet, so that it can get one anywhere.
pub fn has_none_yet(guest: &Instance) -> bool {
    condition(&guest.status.conditions, ROOT_DISK)
        .is_some_and(|c| [NOT_MADE, LEFT_THERE].contains(&c.reason.as_str()))
}

/// What the node says of such a guest. One that runs has the file open that was removed,
/// and nobody else has it.
pub fn what_is_wrong(guest: &Instance, is_running: bool) -> String {
    if is_running {
        return format!(
            "the root disk of {name} was removed from this node while the guest runs, which has \
             the only copy open: do not stop or move it before what is on it is saved. Once it \
             is down it gets no new one from its image",
            name = guest.meta.name
        );
    }
    format!(
        "the root disk of {name} is not on this node, and a guest that had one gets no new one \
         from its image. See that the storage with its disk is mounted here, or bring its \
         root.raw, and root.id after it, to the directory of the guest; the guest starts once it \
         is there",
        name = guest.meta.name
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        meta::{Meta, Placement, ResourceName},
        reconcile::{Action, StartGate, reconcile_instance},
        resources::{DesiredState, InstanceSpec, InstanceState, InstanceStatus},
    };

    fn guest(had_a_disk: bool) -> Instance {
        let name = ResourceName::parse("projects/p1/instances/i1").unwrap();
        let spec = InstanceSpec {
            image: "sha256:abc".into(),
            root_disk_gib: 20,
            ..Default::default()
        };
        let meta = Meta::new(name, Placement::new("eu", "cell-1"));
        let mut guest = Instance::new(meta, spec, InstanceStatus::default());
        if had_a_disk {
            note(&mut guest, Seen::Here);
        }
        guest
    }

    fn asked(guest: &Instance, is_here: bool) -> Vec<Action> {
        let now = crate::meta::Timestamp(1_000);
        reconcile_instance(guest, false, &[], is_here, None, StartGate::Go, now)
    }

    #[test]
    fn only_a_guest_that_never_had_a_disk_gets_one() {
        let first = asked(&guest(false), false);
        assert!(first.iter().any(|a| matches!(a, Action::PullImage { .. })));
        assert!(first.iter().any(|a| matches!(a, Action::CreateDisk { .. })));

        let states = [
            InstanceState::Unknown,
            InstanceState::Stopped,
            InstanceState::Failed,
            InstanceState::Running,
        ];
        for state in states {
            let mut guest = guest(true);
            guest.status.state = state;
            assert_eq!(asked(&guest, false), [], "{state:?}");
        }
    }

    #[test]
    fn a_guest_without_its_disk_is_stopped_and_deleted_as_any_other() {
        let mut guest = guest(true);
        guest.status.state = InstanceState::Running;
        guest.spec.desired_state = DesiredState::Stopped;
        let stops = |a: &Action| matches!(a, Action::StopVm { .. });
        assert!(asked(&guest, false).iter().any(stops));

        guest.meta.deleted_at = Some(crate::meta::Timestamp(1));
        let deletes = |a: &Action| matches!(a, Action::DeleteVm { .. });
        assert!(asked(&guest, false).iter().any(deletes));
    }

    #[test]
    fn it_starts_when_its_disk_is_there() {
        let starts = |a: &Action| matches!(a, Action::StartVm { .. });
        assert!(asked(&guest(true), true).iter().any(starts));
    }

    /// A tenant is told by these words what became of the disk.
    #[test]
    fn a_guest_that_runs_is_not_to_be_stopped() {
        let said = what_is_wrong(&guest(true), true);
        assert!(said.contains("do not stop or move it"), "{said}");
        let said = what_is_wrong(&guest(true), false);
        assert!(said.contains("the guest starts once it is there"), "{said}");
    }

    #[test]
    fn a_disk_is_elsewhere_only_if_there_was_one() {
        assert!(!is_elsewhere(&guest(false), false));
        assert!(is_elsewhere(&guest(true), false));
        assert!(!is_elsewhere(&guest(true), true));
        let mut from_a_volume = guest(true);
        from_a_volume.spec.boot_volume = "projects/p1/volumes/root".into();
        assert!(!is_elsewhere(&from_a_volume, false));
    }

    /// Who relies on it may have read it long ago.
    #[test]
    fn that_a_disk_was_made_is_never_taken_back() {
        for first in [Seen::Here, Seen::NotWhileItRuns, Seen::NotAfterAMove] {
            let mut guest = guest(false);
            assert!(!is_known_to_be_made(&guest));
            note(&mut guest, Seen::Not);
            assert!(!is_known_to_be_made(&guest));
            let mut guest = self::guest(false);
            note(&mut guest, first);
            for next in [
                Seen::Not,
                Seen::NotAfterAMove,
                Seen::NotWhileItRuns,
                Seen::Here,
            ] {
                note(&mut guest, next);
                assert!(is_known_to_be_made(&guest), "{first:?}, {next:?}");
                crate::disk_id::note_another(&mut guest);
                crate::disk_id::note_taken(&mut guest, "node-b", false);
                assert!(is_known_to_be_made(&guest), "{first:?}, {next:?}");
            }
            guest.spec.boot_volume = "projects/p1/volumes/root".into();
            assert!(is_known_to_be_made(&guest) && !was_made(&guest));
        }
    }

    /// Every write of a status wakes who watches it.
    #[test]
    fn it_is_noted_once() {
        let mut noted = guest(true);
        let before = noted.clone();
        noted.meta.generation += 1;
        for seen in [
            Seen::Here,
            Seen::Not,
            Seen::NotAfterAMove,
            Seen::NotWhileItRuns,
        ] {
            note(&mut noted, seen);
            assert_eq!(noted.status, before.status);
        }
    }

    #[test]
    fn one_that_has_none_yet_gets_it_also_after_a_move() {
        let mut guest = guest(false);
        note(&mut guest, Seen::Not);
        for seen in [Seen::Not, Seen::NotAfterAMove] {
            note(&mut guest, seen);
            assert!(!is_elsewhere(&guest, false));
        }
        note(&mut guest, Seen::Here);
        assert!(is_elsewhere(&guest, false));
    }

    /// Nobody starts one without a disk, whatever was noted of it before.
    #[test]
    fn one_that_runs_had_a_disk() {
        for is_noted in [false, true] {
            let mut guest = guest(false);
            if is_noted {
                note(&mut guest, Seen::Not);
            }
            note(&mut guest, Seen::NotWhileItRuns);
            assert!(is_elsewhere(&guest, false), "{is_noted}");
        }
    }

    /// The node it comes from has said nothing of the disk.
    #[test]
    fn one_that_a_move_brought_without_a_word_had_a_disk() {
        let mut guest = guest(false);
        note(&mut guest, Seen::NotAfterAMove);
        assert!(is_elsewhere(&guest, false));
        // And the record of the move may be gone by the next pass.
        note(&mut guest, Seen::Not);
        assert!(is_elsewhere(&guest, false));
        note(&mut guest, Seen::Here);
        let said = condition(&guest.status.conditions, ROOT_DISK).unwrap();
        assert_eq!(said.status, ConditionStatus::True);
    }
}
