//! Cold moves whose destination does not answer: when they end, and that nobody else
//! gives the guest away meanwhile.

use std::{
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use velstra_cloud_model::{
    giving_up::{GIVEN_UP_LABEL, TOLD_FOR_MS, given_up_at},
    handover::TAKES_THE_GUEST,
    meta::{Condition, ConditionStatus, Meta, Placement, ResourceName},
    migration::MigrationMode,
    reconcile::NODE_SILENT_AFTER_MS,
    resources::{Instance, Resource},
};
use velstra_cloud_store::{MemoryStore, Store};

use super::*;
use crate::testing::Stepwise;

const MOVE: &str = "projects/p1/migrations/m1";
const GUEST: &str = "projects/p1/instances/i1";
/// When both ends were heard the last time, and the source at every time after it that a
/// test looks at.
const HEARD: u64 = 1_000_000;
/// The first moment at which the destination counts as silent.
const SILENT: Timestamp = Timestamp(HEARD + NODE_SILENT_AFTER_MS + 1);
/// When that has been seen for long enough.
const OVER: Timestamp = Timestamp(SILENT.0 + 60 * 1000);

fn meta(name: &str) -> Meta {
    let name = ResourceName::parse(name).unwrap();
    Meta::new(name, Placement::new("eu", "cell-1"))
}

fn test() -> Writer {
    Writer::controller("test")
}

/// A guest on `a` that is on its way to `b`.
struct Cell {
    store: Arc<dyn Store>,
    controller: MigrationController,
}

impl Cell {
    async fn new(mode: MigrationMode) -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let cell = Self {
            controller: controller_on(store.clone()),
            store,
        };
        let mut guest = Instance::new(meta(GUEST), Default::default(), Default::default());
        guest.spec.node = Some("a".into());
        guest.status.node = Some("a".into());
        let instances = &cell.controller.instances;
        instances.create(&guest, &test()).await.unwrap();
        for (node, heard) in [("a", OVER.0), ("b", HEARD)] {
            let mut node = Node::new(
                meta(&format!("nodes/{node}")),
                Default::default(),
                Default::default(),
            );
            node.status.last_heartbeat = Timestamp(heard);
            cell.controller.nodes.create(&node, &test()).await.unwrap();
        }
        let spec = MigrationSpec {
            instance: GUEST.into(),
            from_node: "a".into(),
            to_node: "b".into(),
            mode,
            ..Default::default()
        };
        let mut meta = meta(MOVE);
        meta.uid = "the-move".into();
        let yes = Condition::new(TAKES_THE_GUEST, ConditionStatus::True, "Ready", "", 1);
        let status = MigrationStatus {
            node: Some("b".into()),
            conditions: vec![yes],
            ..Default::default()
        };
        let asked = Resource::new(meta, spec, status);
        let migrations = &cell.controller.migrations;
        migrations.create(&asked, &test()).await.unwrap();
        cell
    }

    async fn guest(&self) -> Instance {
        let read = self.controller.instances.get(GUEST).await;
        read.unwrap().unwrap()
    }

    async fn the_move(&self) -> Migration {
        let read = self.controller.migrations.get(MOVE).await;
        read.unwrap().unwrap()
    }

    async fn the_source_lets_go(&self) {
        let mut guest = self.guest().await;
        guest.status.node = None;
        let instances = &self.controller.instances;
        let who = Writer::agent("a");
        instances.update(&guest, &who).await.unwrap();
    }

    async fn hears(&self, node: &str, at: Timestamp) {
        let nodes = &self.controller.nodes;
        let read = nodes.get(&format!("nodes/{node}")).await;
        let mut object = read.unwrap().unwrap();
        object.status.last_heartbeat = at;
        nodes.update(&object, &Writer::agent(node)).await.unwrap();
    }

    /// So that the record is kept for no disk.
    async fn the_nodes_share_their_storage(&self) {
        let nodes = &self.controller.nodes;
        for id in ["a", "b"] {
            let mut node = nodes.get(&format!("nodes/{id}")).await.unwrap().unwrap();
            node.status.shared_state = true;
            nodes.update(&node, &Writer::agent(id)).await.unwrap();
        }
    }

    async fn pass(&self, now: Timestamp) {
        let object = self.the_move().await;
        let pass = self.controller.reconcile_at(MOVE, Some(&object), now);
        pass.await.unwrap();
    }

    async fn is_given_up(&self) -> bool {
        given_up_at(&self.the_move().await).is_some()
    }

    async fn assigned(&self) -> String {
        self.guest().await.spec.node.unwrap()
    }
}

fn controller_on(store: Arc<dyn Store>) -> MigrationController {
    MigrationController::new(
        TypedStore::new(store.clone(), "cell-1", "instances"),
        TypedStore::new(store.clone(), "cell-1", "migrations"),
        TypedStore::new(store, "cell-1", "nodes"),
        "cell-1",
    )
}

/// Whether the source still has the guest or has let go of it, it goes back there, and
/// everybody who asks is told why.
#[tokio::test]
async fn a_guest_does_not_wait_for_a_machine_that_is_silent() {
    for has_let_go in [false, true] {
        let cell = Cell::new(MigrationMode::Reboot).await;
        if has_let_go {
            cell.the_source_lets_go().await;
        }
        cell.pass(SILENT).await;
        assert!(!cell.is_given_up().await, "it has only just been seen");
        assert_eq!(cell.assigned().await, "a");
        cell.pass(Timestamp(OVER.0 - 1)).await;
        assert!(!cell.is_given_up().await);

        cell.pass(OVER).await;
        let ended = cell.the_move().await;
        assert_eq!(given_up_at(&ended), Some(OVER));
        assert_eq!(ended.meta.deleted_at, Some(OVER));
        assert_eq!(cell.assigned().await, "a");

        // That stays so, also once the destination answers again.
        cell.hears("b", OVER).await;
        cell.pass(OVER).await;
        assert_eq!(cell.assigned().await, "a");
        assert_eq!(cell.the_move().await, ended);
    }
}

/// Its record stays a day to say what became of it, and then goes like any other.
#[tokio::test]
async fn it_is_told_for_a_day_what_became_of_it() {
    let cell = Cell::new(MigrationMode::Reboot).await;
    cell.pass(SILENT).await;
    cell.pass(OVER).await;
    cell.the_nodes_share_their_storage().await;
    cell.pass(Timestamp(OVER.0 + TOLD_FOR_MS - 1)).await;
    cell.the_move().await;
    cell.pass(Timestamp(OVER.0 + TOLD_FOR_MS)).await;
    let gone = cell.controller.migrations.get(MOVE).await.unwrap();
    assert!(gone.is_none());
}

/// Nobody asks about a guest that is gone, and its project is not kept by the record.
#[tokio::test]
async fn it_is_not_told_of_a_guest_that_is_gone() {
    let cell = Cell::new(MigrationMode::Reboot).await;
    cell.pass(SILENT).await;
    cell.pass(OVER).await;
    cell.the_nodes_share_their_storage().await;
    let guest = cell.guest().await;
    let instances = &cell.controller.instances;
    let revision = guest.meta.revision;
    instances.delete(GUEST, revision, &test()).await.unwrap();
    cell.pass(OVER).await;
    let record = cell.controller.migrations.get(MOVE).await.unwrap();
    assert!(record.is_none());
}

#[tokio::test]
async fn a_move_is_not_given_up_for_less() {
    // One that answers again in between is asked from the beginning.
    let cell = Cell::new(MigrationMode::Reboot).await;
    cell.pass(SILENT).await;
    cell.hears("b", SILENT).await;
    cell.pass(Timestamp(SILENT.0 + 1)).await;
    cell.hears("b", Timestamp(HEARD)).await;
    cell.pass(OVER).await;
    assert!(!cell.is_given_up().await);

    // Where nobody is heard, it is not that one machine.
    let cell = Cell::new(MigrationMode::Reboot).await;
    cell.hears("a", Timestamp(HEARD)).await;
    cell.the_source_lets_go().await;
    for now in [SILENT, OVER] {
        cell.pass(now).await;
        assert!(!cell.is_given_up().await);
        assert_eq!(cell.assigned().await, "a");
    }

    // The guest of a transfer may run at the other end.
    let cell = Cell::new(MigrationMode::Live).await;
    cell.the_source_lets_go().await;
    for now in [SILENT, OVER] {
        cell.pass(now).await;
        assert!(!cell.is_given_up().await);
    }
    assert_eq!(cell.assigned().await, "b");

    // Nor is there anything to go back to once the destination has the guest.
    let cell = Cell::new(MigrationMode::Reboot).await;
    cell.the_source_lets_go().await;
    cell.pass(Timestamp(HEARD)).await;
    assert_eq!(cell.assigned().await, "b");
    for now in [SILENT, OVER] {
        cell.pass(now).await;
        assert!(!cell.is_given_up().await);
        assert_eq!(cell.assigned().await, "b");
    }
}

/// What cannot be read says nothing about the machine, whichever of the two it is.
#[tokio::test]
async fn a_node_that_cannot_be_read_is_not_silent() {
    for unread in ["a", "b"] {
        let cell = Cell::new(MigrationMode::Reboot).await;
        let garbled = br#"{ "meta": { "name": "nodes/x" }, "spec": 7 }"#.to_vec();
        let expect = velstra_cloud_store::Expect::Any;
        let key = format!("/cell-1/nodes/nodes/{unread}");
        cell.store.put(&key, garbled, expect).await.unwrap();
        for now in [SILENT, OVER] {
            let object = cell.the_move().await;
            // The pass may fail over it. It gives nothing up.
            let _ = cell.controller.reconcile_at(MOVE, Some(&object), now).await;
            assert!(!cell.is_given_up().await, "{unread}");
            assert_eq!(cell.assigned().await, "a", "{unread}");
        }
    }
}

/// One that decided and was then ended has not written down what became of the move.
#[tokio::test]
async fn what_was_decided_is_written_down_by_whoever_comes_next() {
    let cell = Cell::new(MigrationMode::Reboot).await;
    cell.the_source_lets_go().await;
    let mut guest = cell.guest().await;
    let uid = cell.the_move().await.meta.uid;
    guest.meta.labels.insert(GIVEN_UP_LABEL.into(), uid);
    let instances = &cell.controller.instances;
    instances.update(&guest, &test()).await.unwrap();

    // The destination is back by now. It is decided all the same.
    cell.hears("b", OVER).await;
    cell.pass(OVER).await;
    assert!(cell.is_given_up().await);
    assert_eq!(cell.assigned().await, "a");
}

/// Two controllers of which one does not know yet that it leads no more. That one has
/// seen the destination answer and gives it the guest; the other one ends the move. Every
/// order of what they read and write is gone through.
#[tokio::test]
async fn a_guest_is_given_away_or_kept_and_never_both() {
    let (mut given, mut kept, mut order) = (0, 0, 0_u32);
    const STEPS: u32 = 12;
    while order < 1 << STEPS {
        let cell = Cell::new(MigrationMode::Reboot).await;
        cell.the_source_lets_go().await;
        let stepwise: Arc<dyn Store> = Arc::new(Stepwise(cell.store.clone()));
        let (gives, keeps) = (
            controller_on(stepwise.clone()),
            controller_on(stepwise.clone()),
        );
        let object = cell.the_move().await;
        // It has seen the silence already.
        let seen = MOVE.to_string();
        keeps.silent.lock().unwrap().insert(seen, SILENT);
        let mut first = pin!(gives.reconcile_at(MOVE, Some(&object), Timestamp(HEARD)));
        let mut second = pin!(keeps.reconcile_at(MOVE, Some(&object), OVER));

        let (mut is_first_done, mut is_second_done) = (false, false);
        for step in 0..STEPS {
            match order >> step & 1 {
                0 if !is_first_done => is_first_done = goes_on(first.as_mut()),
                1 if !is_second_done => is_second_done = goes_on(second.as_mut()),
                _ => {}
            }
            let is_assigned = cell.assigned().await == "b";
            assert!(!(is_assigned && cell.is_given_up().await), "{order:b}");
        }
        // Whoever was in the middle of it ends there. The next pass finds the rest.
        for _ in 0..2 {
            cell.controller.silent.lock().unwrap().clear();
            cell.pass(SILENT).await;
            cell.pass(OVER).await;
        }
        match (cell.assigned().await.as_str(), cell.is_given_up().await) {
            ("b", false) => given += 1,
            ("a", true) => kept += 1,
            both => panic!("{order:b}: {both:?}"),
        }
        order += 1;
    }
    assert!(given > 0 && kept > 0, "{given} given away, {kept} kept");
}

/// Let it do one more thing. Whether it was the last one.
fn goes_on(pass: std::pin::Pin<&mut impl Future<Output = Result<()>>>) -> bool {
    let mut context = Context::from_waker(Waker::noop());
    matches!(pass.poll(&mut context), Poll::Ready(_))
}
