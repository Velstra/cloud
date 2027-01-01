//! Cold moves whose destination does not answer, or whose disk cannot follow: when they
//! end, and that nobody else gives the guest away meanwhile.

use std::{
    future::Future,
    pin::pin,
    sync::Arc,
    task::{Context, Poll, Waker},
};

use velstra_cloud_model::{
    giving_up::{
        DISK_CANNOT_FOLLOW, GIVEN_UP_LABEL, NOT_SHARING_LABEL, TOLD_FOR_MS, given_up_at, reason,
    },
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
            // So that the disk is there, and the record is kept for no copy of it.
            node.status.shared_state = true;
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

    /// What this node reports of its storage.
    async fn says(&self, node: &str, is_shared: bool, copies_to: &[&str]) {
        let nodes = &self.controller.nodes;
        let read = nodes.get(&format!("nodes/{node}")).await;
        let mut object = read.unwrap().unwrap();
        object.status.shared_state = is_shared;
        object.status.local_migration_targets = copies_to.iter().map(|s| s.to_string()).collect();
        nodes.update(&object, &Writer::agent(node)).await.unwrap();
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

/// A moment at which both ends are heard.
const NOW: Timestamp = Timestamp(HEARD);

/// Nothing but another configuration would let it go on, so it ends at once, and says what
/// to set and on which node.
#[tokio::test]
async fn a_move_ends_if_the_root_disk_cannot_follow() {
    for (a_shares, b_shares, copies_to, not_told) in [
        (false, false, &[][..], "a"),
        (false, true, &["c"][..], "a"),
        (true, false, &[][..], "b"),
        // One that shares copies nothing.
        (true, false, &["b"][..], "b"),
    ] {
        let case = format!("{a_shares} {b_shares} {copies_to:?}");
        let cell = Cell::new(MigrationMode::Reboot).await;
        cell.pass(NOW).await;
        assert!(!cell.is_given_up().await, "{case}: both share so far");
        cell.says("a", a_shares, copies_to).await;
        cell.says("b", b_shares, &[]).await;
        cell.pass(NOW).await;

        let ended = cell.the_move().await;
        assert_eq!(given_up_at(&ended), Some(NOW), "{case}");
        assert_eq!(ended.meta.deleted_at, Some(NOW), "{case}");
        let (word, why) = reason(&ended);
        assert_eq!(word, DISK_CANNOT_FOLLOW, "{case}");
        for part in [
            &format!("{not_told} is not told"),
            "VELSTRA_SHARED_STATE=1",
            "VELSTRA_DISK_TRANSFER_CONFIG",
        ] {
            assert!(why.contains(part), "{case}: {why}");
        }
        // For whoever has to finish it.
        let on_the_guest = cell.guest().await.meta.labels;
        let named = on_the_guest.get(NOT_SHARING_LABEL).map(String::as_str);
        assert_eq!(named, Some(not_told), "{case}");
        // The setting comes back. This move is over all the same.
        cell.says("a", true, &[]).await;
        cell.says("b", true, &[]).await;
        cell.the_source_lets_go().await;
        cell.pass(NOW).await;
        assert_eq!(cell.assigned().await, "a", "{case}");
    }
}

/// Nor does it wait for a yes of the destination, which may never come.
#[tokio::test]
async fn it_ends_before_the_destination_has_answered_as_well() {
    let cell = Cell::new(MigrationMode::Reboot).await;
    let mut asked = cell.the_move().await;
    asked.status = Default::default();
    let migrations = &cell.controller.migrations;
    migrations
        .update(&asked, &Writer::agent("b"))
        .await
        .unwrap();
    cell.says("a", false, &[]).await;
    cell.pass(NOW).await;
    assert!(cell.is_given_up().await);
}

#[tokio::test]
async fn a_move_whose_disk_can_follow_goes_on() {
    // The source copies it, or it is on a volume.
    for is_copied in [true, false] {
        let cell = Cell::new(MigrationMode::Reboot).await;
        cell.says("b", false, &[]).await;
        if is_copied {
            cell.says("a", false, &["b"]).await;
        } else {
            cell.says("a", false, &[]).await;
            let mut guest = cell.guest().await;
            guest.spec.boot_volume = "projects/p1/volumes/root".into();
            guest.meta.generation += 1;
            let instances = &cell.controller.instances;
            instances.update(&guest, &test()).await.unwrap();
        }
        cell.pass(NOW).await;
        assert!(!cell.is_given_up().await, "copied: {is_copied}");
        cell.the_source_lets_go().await;
        cell.pass(NOW).await;
        assert_eq!(cell.assigned().await, "b", "copied: {is_copied}");
    }

    // The source has let go, so the disk was there, or is by now.
    let cell = Cell::new(MigrationMode::Reboot).await;
    cell.the_source_lets_go().await;
    cell.says("a", false, &[]).await;
    cell.pass(NOW).await;
    assert!(!cell.is_given_up().await);
    assert_eq!(cell.assigned().await, "b");

    // A transfer has a limit of its own, and both of its ends bring it to its end.
    let cell = Cell::new(MigrationMode::Live).await;
    cell.says("a", false, &[]).await;
    cell.pass(NOW).await;
    assert!(!cell.is_given_up().await);

    // One that was made anew and has not reported yet says nothing about its storage.
    for new in ["a", "b"] {
        let cell = Cell::new(MigrationMode::Reboot).await;
        cell.says("a", false, &[]).await;
        cell.hears(new, Timestamp(0)).await;
        cell.pass(NOW).await;
        assert!(!cell.is_given_up().await, "{new}");
    }

    // Nor does what cannot be read.
    for unread in ["a", "b"] {
        let cell = Cell::new(MigrationMode::Reboot).await;
        cell.says("a", false, &[]).await;
        let garbled = br#"{ "meta": { "name": "nodes/x" }, "spec": 7 }"#.to_vec();
        let expect = velstra_cloud_store::Expect::Any;
        let key = format!("/cell-1/nodes/nodes/{unread}");
        cell.store.put(&key, garbled, expect).await.unwrap();
        let object = cell.the_move().await;
        let _ = cell.controller.reconcile_at(MOVE, Some(&object), NOW).await;
        assert!(!cell.is_given_up().await, "{unread}");
    }
}

/// Why it was given up is written down with the decision. One that was decided for the disk
/// is not said to have been silent by whoever finishes it, nor is it the other way round.
#[tokio::test]
async fn the_reason_is_the_one_it_was_decided_for() {
    for for_the_disk in [true, false] {
        let cell = Cell::new(MigrationMode::Reboot).await;
        let mut guest = cell.guest().await;
        let uid = cell.the_move().await.meta.uid;
        guest.meta.labels.insert(GIVEN_UP_LABEL.into(), uid);
        if for_the_disk {
            guest
                .meta
                .labels
                .insert(NOT_SHARING_LABEL.into(), "a".into());
        } else {
            cell.says("a", false, &[]).await;
        }
        let instances = &cell.controller.instances;
        instances.update(&guest, &test()).await.unwrap();
        cell.pass(NOW).await;
        let (word, _) = reason(&cell.the_move().await);
        assert_eq!(word == DISK_CANNOT_FOLLOW, for_the_disk, "{word}");
    }

    // What is left on the guest of an earlier move is not said of the next one.
    let cell = Cell::new(MigrationMode::Reboot).await;
    let mut guest = cell.guest().await;
    guest
        .meta
        .labels
        .insert(NOT_SHARING_LABEL.into(), "a".into());
    let instances = &cell.controller.instances;
    instances.update(&guest, &test()).await.unwrap();
    cell.pass(SILENT).await;
    cell.pass(OVER).await;
    assert_eq!(reason(&cell.the_move().await).0, "GivenUp");
    let labels = cell.guest().await.meta.labels;
    assert!(!labels.contains_key(NOT_SHARING_LABEL), "{labels:?}");
}

/// The source had its setting for as long as it took to let the guest go, and it lets go
/// at any moment of the pass that ends the move.
#[tokio::test]
async fn a_guest_that_is_let_go_meanwhile_is_not_kept_and_given_away() {
    let (mut given, mut kept) = (0, 0);
    for after in 0..12 {
        let cell = Cell::new(MigrationMode::Reboot).await;
        cell.says("a", false, &[]).await;
        let stepwise: Arc<dyn Store> = Arc::new(Stepwise(cell.store.clone()));
        let ends = controller_on(stepwise);
        let object = cell.the_move().await;
        let mut pass = pin!(ends.reconcile_at(MOVE, Some(&object), NOW));
        let mut is_done = false;
        for step in 0..24 {
            if step == after {
                cell.the_source_lets_go().await;
            }
            is_done = is_done || goes_on(pass.as_mut());
        }
        cell.pass(NOW).await;
        cell.pass(NOW).await;
        match (cell.assigned().await.as_str(), cell.is_given_up().await) {
            ("b", false) => given += 1,
            ("a", true) => kept += 1,
            both => panic!("{after}: {both:?}"),
        }
    }
    assert!(given > 0 && kept > 0, "{given} given away, {kept} kept");
}
