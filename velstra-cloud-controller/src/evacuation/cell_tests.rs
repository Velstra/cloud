//! Nodes of a whole cell being emptied, with the guests arriving where they are
//! sent: never more than fits there, by what is there and by what is on its way.

use std::{collections::BTreeMap, sync::Arc};

use velstra_cloud_model::{migration::Migration, resources::Instance};
use velstra_cloud_store::{MemoryStore, Store};

use super::{
    tests::{a_guest, a_node, the_image},
    *,
};

const GUEST_MIB: u64 = 4096;

struct Cell {
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    nodes: TypedStore<NodeSpec, NodeStatus>,
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    controller: EvacuationController,
}

impl Cell {
    async fn new(nodes: &[Node]) -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cell = Self {
            instances: TypedStore::new(store.clone(), "cell-1", "instances"),
            nodes: TypedStore::new(store.clone(), "cell-1", "nodes"),
            migrations: TypedStore::new(store.clone(), "cell-1", "migrations"),
            controller: EvacuationController::new(
                TypedStore::new(store.clone(), "cell-1", "instances"),
                TypedStore::new(store.clone(), "cell-1", "nodes"),
                TypedStore::new(store.clone(), "cell-1", "migrations"),
                the_image(&store).await,
            ),
        };
        for node in nodes {
            cell.nodes.create(node, &test()).await.unwrap();
        }
        cell
    }

    async fn guests(&self, on: &str, count: usize) {
        for n in 0..count {
            let guest = a_guest(&format!("{on}-{n}"), on, GUEST_MIB);
            self.instances.create(&guest, &test()).await.unwrap();
        }
    }

    async fn empty(&self, node: &str) {
        let name = format!("nodes/{node}");
        let object = self.nodes.get(&name).await.unwrap().unwrap();
        self.controller
            .reconcile(&name, Some(&object))
            .await
            .unwrap();
    }

    /// Ask for this node to be emptied, or for no more of it.
    async fn set_emptying(&self, node: &str, emptying: bool) {
        let name = format!("nodes/{node}");
        let mut object = self.nodes.get(&name).await.unwrap().unwrap();
        object.spec.evacuate = emptying;
        object.spec.schedulable = !emptying;
        object.meta.generation += 1;
        self.nodes.update(&object, &test()).await.unwrap();
    }

    async fn migrations(&self) -> Vec<Migration> {
        self.migrations.list().await.unwrap()
    }

    /// How much was sent to each node, whether it is there yet or not.
    async fn sent(&self) -> BTreeMap<String, u64> {
        let mut sent = BTreeMap::new();
        for migration in self.migrations().await {
            *sent.entry(migration.spec.to_node).or_default() += GUEST_MIB;
        }
        sent
    }

    /// The guest of this migration runs at its destination. What the destination
    /// reports about itself is still from before.
    async fn arrives(&self, migration: &Migration) {
        let to = migration.spec.to_node.as_str();
        let name = &migration.spec.instance;
        type Step<'a> = (Writer, &'a dyn Fn(&mut Instance));
        let steps: [Step; 3] = [
            (Writer::agent(&migration.spec.from_node), &|guest| {
                guest.status.node = None
            }),
            (test(), &|guest| {
                guest.spec.node = Some(to.into());
                guest.meta.generation += 1;
            }),
            (Writer::agent(to), &|guest| {
                guest.status.node = Some(to.into())
            }),
        ];
        for (who, step) in steps {
            let mut guest = self.instances.get(name).await.unwrap().unwrap();
            step(&mut guest);
            self.instances.update(&guest, &who).await.unwrap();
        }
        let mut done = migration.clone();
        done.status.completed_at = Some(velstra_cloud_model::meta::Timestamp::now());
        self.migrations
            .update(&done, &Writer::agent(to))
            .await
            .unwrap();
    }
}

fn test() -> Writer {
    Writer::controller("test")
}

fn assert_within(sent: &BTreeMap<String, u64>, room: &[(&str, u64)]) {
    for (node, room) in room {
        let sent = sent.get(*node).copied().unwrap_or(0);
        assert!(sent <= *room, "{sent} MiB were sent to {node}, {room} fit");
    }
}

/// Ten guests, and room for eight of them on three machines of different size.
#[tokio::test]
async fn a_node_is_emptied_only_as_far_as_the_others_have_room() {
    let room = [("node-b", 16384), ("node-c", 12288), ("node-d", 4096)];
    let mut nodes = vec![a_node("node-a", true, 65536)];
    nodes.extend(room.iter().map(|(id, mib)| a_node(id, false, *mib)));
    let cell = Cell::new(&nodes).await;
    cell.guests("node-a", 10).await;

    cell.empty("node-a").await;
    let sent = cell.sent().await;
    assert_within(&sent, &room);
    assert_eq!(sent.values().sum::<u64>(), 8 * GUEST_MIB, "{sent:?}");

    // Nothing more, while they are on their way and once they have arrived. That
    // the machines have not counted them yet is not room.
    cell.empty("node-a").await;
    assert_eq!(cell.sent().await, sent);
    for migration in cell.migrations().await {
        cell.arrives(&migration).await;
        cell.empty("node-a").await;
    }
    assert_eq!(cell.sent().await, sent);

    // The two that are left go as soon as there is somewhere to go.
    let another = a_node("node-e", false, 65536);
    cell.nodes.create(&another, &test()).await.unwrap();
    cell.empty("node-a").await;
    assert_eq!(cell.sent().await["node-e"], 2 * GUEST_MIB);
}

/// Two nodes emptied at once do not both count on the same room.
#[tokio::test]
async fn two_nodes_emptied_at_once_share_the_room_there_is() {
    let room = [("node-b", 16384), ("node-c", 12288), ("node-d", 4096)];
    let mut nodes = vec![a_node("node-a", true, 65536), a_node("node-z", true, 65536)];
    nodes.extend(room.iter().map(|(id, mib)| a_node(id, false, *mib)));
    let cell = Cell::new(&nodes).await;
    cell.guests("node-a", 5).await;
    cell.guests("node-z", 5).await;

    cell.empty("node-a").await;
    cell.empty("node-z").await;

    let sent = cell.sent().await;
    assert_within(&sent, &room);
    assert_eq!(sent.values().sum::<u64>(), 8 * GUEST_MIB, "{sent:?}");
}

/// A guest that was moved once is moved again when its new machine is emptied, and
/// every move has a name of its own. The finished ones are still there.
#[tokio::test]
async fn a_guest_is_moved_off_every_node_that_is_emptied() {
    let cell = Cell::new(&[
        a_node("node-a", false, 65536),
        a_node("node-b", false, 65536),
    ])
    .await;
    cell.guests("node-a", 1).await;

    let moves = [
        ("node-a", "node-b", "node-a-0-off-node-a"),
        ("node-b", "node-a", "node-a-0-off-node-b"),
        ("node-a", "node-b", "node-a-0-off-node-a-2"),
        ("node-b", "node-a", "node-a-0-off-node-b-2"),
        ("node-a", "node-b", "node-a-0-off-node-a-3"),
    ];
    for (from, to, id) in moves {
        cell.set_emptying(from, true).await;
        cell.empty(from).await;
        // Once, however often it is asked for.
        cell.empty(from).await;
        let asked = cell.migrations().await;
        let mut open = asked.iter().filter(|m| m.status.completed_at.is_none());
        let migration = open
            .next()
            .unwrap_or_else(|| panic!("{from} kept its guest"));
        assert_eq!(migration.meta.name.id(), id);
        assert_eq!(migration.spec.from_node, from);
        assert_eq!(migration.spec.to_node, to);
        assert!(open.next().is_none(), "one guest is moved twice at once");
        cell.arrives(migration).await;
        cell.set_emptying(from, false).await;
    }
}
