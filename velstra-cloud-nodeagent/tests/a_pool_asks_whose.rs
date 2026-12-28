//! What a pool agent does with a list that is older than the cell.
//!
//! A pool finds its storage by name, and a name can be given again. So before it changes
//! anything it asks for the object itself, by its name, and compares the uid.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use common::*;
use velstra_cloud_model::{
    access::Writer,
    backup::{BackupSpec, BackupStatus, BackupTargetSpec, BackupTargetStatus, TargetKind},
    meta::{ConditionStatus, Timestamp},
    resources::{
        Backup, BackupTarget, Image, POOL_RELEASE_FINALIZER, Pool, PoolSpec, PoolStatus, Snapshot,
        SnapshotSpec, SnapshotStatus, Volume, VolumeSpec, VolumeStatus,
    },
};
use velstra_cloud_nodeagent::{
    FakePool, Listed, PoolAgent, PoolConfig, Storage,
    cell::{PoolReader, StorePool},
    host::{HostError, Result},
    pool::backup_path,
};
use velstra_cloud_store::{Expect, Store, TypedStore, key_for};

const POOL: &str = "nvme";
const VOLUME: &str = "projects/p1/volumes/v1";
const SNAPSHOT: &str = "projects/p1/volumes/v1/snapshots/s1";
const BACKUP: &str = "projects/p1/backups/b1";
const TARGET: &str = "backup-targets/archive";

/// Lists as they were, once something is put here. By name it answers as the cell is.
#[derive(Default)]
struct Earlier {
    volumes: Option<Vec<Volume>>,
    snapshots: Option<Vec<Snapshot>>,
    backups: Option<Vec<Backup>>,
    /// Nor does it answer by name.
    is_silent: bool,
}

struct Reader {
    now: StorePool,
    earlier: Mutex<Earlier>,
}

impl Reader {
    fn answers(&self) -> Result<()> {
        match self.earlier.lock().unwrap().is_silent {
            true => Err(HostError::failed("the cell does not answer")),
            false => Ok(()),
        }
    }
}

fn as_it_was<T>(mut now: Listed<T>, earlier: Option<Vec<T>>) -> Listed<T> {
    if let Some(earlier) = earlier {
        now.items = earlier;
    }
    now
}

#[async_trait::async_trait]
impl PoolReader for Reader {
    async fn wake(&self) -> tokio::sync::mpsc::Receiver<()> {
        self.now.wake().await
    }
    async fn volumes(&self) -> Result<Listed<Volume>> {
        let earlier = self.earlier.lock().unwrap().volumes.clone();
        Ok(as_it_was(self.now.volumes().await?, earlier))
    }
    async fn volume(&self, name: &str) -> Result<Option<Volume>> {
        self.answers()?;
        self.now.volume(name).await
    }
    async fn snapshots(&self) -> Result<Listed<Snapshot>> {
        let earlier = self.earlier.lock().unwrap().snapshots.clone();
        Ok(as_it_was(self.now.snapshots().await?, earlier))
    }
    async fn snapshot(&self, name: &str) -> Result<Option<Snapshot>> {
        self.answers()?;
        self.now.snapshot(name).await
    }
    async fn backups(&self) -> Result<Listed<Backup>> {
        let earlier = self.earlier.lock().unwrap().backups.clone();
        Ok(as_it_was(self.now.backups().await?, earlier))
    }
    async fn backup(&self, name: &str) -> Result<Option<Backup>> {
        self.answers()?;
        self.now.backup(name).await
    }
    async fn backup_targets(&self) -> Result<Listed<BackupTarget>> {
        self.now.backup_targets().await
    }
    async fn images(&self) -> Result<Listed<Image>> {
        self.now.images().await
    }
    async fn pool(&self, id: &str) -> Result<Option<Pool>> {
        self.now.pool(id).await
    }
    fn describe(&self) -> String {
        "lists as they were".into()
    }
}

struct Cell {
    store: Arc<dyn Store>,
    reader: Arc<Reader>,
    fake: FakePool,
    agent: PoolAgent,
    target: tempfile::TempDir,
}

fn held(name: &str) -> velstra_cloud_model::meta::Meta {
    let mut meta = meta(name);
    meta.finalizers = vec![POOL_RELEASE_FINALIZER.to_string()];
    meta
}

fn by_a_controller() -> Writer {
    Writer::controller("test")
}

impl Cell {
    async fn new() -> Self {
        let store = store();
        let reader = Arc::new(Reader {
            now: StorePool::new(store.clone(), CELL),
            earlier: Mutex::default(),
        });
        let fake = FakePool::new(1000);
        let config = PoolConfig::new(POOL, REGION, CELL);
        let storage = Arc::new(fake.clone());
        let agent = PoolAgent::reading(store.clone(), config, storage, reader.clone());
        let cell = Self {
            store,
            reader,
            fake,
            agent,
            target: tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap(),
        };
        cell.register().await;
        cell
    }

    async fn register(&self) {
        let name = meta(&format!("pools/{POOL}"));
        let pool = Pool::new(name, PoolSpec::default(), PoolStatus::default());
        TypedStore::new(self.store.clone(), CELL, "pools")
            .create(&pool, &by_a_controller())
            .await
            .unwrap();
        let spec = BackupTargetSpec {
            kind: TargetKind::Directory,
            path: self.target.path().to_string_lossy().into(),
            accepting: true,
            agent: POOL.into(),
            verify_every_hours: 0,
        };
        let target = BackupTarget::new(meta(TARGET), spec, BackupTargetStatus::default());
        TypedStore::new(self.store.clone(), CELL, "backup-targets")
            .create(&target, &by_a_controller())
            .await
            .unwrap();
    }

    fn volumes(&self) -> TypedStore<VolumeSpec, VolumeStatus> {
        TypedStore::new(self.store.clone(), CELL, "volumes")
    }
    fn snapshots(&self) -> TypedStore<SnapshotSpec, SnapshotStatus> {
        TypedStore::new(self.store.clone(), CELL, "snapshots")
    }
    fn backups(&self) -> TypedStore<BackupSpec, BackupStatus> {
        TypedStore::new(self.store.clone(), CELL, "backups")
    }

    /// A new volume of this name, not seen by the pool yet.
    async fn create_volume(&self, gib: u64) {
        let spec = VolumeSpec {
            size_gib: gib,
            pool: POOL.into(),
            ..Default::default()
        };
        let volume = Volume::new(held(VOLUME), spec, VolumeStatus::default());
        let made = self.volumes().create(&volume, &by_a_controller()).await;
        made.unwrap();
    }

    async fn create_snapshot(&self) {
        let spec = SnapshotSpec {
            pool: POOL.into(),
            schedule_uid: None,
        };
        let snapshot = Snapshot::new(held(SNAPSHOT), spec, SnapshotStatus::default());
        let made = self.snapshots().create(&snapshot, &by_a_controller()).await;
        made.unwrap();
    }

    async fn create_backup(&self) {
        let spec = BackupSpec {
            volume: VOLUME.into(),
            target: TARGET.into(),
            pool: POOL.into(),
            schedule: None,
            schedule_uid: None,
        };
        let backup = Backup::new(held(BACKUP), spec, BackupStatus::default());
        let made = self.backups().create(&backup, &by_a_controller()).await;
        made.unwrap();
    }

    async fn volume(&self) -> Volume {
        self.volumes().get(VOLUME).await.unwrap().unwrap()
    }
    async fn snapshot(&self) -> Snapshot {
        self.snapshots().get(SNAPSHOT).await.unwrap().unwrap()
    }
    async fn backup(&self) -> Backup {
        self.backups().get(BACKUP).await.unwrap().unwrap()
    }

    /// All three without a finalizer, asked for some time ago.
    async fn nothing_is_held(&self, since: Duration) {
        let at = Timestamp(Timestamp::now().0 - since.as_millis() as u64);
        let who = by_a_controller();
        let mut volume = self.volume().await;
        self.is_gone("volumes", VOLUME).await;
        volume.meta.finalizers.clear();
        volume.meta.created_at = at;
        self.volumes().create(&volume, &who).await.unwrap();
        let mut snapshot = self.snapshot().await;
        self.is_gone("snapshots", SNAPSHOT).await;
        snapshot.meta.finalizers.clear();
        snapshot.meta.created_at = at;
        self.snapshots().create(&snapshot, &who).await.unwrap();
        let mut backup = self.backup().await;
        self.is_gone("backups", BACKUP).await;
        backup.meta.finalizers.clear();
        backup.meta.created_at = at;
        self.backups().create(&backup, &who).await.unwrap();
    }

    /// What a controller does with an object that has none.
    async fn is_held(&self) {
        let who = by_a_controller();
        let mut volume = self.volume().await;
        volume.meta.add_finalizer(POOL_RELEASE_FINALIZER);
        self.volumes().update(&volume, &who).await.unwrap();
        let mut snapshot = self.snapshot().await;
        snapshot.meta.add_finalizer(POOL_RELEASE_FINALIZER);
        self.snapshots().update(&snapshot, &who).await.unwrap();
        let mut backup = self.backup().await;
        backup.meta.add_finalizer(POOL_RELEASE_FINALIZER);
        self.backups().update(&backup, &who).await.unwrap();
    }

    /// The reason all three give for not being ready, once each.
    async fn reasons(&self) -> Vec<String> {
        let ready = |conditions: &[velstra_cloud_model::Condition]| {
            let ready = velstra_cloud_model::meta::condition(conditions, "Ready");
            ready.map_or(String::new(), |c| c.reason.clone())
        };
        let mut all = vec![
            ready(&self.volume().await.status.conditions),
            ready(&self.snapshot().await.status.conditions),
            ready(&self.backup().await.status.conditions),
        ];
        all.dedup();
        all
    }

    /// Asked for by somebody. The object stays until the pool has let go of it.
    async fn delete(&self, kind: &str) {
        let (at, who) = (Some(Timestamp::now()), by_a_controller());
        match kind {
            "volumes" => {
                let mut going = self.volume().await;
                going.meta.deleted_at = at;
                self.volumes().update(&going, &who).await.unwrap();
            }
            "snapshots" => {
                let mut going = self.snapshot().await;
                going.meta.deleted_at = at;
                self.snapshots().update(&going, &who).await.unwrap();
            }
            _ => {
                let mut going = self.backup().await;
                going.meta.deleted_at = at;
                self.backups().update(&going, &who).await.unwrap();
            }
        }
    }

    /// What the controller does once the pool has let go.
    async fn is_gone(&self, kind: &str, name: &str) {
        let key = key_for(CELL, kind, name);
        self.store.delete(&key, Expect::Any).await.unwrap();
    }

    fn earlier(&self) -> std::sync::MutexGuard<'_, Earlier> {
        self.reader.earlier.lock().unwrap()
    }

    async fn passes(&self, times: usize) {
        for _ in 0..times {
            self.agent.resync().await;
        }
    }

    /// One pass in which nothing is answered by name, for so many objects.
    async fn gets_no_answer(&self, for_objects: usize) {
        self.earlier().is_silent = true;
        let pass = self.agent.resync().await;
        self.earlier().is_silent = false;
        assert_eq!((pass.actions, pass.failures), (0, for_objects), "{pass:?}");
    }

    fn copy(&self) -> std::path::PathBuf {
        backup_path(&self.target.path().to_string_lossy(), BACKUP).into()
    }
}

/// A volume was deleted and one of the same name made. In the old list the first one is
/// still being deleted.
#[tokio::test]
async fn a_volume_made_anew_is_not_deleted_for_the_one_before_it() {
    let cell = Cell::new().await;
    cell.create_volume(40).await;
    cell.passes(2).await;
    cell.delete("volumes").await;
    let going = cell.volume().await;
    cell.passes(1).await;
    assert!(!cell.fake.has(VOLUME), "it was to be deleted");
    cell.is_gone("volumes", VOLUME).await;
    cell.create_volume(50).await;
    cell.passes(2).await;
    assert_eq!(cell.fake.size_of(VOLUME), Some(50));

    cell.earlier().volumes = Some(vec![going]);
    cell.passes(2).await;
    assert_eq!(cell.fake.size_of(VOLUME), Some(50));
}

/// Nor is it made or grown as the first one was asked for.
#[tokio::test]
async fn a_volume_made_anew_is_not_made_like_the_one_before_it() {
    for (passes_before, size) in [(0, None), (2, Some(50))] {
        let cell = Cell::new().await;
        cell.create_volume(100).await;
        cell.passes(2).await;
        let first = cell.volume().await;
        cell.delete("volumes").await;
        cell.passes(1).await;
        cell.is_gone("volumes", VOLUME).await;
        cell.create_volume(50).await;
        cell.passes(passes_before).await;

        cell.earlier().volumes = Some(vec![first]);
        cell.passes(2).await;
        assert_eq!(cell.fake.size_of(VOLUME), size);
    }
}

/// And one that is gone is not made again.
#[tokio::test]
async fn nothing_is_made_for_an_object_that_is_gone() {
    let cell = Cell::new().await;
    cell.create_volume(40).await;
    cell.create_snapshot().await;
    cell.passes(1).await;
    let (volume, copy) = (cell.volume().await, cell.snapshot().await);
    assert!(!volume.status.provisioned && !copy.status.taken);
    cell.is_gone("snapshots", SNAPSHOT).await;
    cell.earlier().snapshots = Some(vec![copy]);
    cell.passes(2).await;
    assert!(cell.fake.has(VOLUME) && !cell.fake.has_snapshot(SNAPSHOT));

    cell.fake.destroy(VOLUME).await.unwrap();
    cell.is_gone("volumes", VOLUME).await;
    cell.earlier().volumes = Some(vec![volume]);
    cell.passes(2).await;
    assert!(!cell.fake.has(VOLUME));
}

#[tokio::test]
async fn a_snapshot_made_anew_is_not_deleted_for_the_one_before_it() {
    let cell = Cell::new().await;
    cell.create_volume(40).await;
    cell.create_snapshot().await;
    cell.passes(3).await;
    cell.delete("snapshots").await;
    let going = cell.snapshot().await;
    cell.passes(1).await;
    assert!(!cell.fake.has_snapshot(SNAPSHOT), "it was to be deleted");
    cell.is_gone("snapshots", SNAPSHOT).await;
    cell.create_snapshot().await;
    cell.passes(2).await;
    assert!(cell.fake.has_snapshot(SNAPSHOT));

    cell.earlier().snapshots = Some(vec![going]);
    cell.passes(2).await;
    assert!(cell.fake.has_snapshot(SNAPSHOT));
}

#[tokio::test]
async fn a_backup_made_anew_is_not_deleted_for_the_one_before_it() {
    let cell = Cell::new().await;
    cell.create_volume(40).await;
    cell.create_backup().await;
    cell.passes(3).await;
    cell.delete("backups").await;
    let going = cell.backup().await;
    cell.passes(1).await;
    assert!(!cell.copy().exists(), "it was to be deleted");
    cell.is_gone("backups", BACKUP).await;
    cell.create_backup().await;
    cell.passes(2).await;
    assert!(cell.copy().exists());

    cell.earlier().backups = Some(vec![going]);
    cell.passes(2).await;
    assert!(cell.copy().exists());
}

/// A backup is of one moment. In the old list it has not been made yet.
#[tokio::test]
async fn a_finished_backup_is_not_written_again() {
    let cell = Cell::new().await;
    cell.create_volume(40).await;
    cell.passes(2).await;
    cell.create_backup().await;
    cell.passes(1).await;
    let claimed = cell.backup().await;
    cell.passes(1).await;
    let made = cell.backup().await;
    assert!(!claimed.status.taken && made.status.taken && made.status.digest.is_some());
    let bytes = std::fs::read(cell.copy()).unwrap();

    // The volume has something else in it by now.
    cell.fake.grow(VOLUME, 77).await.unwrap();
    cell.earlier().backups = Some(vec![claimed]);
    cell.passes(2).await;
    assert_eq!(std::fs::read(cell.copy()).unwrap(), bytes);
    assert_eq!(cell.backup().await.status, made.status);
}

/// Without an answer everything stays, and is done once there is one.
#[tokio::test]
async fn a_pool_that_gets_no_answer_deletes_nothing_and_asks_again() {
    let cell = Cell::new().await;
    cell.create_volume(40).await;
    cell.create_snapshot().await;
    cell.create_backup().await;
    cell.passes(3).await;
    cell.delete("snapshots").await;
    cell.delete("backups").await;
    cell.gets_no_answer(2).await;
    assert!(cell.fake.has_snapshot(SNAPSHOT) && cell.copy().exists());
    cell.passes(1).await;
    assert!(!cell.fake.has_snapshot(SNAPSHOT) && !cell.copy().exists());

    cell.delete("volumes").await;
    cell.gets_no_answer(1).await;
    assert!(cell.fake.has(VOLUME));
    cell.passes(1).await;
    assert!(!cell.fake.has(VOLUME));
}

/// Once the pool has said that it let go, the name can be given again at any moment. So
/// what is found under it then is not deleted before the pool has said that it holds it.
#[tokio::test]
async fn a_pool_deletes_only_what_holds_its_name() {
    let cell = Cell::new().await;
    cell.create_volume(40).await;
    cell.passes(2).await;
    cell.delete("volumes").await;
    cell.passes(1).await;
    let released = |volume: &Volume| condition(&volume.status.conditions, "Released").status;
    assert_eq!(released(&cell.volume().await), ConditionStatus::True);

    let blank = velstra_cloud_nodeagent::pool::Origin::Blank;
    cell.fake.provision(VOLUME, 40, blank, None).await.unwrap();
    cell.passes(1).await;
    assert!(cell.fake.has(VOLUME));
    assert_eq!(released(&cell.volume().await), ConditionStatus::False);
    cell.passes(1).await;
    assert!(!cell.fake.has(VOLUME));
}

/// An object that goes before it holds its name takes nothing with it. So nothing is made
/// before that, and one that waits for longer than usual says so.
#[tokio::test]
async fn nothing_is_made_before_a_controller_holds_the_name() {
    for (since, says) in [(0, ""), (60, "NotHeldYet")] {
        let cell = Cell::new().await;
        cell.create_volume(40).await;
        cell.create_snapshot().await;
        cell.create_backup().await;
        cell.nothing_is_held(Duration::from_secs(since)).await;
        cell.passes(3).await;
        assert!(!cell.fake.has(VOLUME) && !cell.fake.has_snapshot(SNAPSHOT));
        assert!(!cell.copy().exists());
        assert_eq!(cell.reasons().await, [says]);

        cell.is_held().await;
        cell.passes(2).await;
        assert!(cell.fake.has(VOLUME) && cell.fake.has_snapshot(SNAPSHOT));
        assert!(cell.copy().exists());
        assert!(!cell.reasons().await.contains(&"NotHeldYet".to_string()));
    }
}

/// A copy that waited is made as soon as it is held, and not when it is tried again.
#[tokio::test]
async fn a_backup_that_was_held_late_is_made_at_once() {
    let cell = Cell::new().await;
    cell.create_volume(40).await;
    cell.create_snapshot().await;
    cell.create_backup().await;
    cell.nothing_is_held(Duration::ZERO).await;
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let agent = cell.agent.clone();
    let running = tokio::spawn(async move { agent.run(async { drop(stopped.await) }).await });
    while cell.backup().await.status.agent.is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    cell.is_held().await;
    let is_made = async {
        while !cell.backup().await.status.taken {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    // Tried again is only after `PoolConfig::resync`, 30 seconds.
    let made = tokio::time::timeout(Duration::from_secs(15), is_made).await;
    made.expect("it waits for the next try");
    stop.send(()).unwrap();
    running.await.unwrap();
}
