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

/// The condition of a guest whose root disk a node has seen. It goes with the guest from
/// node to node and is never taken back.
pub const ROOT_DISK: &str = "RootDisk";

/// Note that the root disk of this guest is there. Said once, so it changes nothing when
/// it has been noted before.
pub fn note(guest: &mut Instance) {
    if had_one(guest) {
        return;
    }
    let at_generation = guest.meta.generation;
    let made = Condition::new(ROOT_DISK, ConditionStatus::True, "Made", "", at_generation);
    set_condition(&mut guest.status.conditions, made);
}

fn had_one(guest: &Instance) -> bool {
    condition(&guest.status.conditions, ROOT_DISK).is_some()
}

/// Whether this guest has a root disk, and it is not where the guest is.
pub fn is_elsewhere(guest: &Instance, is_here: bool) -> bool {
    !is_here && guest.spec.boot_volume.is_empty() && had_one(guest)
}

/// What the node says of such a guest.
pub fn why_it_stays_down(guest: &Instance) -> String {
    format!(
        "the root disk of {name} is not on this node, and a guest that had one gets no new one \
         from its image. See that the storage with its disk is mounted here, or bring its \
         root.raw to the directory of the guest; the guest starts once it is there",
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
            note(&mut guest);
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

    #[test]
    fn a_disk_is_elsewhere_only_if_there_was_one() {
        assert!(!is_elsewhere(&guest(false), false));
        assert!(is_elsewhere(&guest(true), false));
        assert!(!is_elsewhere(&guest(true), true));
        let mut from_a_volume = guest(true);
        from_a_volume.spec.boot_volume = "projects/p1/volumes/root".into();
        assert!(!is_elsewhere(&from_a_volume, false));
    }

    /// Every write of a status wakes who watches it.
    #[test]
    fn it_is_noted_once() {
        let mut noted = guest(true);
        let before = noted.clone();
        noted.meta.generation += 1;
        note(&mut noted);
        assert_eq!(noted.status, before.status);
    }
}
