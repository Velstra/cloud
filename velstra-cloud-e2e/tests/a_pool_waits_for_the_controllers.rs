//! A pool makes nothing before a controller has put its finalizer on. So a controller has
//! to put it on everything a pool makes, also on what was there before it was started: one
//! kind forgotten would be one that is never made.
//!
//! Every controller of the cell and a pool agent run here, as they do in a cell.

use std::{sync::Arc, time::Duration};

use velstra_cloud_controller::{LoopConfig, Metrics, wiring};
use velstra_cloud_model::{
    access::Writer,
    backup::{
        BackupScheduleSpec, BackupScheduleStatus, BackupSpec, BackupStatus, BackupTargetSpec,
        BackupTargetStatus, TargetKind,
    },
    meta::{Meta, Placement, ResourceName},
    resources::{
        Observed, POOL_RELEASE_FINALIZER, PoolSpec, PoolStatus, Resource, SnapshotSpec,
        SnapshotStatus, VolumeSpec, VolumeStatus,
    },
    storage::{SnapshotScheduleSpec, SnapshotScheduleStatus},
};
use velstra_cloud_nodeagent::{FakePool, PoolAgent, PoolConfig, Storage, pool::Origin};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

const REGION: &str = "eu-central";
const CELL: &str = "cell-1";
const POOL: &str = "nvme";
const VOLUME: &str = "projects/p1/volumes/v1";
const SNAPSHOT: &str = "projects/p1/volumes/v1/snapshots/s1";
const BACKUP: &str = "projects/p1/backups/b1";
const TARGET: &str = "backup-targets/archive";
/// Made by an earlier version, and to be grown.
const OLDER: &str = "projects/p1/volumes/older";
const CLONE: &str = "projects/p1/volumes/clone";
const RESTORED: &str = "projects/p1/volumes/restored";

const PATIENCE: Duration = Duration::from_secs(60);

type Volumes = TypedStore<VolumeSpec, VolumeStatus>;
type Snapshots = TypedStore<SnapshotSpec, SnapshotStatus>;
type Backups = TypedStore<BackupSpec, BackupStatus>;

struct Cell(Arc<dyn Store>);

impl Cell {
    fn of<S, T>(&self, kind: &'static str) -> TypedStore<S, T>
    where
        S: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Send + Sync,
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Observed + Send + Sync,
    {
        TypedStore::new(self.0.clone(), CELL, kind)
    }

    /// As it is right after it was asked for: without any finalizer.
    async fn put<S, T>(&self, kind: &'static str, name: &str, spec: S, status: T)
    where
        S: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Send + Sync,
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Observed + Send + Sync,
    {
        let name = ResourceName::parse(name).unwrap();
        let meta = Meta::new(name, Placement::new(REGION, CELL));
        assert!(meta.finalizers.is_empty());
        let object = Resource::new(meta, spec, status);
        let who = Writer::controller("test");
        self.of(kind).create(&object, &who).await.unwrap();
    }

    async fn volume(&self, name: &str, gib: u64, snapshot: Option<&str>, backup: Option<&str>) {
        let spec = VolumeSpec {
            size_gib: gib,
            pool: POOL.into(),
            source_snapshot: snapshot.map(str::to_string),
            source_backup: backup.map(str::to_string),
            ..Default::default()
        };
        self.put("volumes", name, spec, VolumeStatus::default())
            .await;
    }

    async fn is_filled(&self, archive: &std::path::Path) {
        let pool = format!("pools/{POOL}");
        self.put("pools", &pool, PoolSpec::default(), PoolStatus::default())
            .await;
        let target = BackupTargetSpec {
            kind: TargetKind::Directory,
            path: archive.to_string_lossy().into(),
            accepting: true,
            agent: POOL.into(),
            verify_every_hours: 0,
        };
        let status = BackupTargetStatus::default();
        self.put("backup-targets", TARGET, target, status).await;

        self.volume(VOLUME, 10, None, None).await;
        self.volume(CLONE, 10, Some(SNAPSHOT), None).await;
        self.volume(RESTORED, 10, None, Some(BACKUP)).await;
        let spec = SnapshotSpec {
            pool: POOL.into(),
            ..Default::default()
        };
        self.put("snapshots", SNAPSHOT, spec, SnapshotStatus::default())
            .await;
        let spec = BackupSpec {
            volume: VOLUME.into(),
            target: TARGET.into(),
            pool: POOL.into(),
            ..Default::default()
        };
        self.put("backups", BACKUP, spec, BackupStatus::default())
            .await;
        self.has_schedules().await;
    }

    async fn has_schedules(&self) {
        let spec = BackupScheduleSpec {
            volume: VOLUME.into(),
            target: TARGET.into(),
            ..Default::default()
        };
        let (name, status) = (
            "projects/p1/backup-schedules/daily",
            BackupScheduleStatus::default(),
        );
        self.put("backup-schedules", name, spec, status).await;
        let spec = SnapshotScheduleSpec {
            volume: VOLUME.into(),
            ..Default::default()
        };
        let (name, status) = (
            "projects/p1/snapshot-schedules/hourly",
            SnapshotScheduleStatus::default(),
        );
        self.put("snapshot-schedules", name, spec, status).await;
    }

    /// What is not made yet, or does not hold its name.
    async fn is_missing(&self) -> Vec<String> {
        let mut missing = Vec::new();
        let mut look = |meta: &Meta, is_made: bool| {
            let is_held = meta.has_finalizer(POOL_RELEASE_FINALIZER);
            if !is_made || !is_held {
                missing.push(format!("{} (made {is_made}, held {is_held})", meta.name));
            }
        };
        let volumes: Volumes = self.of("volumes");
        for v in volumes.list().await.unwrap() {
            let is_made = v.status.provisioned && v.status.actual_size_gib == v.spec.size_gib;
            look(&v.meta, is_made);
        }
        let snapshots: Snapshots = self.of("snapshots");
        let snapshots = snapshots.list().await.unwrap();
        snapshots.iter().for_each(|s| look(&s.meta, s.status.taken));
        let backups: Backups = self.of("backups");
        let backups = backups.list().await.unwrap();
        backups.iter().for_each(|b| look(&b.meta, b.status.taken));
        // One by hand and one of the schedule.
        if snapshots.len() < 2 || backups.len() < 2 {
            missing.push("a copy of a schedule".into());
        }
        missing
    }
}

fn controllers(store: &Arc<dyn Store>, shutdown: tokio::sync::watch::Receiver<bool>) {
    let cell = wiring::Cell {
        store: store.clone(),
        region: REGION.into(),
        cell: CELL.into(),
        fabric: None,
        releases_dir: std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("releases"),
        node: None,
        images: velstra_cloud_controller::image::HttpVerifier::new(
            velstra_cloud_fetch::Fetcher::new(Vec::new()),
            1 << 30,
        ),
    };
    let config = LoopConfig {
        resync: Duration::from_secs(1),
        ..LoopConfig::default()
    };
    let loops = wiring::Loops::unelected(config, Metrics::default(), shutdown);
    for (_, task) in wiring::every_controller(&cell, &loops) {
        tokio::spawn(task);
    }
}

#[tokio::test]
async fn whatever_a_pool_makes_is_held_and_made() {
    let archive = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cell = Cell(Arc::new(MemoryStore::new()));
    cell.is_filled(archive.path()).await;
    let fake = FakePool::new(1000);
    fake.provision(OLDER, 5, Origin::Blank, None).await.unwrap();
    let spec = VolumeSpec {
        size_gib: 7,
        pool: POOL.into(),
        ..Default::default()
    };
    let status = VolumeStatus {
        pool: Some(POOL.into()),
        provisioned: true,
        actual_size_gib: 5,
        ..Default::default()
    };
    cell.put("volumes", OLDER, spec, status).await;

    let (stop, stopped) = tokio::sync::watch::channel(false);
    let mut config = PoolConfig::new(POOL, REGION, CELL);
    config.resync = Duration::from_secs(1);
    let agent = PoolAgent::new(cell.0.clone(), config, Arc::new(fake.clone()));
    let mut until = stopped.clone();
    let running = tokio::spawn(async move {
        let until = async move { drop(until.changed().await) };
        agent.run(until).await
    });

    // Nothing without a controller, however often the pool looks.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let seen = fake.observe().await.unwrap();
    assert_eq!(
        seen.volumes.into_iter().collect::<Vec<_>>(),
        [(OLDER.into(), 5)]
    );
    assert!(seen.snapshots.is_empty());

    controllers(&cell.0, stopped);
    let since = std::time::Instant::now();
    loop {
        let missing = cell.is_missing().await;
        if missing.is_empty() {
            break;
        }
        assert!(since.elapsed() < PATIENCE, "still waiting: {missing:#?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.send(true).unwrap();
    running.await.unwrap();
}
