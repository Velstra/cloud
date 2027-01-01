//! Nodes of a whole cell being emptied, with the guests arriving where they are
//! sent: never more than fits there, by what is there and by what is on its way.

use std::{collections::BTreeMap, sync::Arc};

use velstra_cloud_model::{
    handover::{GuestTransfer, TransferState},
    meta::{Condition, ConditionStatus, set_condition},
    migration::Migration,
    resources::Instance,
};
use velstra_cloud_store::{MemoryStore, Store};

use super::{
    refused::GIVEN_UP_AFTER_MS,
    tests::{a_guest, a_node},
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

/// What a destination says that does not take the guest, of a move this old.
async fn refuses(cell: &Cell, migration: &Migration, age_ms: u64) {
    let at = migration.meta.name.to_string();
    let to = migration.spec.to_node.clone();
    let mut migration = cell.migrations.get(&at).await.unwrap().unwrap();
    migration.meta.created_at = Timestamp(Timestamp::now().0 - age_ms);
    cell.migrations.update(&migration, &test()).await.unwrap();
    let mut migration = cell.migrations.get(&at).await.unwrap().unwrap();
    migration.status.node = Some(to.clone());
    let no = ConditionStatus::False;
    let said = Condition::new("HostActions", no, "Failed", "no room for its port", 1);
    set_condition(&mut migration.status.conditions, said);
    let who = Writer::agent(&to);
    cell.migrations.update(&migration, &who).await.unwrap();
}

/// A destination that goes on refusing keeps the guest from every other one, and the
/// node from being emptied. After a while the guest is offered elsewhere, and not to the
/// same machine again.
#[tokio::test]
async fn a_move_that_is_refused_is_given_up_and_the_guest_goes_elsewhere() {
    let nodes = [
        a_node("a", true, 65536),
        a_node("large", false, 4 * GUEST_MIB),
        a_node("small", false, 2 * GUEST_MIB),
    ];
    let cell = Cell::new(&nodes).await;
    cell.guests("a", 1).await;
    cell.empty("a").await;
    // Those that are not being deleted, and the others.
    let to = async |is_deleted: bool| -> Vec<String> {
        let moves = cell.migrations().await.into_iter();
        let moves = moves.filter(|m| m.meta.is_deleting() == is_deleted);
        moves.map(|m| m.spec.to_node).collect()
    };
    let gone = async || {
        let moves = cell.migrations().await;
        for m in moves.iter().filter(|m| m.meta.is_deleting()) {
            let (at, revision) = (m.meta.name.to_string(), m.meta.revision);
            cell.migrations
                .delete(&at, revision, &test())
                .await
                .unwrap();
        }
    };
    assert_eq!(to(false).await, ["large"]);

    refuses(&cell, &cell.migrations().await[0], GIVEN_UP_AFTER_MS / 2).await;
    cell.empty("a").await;
    assert_eq!(to(false).await, ["large"], "what it lacks may still come");

    for (refusing, next) in [("large", Some("small")), ("small", None)] {
        refuses(&cell, &cell.migrations().await[0], GIVEN_UP_AFTER_MS).await;
        for _ in 0..2 {
            cell.empty("a").await;
            assert_eq!(to(true).await, [refusing]);
            assert!(to(false).await.is_empty(), "the first one is not over yet");
        }
        gone().await;
        for _ in 0..2 {
            cell.empty("a").await;
            assert_eq!(to(false).await, next.into_iter().collect::<Vec<_>>());
        }
    }
}

/// One that has begun is seen through, and one that somebody else asked for is theirs.
#[tokio::test]
async fn only_a_move_of_its_own_that_has_not_begun_is_given_up() {
    for case in ["it is listening", "it is sent", "another name"] {
        let nodes = [a_node("a", true, 65536), a_node("b", false, 65536)];
        let cell = Cell::new(&nodes).await;
        cell.guests("a", 1).await;
        cell.empty("a").await;
        let mut asked = cell.migrations().await.remove(0);
        let at = asked.meta.name.to_string();
        if case == "another name" {
            let revision = asked.meta.revision;
            cell.migrations
                .delete(&at, revision, &test())
                .await
                .unwrap();
            asked.meta.name = ResourceName::parse("projects/p1/migrations/mine").unwrap();
            cell.migrations.create(&asked, &test()).await.unwrap();
        }
        refuses(&cell, &asked, 2 * GIVEN_UP_AFTER_MS).await;
        if case == "it is listening" {
            let mut asked = cell.migrations().await.remove(0);
            asked.status.receiver_url = Some("tcp:b:4000".into());
            let who = Writer::agent("b");
            cell.migrations.update(&asked, &who).await.unwrap();
        }
        if case == "it is sent" {
            let name = asked.guest();
            let mut guest = cell.instances.get(name).await.unwrap().unwrap();
            guest.status.transfer = Some(GuestTransfer {
                migration: asked.meta.uid.clone(),
                state: TransferState::Sending,
                since: Timestamp::now(),
            });
            let who = Writer::agent("a");
            cell.instances.update(&guest, &who).await.unwrap();
        }
        let before = cell.migrations().await;
        cell.empty("a").await;
        assert_eq!(cell.migrations().await, before, "{case}");
    }
}
