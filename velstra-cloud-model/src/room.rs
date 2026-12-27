//! What a node has promised, whether it has counted it yet or not.
//!
//! A node reports what the guests it holds take. That is true and it is late: a
//! guest placed a moment ago is not in it, and neither is one whose memory is
//! being copied there. Whoever gives out room by the report alone gives the
//! same room out twice.
//!
//! So the promises are read from the objects that make them. Nothing is reserved
//! and nothing has to be let go: a guest that is deleted and a move that is over are
//! no longer there to be counted.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    handover::{is_open, may_be_open},
    holdings::Read,
    migration::Migration,
    resources::{Capacity, Instance, Node},
    unread::{Told, Unread},
};

/// These nodes, each with everything that is promised to it in `allocated`.
///
/// The larger of the two is taken, not the sum: what the node reports has most of
/// these guests in it already, and may have one in it that nobody can read.
///
/// The migrations have to be read before the guests. The other way round, a guest
/// that arrives in between is neither on its way nor there.
pub fn with_promises(
    nodes: Vec<Node>,
    guests: Read<'_, Instance>,
    migrations: Read<'_, Migration>,
) -> Vec<Node> {
    let promised = promised(&nodes, guests, migrations);
    let raise = |mut node: Node| {
        if let Some(promised) = promised.get(node.meta.name.id()) {
            let allocated = &mut node.status.allocated;
            allocated.vcpus = allocated.vcpus.max(promised.vcpus);
            allocated.memory_mib = allocated.memory_mib.max(promised.memory_mib);
            allocated.disk_gib = allocated.disk_gib.max(promised.disk_gib);
        }
        node
    };
    nodes.into_iter().map(raise).collect()
}

/// Promise one more guest to this node.
pub fn promise(node: &mut Node, guest: &Instance) {
    add(&mut node.status.allocated, &size_of(guest));
}

fn promised(
    nodes: &[Node],
    guests: Read<'_, Instance>,
    migrations: Read<'_, Migration>,
) -> BTreeMap<String, Capacity> {
    let arriving = arriving(nodes, migrations);
    let known = guests
        .objects
        .iter()
        .filter(|guest| !guest.meta.is_deleting())
        .map(|guest| {
            let on = node_of(guest).map(String::from).into_iter().collect();
            (guest.meta.name.to_string(), on, size_of(guest))
        });
    let unread = guests
        .unread
        .iter()
        .map(|guest| (guest.name.clone(), guest.may_be_on(nodes), size_told(guest)));

    let mut promised: BTreeMap<String, Capacity> = BTreeMap::new();
    for (name, on, size) in known.chain(unread) {
        let coming = arriving.get(&name).into_iter().flatten().cloned();
        let nodes: BTreeSet<String> = on.into_iter().chain(coming).collect();
        for node in nodes {
            add(promised.entry(node).or_default(), &size);
        }
    }
    promised
}

/// Where each guest that is being moved is going.
///
/// One a migration nobody can read is about counts too, as far as that says so: it
/// goes anywhere when the destination cannot be told. When the guest cannot be
/// told, neither can its size, and the node it goes to looks for itself before it
/// takes one.
pub(crate) fn arriving(
    nodes: &[Node],
    migrations: Read<'_, Migration>,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut arriving: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for migration in migrations.objects.iter().filter(|m| is_open(m)) {
        let to = migration.destination().to_string();
        let guest = migration.guest().to_string();
        arriving.entry(guest).or_default().insert(to);
    }
    for migration in migrations.unread.iter().filter(|m| may_be_open(m)) {
        let Told::Is(guest) = migration.text("spec/instance") else {
            continue;
        };
        let to = arriving.entry(guest.to_string()).or_default();
        match migration.text("spec/to_node") {
            Told::Is(node) => to.extend([node.to_string()]),
            Told::Nothing => {}
            Told::Unknown => to.extend(nodes.iter().map(|n| n.meta.name.id().to_string())),
        }
    }
    arriving
}

/// The node this guest takes room of: the one that holds it, or else the one it was
/// given to.
pub fn node_of(guest: &Instance) -> Option<&str> {
    [&guest.status.node, &guest.spec.node]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .find(|node| !node.is_empty())
}

fn size_of(guest: &Instance) -> Capacity {
    Capacity {
        vcpus: guest.spec.vcpus,
        memory_mib: guest.spec.memory_mib,
        disk_gib: guest.spec.root_disk_gib,
        ..Default::default()
    }
}

fn size_told(guest: &Unread) -> Capacity {
    let said = |path: &str| match guest.number(path) {
        Told::Is(number) => number,
        _ => 0,
    };
    Capacity {
        vcpus: u32::try_from(said("spec/vcpus")).unwrap_or(u32::MAX),
        memory_mib: said("spec/memory_mib"),
        disk_gib: said("spec/root_disk_gib"),
        ..Default::default()
    }
}

fn add(sum: &mut Capacity, guest: &Capacity) {
    sum.vcpus = sum.vcpus.saturating_add(guest.vcpus);
    sum.memory_mib = sum.memory_mib.saturating_add(guest.memory_mib);
    sum.disk_gib = sum.disk_gib.saturating_add(guest.disk_gib);
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        meta::{Meta, Placement, Timestamp},
        migration::{MigrationMode, MigrationSpec},
        resources::Resource,
    };

    fn meta(name: &str) -> Meta {
        Meta::new(name.parse().unwrap(), Placement::new("eu", "cell-1"))
    }

    fn node(id: &str, reported: u64) -> Node {
        let mut node = Node::new(
            meta(&format!("nodes/{id}")),
            Default::default(),
            Default::default(),
        );
        node.status.allocated.memory_mib = reported;
        node
    }

    fn guest(id: &str, given_to: Option<&str>, held_by: Option<&str>) -> Instance {
        let name = format!("projects/p1/instances/{id}");
        let mut guest = Instance::new(meta(&name), Default::default(), Default::default());
        guest.spec.memory_mib = 1024;
        guest.spec.node = given_to.map(Into::into);
        guest.status.node = held_by.map(Into::into);
        guest
    }

    fn migration(id: &str, guest: &str, to: &str) -> Migration {
        let spec = MigrationSpec {
            instance: format!("projects/p1/instances/{guest}"),
            to_node: to.into(),
            ..Default::default()
        };
        let name = format!("projects/p1/migrations/{id}");
        Resource::new(meta(&name), spec, Default::default())
    }

    fn unread(document: serde_json::Value) -> Unread {
        Unread::document("projects/p1/any/broken", document)
    }

    /// What is taken of a and of b, when a reports 512 MiB and b nothing.
    fn taken(guests: (&[Instance], &[Unread]), moves: (&[Migration], &[Unread])) -> [u64; 2] {
        let nodes = with_promises(
            vec![node("a", 512), node("b", 0)],
            Read {
                objects: guests.0,
                unread: guests.1,
            },
            Read {
                objects: moves.0,
                unread: moves.1,
            },
        );
        [0, 1].map(|n| nodes[n].status.allocated.memory_mib)
    }

    #[test]
    fn a_guest_counts_where_it_is_given_held_and_going() {
        let on = |guest: Instance| taken((&[guest], &[]), (&[], &[]));
        assert_eq!(on(guest("i", None, None)), [512, 0]);
        assert_eq!(on(guest("i", Some("b"), None)), [512, 1024]);
        // Held by the one and given to the other: it is still where it is held.
        assert_eq!(on(guest("i", Some("b"), Some("a"))), [1024, 0]);
        let mut leaving = guest("i", None, Some("b"));
        leaving.meta.deleted_at = Some(Timestamp(1));
        assert_eq!(on(leaving), [512, 0]);

        let moving = |on: &str, migration: Migration| {
            taken((&[guest("i", None, Some(on))], &[]), (&[migration], &[]))
        };
        assert_eq!(moving("a", migration("m", "i", "b")), [1024, 1024]);
        // Once, when it has arrived and the move is not finished yet.
        assert_eq!(moving("b", migration("m", "i", "b")), [512, 1024]);
        let mut finished = migration("m", "i", "b");
        finished.status.completed_at = Some(Timestamp(1));
        assert_eq!(moving("a", finished), [1024, 0]);
        let mut given_up = migration("m", "i", "b");
        given_up.meta.deleted_at = Some(Timestamp(1));
        // Its guest may arrive all the same, until both nodes have let go of it.
        assert_eq!(moving("a", given_up.clone()), [1024, 1024]);
        given_up.spec.mode = MigrationMode::Reboot;
        assert_eq!(moving("a", given_up), [1024, 0]);
    }

    /// The node may hold more than anybody else knows of.
    #[test]
    fn what_a_node_reports_is_the_least_it_has_taken() {
        let nodes = with_promises(
            vec![node("a", 4096)],
            Read {
                objects: &[guest("i", None, Some("a"))],
                unread: &[],
            },
            Read {
                objects: &[],
                unread: &[],
            },
        );
        assert_eq!(nodes[0].status.allocated.memory_mib, 4096);
    }

    #[test]
    fn what_cannot_be_read_counts_as_far_as_it_says() {
        let told =
            json!({ "spec": { "node": "b", "memory_mib": 2048 }, "status": { "node": null } });
        assert_eq!(taken((&[], &[unread(told)]), (&[], &[])), [512, 2048]);
        // It may be on either.
        let nowhere = json!({ "spec": { "memory_mib": 2048 } });
        assert_eq!(taken((&[], &[unread(nowhere)]), (&[], &[])), [2048, 2048]);

        let here = [guest("i", None, Some("a"))];
        let moving = |document| taken((&here, &[]), (&[], &[unread(document)]));
        let i = "projects/p1/instances/i";
        let to_b = json!({ "spec": { "instance": i, "to_node": "b" } });
        assert_eq!(moving(to_b), [1024, 1024]);
        assert_eq!(moving(json!({ "spec": { "instance": i } })), [1024, 1024]);
        assert_eq!(moving(json!({ "spec": { "to_node": "b" } })), [1024, 0]);
        let finished = json!({
            "spec": { "instance": i, "to_node": "b" }, "status": { "completed_at": 1 }
        });
        assert_eq!(moving(finished), [1024, 0]);
        let given_up = |mode: &str| {
            json!({ "meta": { "deleted_at": 1 },
                    "spec": { "instance": i, "to_node": "b", "mode": mode } })
        };
        assert_eq!(moving(given_up("Live")), [1024, 1024]);
        assert_eq!(moving(given_up("Reboot")), [1024, 0]);
    }
}
