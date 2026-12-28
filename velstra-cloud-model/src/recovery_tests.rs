use super::*;
use crate::{
    ha::{FENCED_HEARTBEAT_LABEL, OnNodeLoss},
    handover::ReceiverState,
    meta::{Condition, Meta, Placement, ResourceName},
    migration::{MigrationSpec, MigrationStatus},
    resources::{InstanceSpec, InstanceStatus, NodeSpec, NodeStatus, Resource},
};

const GUEST: &str = "projects/p1/instances/i1";
const HEARD: u64 = 1_800_000_000_000;
const LATER: Timestamp = Timestamp(HEARD + 200_000);

fn meta(name: &str) -> Meta {
    Meta::new(
        ResourceName::parse(name).unwrap(),
        Placement::new("eu", "cell-1"),
    )
}

fn instance() -> Instance {
    Resource::new(
        meta(GUEST),
        InstanceSpec {
            node: Some("node-a".into()),
            on_node_loss: OnNodeLoss::Restart,
            ..Default::default()
        },
        InstanceStatus {
            state: InstanceState::Running,
            node: Some("node-a".into()),
            ..Default::default()
        },
    )
}

/// `node-a`, which is off, and an operator has said so.
fn node() -> Node {
    let mut node = Resource::new(
        meta("nodes/node-a"),
        NodeSpec {
            fence_after_s: 60,
            ..Default::default()
        },
        NodeStatus {
            last_heartbeat: Timestamp(HEARD),
            ..Default::default()
        },
    );
    let label = FENCED_HEARTBEAT_LABEL.to_string();
    node.meta.labels.insert(label, HEARD.to_string());
    node
}

/// One its destination has taken up and not answered for.
fn migration(name: &str, guest: &str, from: &str, to: &str) -> Migration {
    Resource::new(
        meta(name),
        MigrationSpec {
            instance: guest.into(),
            from_node: from.into(),
            to_node: to.into(),
            ..Default::default()
        },
        MigrationStatus {
            node: Some(to.into()),
            receiver_state: ReceiverState::Waiting,
            ..Default::default()
        },
    )
}

fn judged(migrations: Migrations) -> Result<(), NotRecoverable> {
    may_recover(&instance(), &node(), &migrations, &Ok(vec![]), LATER, 60)
}

fn readable(migration: Migration) -> Migrations {
    Migrations {
        readable: vec![migration],
        ..Default::default()
    }
}

fn unreadable(name: &str, instance: Option<&str>) -> Migrations {
    let seen = match instance {
        Some(instance) => serde_json::json!({ "spec": { "instance": instance } }),
        None => serde_json::json!({}),
    };
    Migrations {
        unreadable: vec![Unread::document(name, seen)],
        ..Default::default()
    }
}

#[test]
fn a_guest_no_migration_names_is_recovered() {
    assert_eq!(judged(Migrations::default()), Ok(()));
    let of_another = migration(
        "projects/p1/migrations/m",
        "projects/p1/instances/i2",
        "node-a",
        "node-b",
    );
    assert_eq!(judged(readable(of_another)), Ok(()));
}

/// Wherever it is stored: the node that has it may hold the guest.
#[test]
fn a_migration_of_any_project_holds_back_the_guest_it_names() {
    for project in ["projects/p1", "projects/p2"] {
        let name = format!("{project}/migrations/m");
        let away = readable(migration(&name, GUEST, "node-a", "node-b"));
        let why = judged(away).unwrap_err();
        assert!(
            matches!(&why, NotRecoverable::MayRunAtTheDestination { destination, .. } if destination == "node-b"),
            "{name}: {why:?}"
        );
        let here = readable(migration(&name, GUEST, "node-b", "node-a"));
        let why = judged(here).unwrap_err();
        assert!(
            matches!(why, NotRecoverable::MigrationNotSettled { .. }),
            "{name}: {why:?}"
        );
    }
}

/// A migration names machines and may be another project's.
#[test]
fn who_may_not_read_the_migration_is_told_neither_it_nor_its_nodes() {
    let name = "projects/p2/migrations/secret";
    let whys = [
        judged(readable(migration(name, GUEST, "node-a", "node-b"))),
        judged(readable(migration(name, GUEST, "node-b", "node-a"))),
        judged(unreadable(name, Some(GUEST))),
    ];
    for why in whys.map(Result::unwrap_err) {
        assert_eq!(why.migration(), Some(name));
        assert!(why.to_string().contains(name));
        let said = why.without_the_migration();
        for theirs in ["secret", "p2", "node-"] {
            assert!(!said.contains(theirs), "{said}");
        }
    }
}

#[test]
fn a_migration_nobody_can_read_holds_back_what_it_may_be_of() {
    let (own, other) = ("projects/p1/migrations/m", "projects/p2/migrations/m");
    let another = Some("projects/p1/instances/i2");
    for (name, instance, holds) in [
        (own, None, true),
        (own, Some(GUEST), true),
        (own, another, false),
        (other, Some(GUEST), true),
        (other, None, false),
    ] {
        let verdict = judged(unreadable(name, instance));
        let is_held = matches!(verdict, Err(NotRecoverable::MigrationUnreadable { .. }));
        assert_eq!(is_held, holds, "{name} of {instance:?}: {verdict:?}");
    }
}

/// Its node reports no state for a guest that is on its way, and none yet for one
/// it was just handed.
#[test]
fn a_guest_that_was_lost_on_the_way_counts_as_running() {
    let mut guest = instance();
    guest.status.state = InstanceState::Unknown;
    let judge = |guest: &Instance| {
        let none = Migrations::default();
        may_recover(guest, &node(), &none, &Ok(vec![]), LATER, 60)
    };
    assert_eq!(judge(&guest), Err(NotRecoverable::NotRunning));
    let label = HANDED_OVER_LABEL.to_string();
    guest.meta.labels.insert(label, "node-a".into());
    assert_eq!(judge(&guest), Ok(()));
}

/// Started from its volume it would be without what it wrote at the other place.
#[test]
fn a_guest_with_a_disk_out_of_place_waits_for_somebody_to_decide() {
    let judge = |guest: &Instance| {
        let none = Migrations::default();
        may_recover(guest, &node(), &none, &Ok(vec![]), LATER, 60)
    };
    let mut guest = instance();
    for (status, waits) in [
        (ConditionStatus::True, false),
        (ConditionStatus::False, true),
    ] {
        let said = Condition::new(DISKS_IN_PLACE, status, "WrongPlace", "", 1);
        guest.status.conditions = vec![said];
        let verdict = judge(&guest);
        let is_held = matches!(verdict, Err(NotRecoverable::DiskOutOfPlace { .. }));
        assert_eq!(is_held, waits, "{verdict:?}");
    }
    guest.spec.desired_state = DesiredState::Stopped;
    assert_eq!(judge(&guest), Ok(()));
}

/// A volume that only the lost node reaches: elsewhere the guest would wait for it. One
/// that only a third node reaches is there after the recovery as well.
#[test]
fn a_guest_whose_volume_is_only_there_waits_for_its_node() {
    use crate::reach::OnlyOn;
    let judge = |tied: Result<Vec<Tied>, String>| {
        may_recover(
            &instance(),
            &node(),
            &Migrations::default(),
            &tied,
            LATER,
            60,
        )
    };
    let on = |node: &str| Tied {
        volume: "projects/p1/volumes/data".into(),
        only_on: OnlyOn {
            pool: "pools/local".into(),
            node: node.into(),
        },
    };
    assert_eq!(judge(Ok(vec![on("node-b")])), Ok(()));
    for volumes in [vec![on("node-a")], vec![on("node-b"), on("node-a")]] {
        let why = judge(Ok(volumes)).unwrap_err();
        assert!(matches!(why, NotRecoverable::VolumeOutOfReach { .. }));
        let said = why.to_string();
        for part in ["volumes/data", "pools/local", "node-a"] {
            assert!(said.contains(part), "{said}");
        }
    }
    let object = "pools/local".to_string();
    assert_eq!(
        judge(Err(object.clone())),
        Err(NotRecoverable::VolumesUnreadable { object })
    );
}
