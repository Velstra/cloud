//! When the record of a move goes, and what it waits for.

use std::sync::Arc;

use velstra_cloud_model::{
    meta::{Condition, ConditionStatus, Meta, Placement, ResourceName},
    migration::MigrationMode,
    migration_record::{COPY_GONE, KEPT_MS, SETTLES_MS},
    resources::Resource,
};
use velstra_cloud_store::MemoryStore;

use super::*;

const MOVE: &str = "projects/p1/migrations/m1";
const GUEST: &str = "projects/p1/instances/i1";
/// When the move was over.
const OVER: u64 = 1_000_000;
const RUN_OUT: Timestamp = Timestamp(OVER + KEPT_MS);

fn meta(name: &str) -> Meta {
    let name = ResourceName::parse(name).unwrap();
    Meta::new(name, Placement::new("eu", "cell-1"))
}

fn test() -> Writer {
    Writer::controller("test")
}

/// A guest, and two machines with disks of their own.
struct Records(MigrationController);

impl Records {
    async fn new() -> Self {
        let raw = Arc::new(MemoryStore::new());
        let this = Self(MigrationController::new(
            TypedStore::new(raw.clone(), "cell-1", "instances"),
            TypedStore::new(raw.clone(), "cell-1", "migrations"),
            TypedStore::new(raw, "cell-1", "nodes"),
            "cell-1",
        ));
        let guest = Instance::new(meta(GUEST), Default::default(), Default::default());
        this.0.instances.create(&guest, &test()).await.unwrap();
        for id in ["nodes/a", "nodes/b"] {
            let node = Resource::new(meta(id), NodeSpec::default(), NodeStatus::default());
            this.0.nodes.create(&node, &test()).await.unwrap();
        }
        this
    }

    async fn moved(&self, mode: MigrationMode, completed: bool) {
        let mut meta = meta(MOVE);
        meta.created_at = Timestamp(OVER);
        let spec = MigrationSpec {
            instance: GUEST.into(),
            from_node: "a".into(),
            to_node: "b".into(),
            mode,
            timeout_s: 0,
            ..Default::default()
        };
        let status = MigrationStatus {
            node: Some("b".into()),
            completed_at: completed.then_some(Timestamp(OVER)),
            ..Default::default()
        };
        let record = Resource::new(meta, spec, status);
        self.0.migrations.create(&record, &test()).await.unwrap();
    }

    async fn node_says(&self, id: &str, at: Timestamp, old_disks: Option<&[&str]>) {
        let mut node = self.0.node(id).await.unwrap().unwrap();
        node.status.last_heartbeat = at;
        node.status.old_disks = old_disks.map(|l| l.iter().map(|g| g.to_string()).collect());
        self.0
            .nodes
            .update(&node, &Writer::agent(id))
            .await
            .unwrap();
    }

    async fn record(&self) -> Option<Migration> {
        self.0.migrations.get(MOVE).await.unwrap()
    }

    /// Whether the record is still there after a few passes at this time.
    async fn is_kept(&self, now: Timestamp) -> bool {
        for _ in 0..3 {
            let Some(record) = self.record().await else {
                return false;
            };
            self.0.reconcile_at(MOVE, Some(&record), now).await.unwrap();
        }
        self.record().await.is_some()
    }
}

fn later(at: Timestamp, by_ms: u64) -> Timestamp {
    Timestamp(at.0 + by_ms)
}

#[tokio::test]
async fn a_finished_move_is_kept_for_a_while_and_then_not() {
    let records = Records::new().await;
    records.moved(MigrationMode::Live, true).await;
    assert!(records.is_kept(Timestamp(RUN_OUT.0 - 1)).await);
    assert!(records.record().await.unwrap().meta.deleted_at.is_none());
    assert!(!records.is_kept(RUN_OUT).await);
}

/// It may still be under way, and it holds a guest and room. A person decides.
#[tokio::test]
async fn an_open_move_is_kept_however_old_it_is() {
    for mode in [MigrationMode::Live, MigrationMode::Reboot] {
        let records = Records::new().await;
        records.moved(mode, false).await;
        assert!(records.is_kept(later(RUN_OUT, 10 * KEPT_MS)).await);
        assert!(records.record().await.unwrap().meta.deleted_at.is_none());
    }
}

#[tokio::test]
async fn an_open_move_of_a_guest_that_is_gone_is_over() {
    let records = Records::new().await;
    records.moved(MigrationMode::Live, false).await;
    let guest = records.0.instances.get(GUEST).await.unwrap().unwrap();
    let revision = guest.meta.revision;
    let instances = &records.0.instances;
    instances.delete(GUEST, revision, &test()).await.unwrap();
    assert!(records.is_kept(Timestamp(RUN_OUT.0 - 1)).await);
    assert!(!records.is_kept(RUN_OUT).await);
}

/// The record is what says whose data that is, also after somebody has deleted it.
#[tokio::test]
async fn a_cold_move_is_kept_until_its_source_says_that_the_old_disk_is_gone() {
    for is_deleted_by_hand in [false, true] {
        let records = Records::new().await;
        records.moved(MigrationMode::Reboot, true).await;
        let now = match is_deleted_by_hand {
            false => later(RUN_OUT, KEPT_MS),
            true => Timestamp(OVER + 1),
        };
        if is_deleted_by_hand {
            let mut record = records.record().await.unwrap();
            record.meta.deleted_at = Some(now);
            let all = &records.0.migrations;
            all.update(&record, &test()).await.unwrap();
        }
        // Silent since the move, an older agent, and one that cannot delete it.
        let looked = later(now, SETTLES_MS);
        for (at, said) in [
            (Timestamp(OVER), Some(&[][..])),
            (looked, None),
            (looked, Some(&[GUEST][..])),
        ] {
            records.node_says("a", at, said).await;
            assert!(records.is_kept(looked).await, "{said:?}");
            assert!(records.is_kept(later(looked, KEPT_MS)).await, "{said:?}");
        }
        records
            .node_says("a", looked, Some(&["projects/p1/instances/other"]))
            .await;
        assert!(!records.is_kept(looked).await);
    }
}

/// So does one that was deleted on the way: a copy may be where the guest did not get to.
#[tokio::test]
async fn a_deleted_cold_move_is_kept_until_its_destination_says_that_no_copy_is_there() {
    let records = Records::new().await;
    records.moved(MigrationMode::Reboot, false).await;
    let deleted = Timestamp(OVER + 1);
    let settled = later(deleted, SETTLES_MS);
    let mut record = records.record().await.unwrap();
    record.meta.deleted_at = Some(deleted);
    let all = &records.0.migrations;
    all.update(&record, &test()).await.unwrap();
    records.node_says("b", settled, Some(&[])).await;
    assert!(records.is_kept(later(settled, KEPT_MS)).await);

    for (status, is_kept) in [
        (ConditionStatus::False, true),
        (ConditionStatus::True, false),
    ] {
        let mut record = records.record().await.unwrap();
        record.status.conditions = vec![Condition::new(COPY_GONE, status, "R", "", 1)];
        all.update(&record, &Writer::agent("b")).await.unwrap();
        assert!(records.is_kept(Timestamp(settled.0 - 1)).await);
        assert_eq!(records.is_kept(settled).await, is_kept);
    }
}

#[tokio::test]
async fn a_record_is_not_kept_for_a_node_that_is_gone() {
    let records = Records::new().await;
    records.moved(MigrationMode::Reboot, true).await;
    let source = records.0.node("a").await.unwrap().unwrap();
    let revision = source.meta.revision;
    let nodes = &records.0.nodes;
    nodes.delete("nodes/a", revision, &test()).await.unwrap();
    assert!(!records.is_kept(RUN_OUT).await);
}

/// Two controllers, of which one does not know yet that it leads no more and that the
/// move was deleted. Its source has the guest again, so it is not given away.
#[tokio::test]
async fn a_guest_the_source_has_taken_back_is_not_assigned_by_a_former_leader() {
    for is_back in [true, false] {
        let cell = Records::new().await;
        cell.moved(MigrationMode::Reboot, false).await;
        let mut guest = cell.0.instances.get(GUEST).await.unwrap().unwrap();
        guest.spec.node = Some("a".into());
        guest.meta.generation += 1;
        cell.0.instances.update(&guest, &test()).await.unwrap();
        let read_before = cell.0.migrations.get(MOVE).await.unwrap().unwrap();
        let mut deleted = read_before.clone();
        deleted.meta.deleted_at = Some(Timestamp(OVER));
        cell.0.migrations.update(&deleted, &test()).await.unwrap();
        if is_back {
            let mut guest = cell.0.instances.get(GUEST).await.unwrap().unwrap();
            guest.status.node = Some("a".into());
            let source = Writer::agent("a");
            cell.0.instances.update(&guest, &source).await.unwrap();
        }
        let now = Timestamp(OVER);
        let _ = cell.0.reconcile_at(MOVE, Some(&read_before), now).await;
        let guest = cell.0.instances.get(GUEST).await.unwrap().unwrap();
        // Before that nobody has it, and whoever writes first decides.
        let to = if is_back { "a" } else { "b" };
        assert_eq!(guest.spec.node.as_deref(), Some(to), "{is_back}");
    }
}
