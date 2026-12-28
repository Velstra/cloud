//! The agent that owns a storage pool.
//!
//! Same loop as the node agent, and deliberately so:
//!
//! ```text
//! observe this pool → ask the pure function what to do → do it → report status
//! ```
//!
//! It is a separate agent rather than a job inside the node agent because a pool
//! is not a machine. Several nodes reach one Ceph pool; one node may export
//! three LVM groups. Tying storage to whichever hypervisor happened to be asked
//! is how a volume ends up unreachable when that node is drained.
//!
//! `observe()` re-reads the backend on every pass. In-flight reservations keep
//! concurrent work from changing the same source; they are not persisted truth.
//! An agent that restarts discovers the disks again and reconciles persisted
//! resource status before reporting an operation complete.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use velstra_cloud_model::{
    access::Writer,
    meta::{Condition, ConditionStatus, Placement, Timestamp, set_condition},
    references::{NOT_OF_THIS_PROJECT, stranger_in},
    resources::{
        ImageFormat, POOL_RELEASE_FINALIZER, Pool, PoolBackend, PoolSpec, PoolStatus, Snapshot,
        SnapshotSpec, SnapshotStatus, Volume, VolumeSpec, VolumeStatus,
    },
    storage::{
        SeenInPool, SeenSnapshot, SnapshotAction, VolumeAction, VolumeSource, reconcile_snapshot,
        reconcile_volume, snapshot_condition, volume_condition,
    },
};
use velstra_cloud_store::{Store, TypedStore};

use crate::{
    agent::Pass,
    cell::PoolReader,
    disk_image::Disk,
    host::{HostError, Result},
    image_fetch::{Fetching, ImageSource, not_verified},
    reporting,
};

mod whose;

use whose::{holds_its_name, is_not_held_yet};

/// What a pool looks like from outside, right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolState {
    /// Volume resource name to its size in GiB, for the volumes this pool
    /// actually has. Absent means absent — not "not yet reported".
    pub volumes: BTreeMap<String, u64>,
    pub capacity_gib: u64,
    /// `lvm`, `zfs`, `ceph`, `directory`. Read from the backend rather than
    /// configured, because an operator's guess about what a machine is running
    /// is not a fact about it.
    pub backend: String,
    /// Every copy this pool holds, by snapshot resource name.
    ///
    /// Observed, like everything else here, and counted rather than trusted:
    /// this is what makes destroying a volume safe or unsafe, and the backend is
    /// the only place that knows about a copy somebody took with a shell.
    pub snapshots: BTreeMap<String, SnapshotInPool>,
    /// The volumes whose space is being cleared before it is used, and how far
    /// that is in percent. A new one is not in `volumes` yet; one that grows is,
    /// with the size it has.
    pub preparing: BTreeMap<String, u8>,
}

/// One copy, as the pool holds it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SnapshotInPool {
    /// The volume it was taken from. What makes destroying that volume unsafe.
    pub volume: String,
    /// How large the volume was at the moment the copy was made, which is the
    /// smallest volume that can be made from it.
    pub gib: u64,
}

impl PoolState {
    /// What this pool sees of one volume.
    ///
    /// In one place because the two call sites — before acting and after — must
    /// answer the same question, and a second copy of this arithmetic is how
    /// they would come to differ.
    pub fn of(&self, volume: &str) -> SeenInPool {
        SeenInPool {
            exists: self.volumes.contains_key(volume),
            gib: self.volumes.get(volume).copied().unwrap_or(0),
            snapshots: self
                .snapshots
                .values()
                .filter(|copy| copy.volume == volume)
                .count() as u32,
            preparing: self.preparing.get(volume).copied(),
        }
    }

    /// What this pool sees of one snapshot. Same reason as `of`: the pass asks
    /// before acting and again after, and two copies of this would drift.
    pub fn snapshot_of(&self, snapshot: &str) -> SeenSnapshot {
        match self.snapshots.get(snapshot) {
            Some(copy) => SeenSnapshot {
                exists: true,
                gib: copy.gib,
            },
            None => SeenSnapshot::default(),
        }
    }
}

/// Is this path there, can this process write to it, and how much room is left.
///
/// Answered by *trying*, not by reading permissions: a directory can be
/// writable by its mode and read-only because the filesystem under it is, or
/// because the mount is gone and what is left is the empty mountpoint on the
/// root disk — which is the failure this exists to catch, and the one a stat
/// cannot see.
fn look_at_target(path: &str, free_space: FreeSpace) -> (bool, u64, Option<String>) {
    let dir = std::path::Path::new(path);
    if !dir.is_dir() {
        return (
            false,
            0,
            Some(format!(
                "{path} is not a directory on this machine. Is the target mounted here?"
            )),
        );
    }
    // Written and removed. The alternative is trusting the mode bits, which say
    // nothing about a read-only filesystem underneath them.
    let probe = dir.join(".velstra-writable");
    if let Err(e) = std::fs::write(&probe, b"") {
        return (false, 0, Some(format!("{path} cannot be written: {e}")));
    }
    let _ = std::fs::remove_file(&probe);
    (true, free_space(dir), None)
}

/// How a pool agent measures the room left on a backup target, in GiB.
///
/// A plain function rather than a call to `df` hard-wired into
/// [`look_at_target`], so the agent's own tests can say how full a target is.
/// They used to measure whatever filesystem `$TMPDIR` happened to be on, and
/// every backup test failed with `NoRoom` on a machine with less than
/// [`velstra_cloud_model::backup::TARGET_HEADROOM_GIB`] free there — the
/// production guard firing on a test fixture. Production always uses
/// [`free_gib`].
type FreeSpace = fn(&std::path::Path) -> u64;

/// How much room is left where this path is. Zero when it cannot be asked,
/// which reads as "unknown" everywhere it is shown rather than as "full".
fn free_gib(dir: &std::path::Path) -> u64 {
    let Ok(text) = std::process::Command::new("df")
        .arg("-BG")
        .arg("--output=avail")
        .arg(dir)
        .output()
    else {
        return 0;
    };
    String::from_utf8_lossy(&text.stdout)
        .lines()
        .nth(1)
        .and_then(|line| line.trim().trim_end_matches('G').parse().ok())
        .unwrap_or(0)
}

/// The cell's backups and targets, as one pass has them.
#[derive(Default)]
struct Copies {
    backups: Vec<velstra_cloud_model::resources::Backup>,
    targets: Vec<velstra_cloud_model::resources::BackupTarget>,
    /// The cell's images, for the one thing a backend cannot work out: what an
    /// image is called on disk. A node files one under its digest, and the
    /// digest lives on the object rather than in the name.
    images: Vec<velstra_cloud_model::resources::Image>,
    /// Why this is not all there is, when it is not. "There is no such image"
    /// and "there is no such copy" are then not for this pass to say.
    unread: Option<String>,
}

impl Copies {
    /// `found`, or the reason nobody can say that it does not exist.
    fn known<T>(&self, what: &str, found: Option<T>) -> Result<Option<T>> {
        match (&found, &self.unread) {
            (None, Some(why)) => Err(HostError::failed(format!(
                "{what} could not be looked up: {why}"
            ))),
            _ => Ok(found),
        }
    }

    /// Where this backup's bytes are, if there are any.
    ///
    /// `None` when the backup is unknown, when its copy was never made, or when
    /// its target is not one this machine knows about — three different reasons
    /// and one answer, because the caller's next move is the same for all
    /// three: refuse, and say so on the volume.
    /// What an image is called on this machine's disk: `sha256-<hex>`, from
    /// the digest on the object.
    ///
    /// `None` when the image is not one this pool was told about, or carries
    /// no readable digest. The backends then say which image and where they
    /// looked, rather than opening a path they invented — which is what all
    /// three used to do, each in a different spelling.
    fn stored_name_of(&self, image: &str) -> Option<String> {
        let object = self
            .images
            .iter()
            .find(|i| i.meta.name.to_string() == image)?;
        velstra_cloud_model::images::stored_name(&object.spec.digest)
    }

    fn unread(why: &HostError) -> Self {
        Self {
            unread: Some(why.to_string()),
            ..Self::default()
        }
    }

    fn image(&self, name: &str) -> Option<&velstra_cloud_model::resources::Image> {
        self.images
            .iter()
            .find(|image| image.meta.name.to_string() == name)
    }

    fn backup(&self, name: &str) -> Option<&velstra_cloud_model::resources::Backup> {
        self.backups
            .iter()
            .find(|backup| backup.meta.name.to_string() == name)
    }

    /// The directories a `file://` image may come from: where captures go.
    fn target_paths(&self) -> Vec<std::path::PathBuf> {
        self.targets
            .iter()
            .map(|target| target.spec.path.clone().into())
            .collect()
    }

    fn path_of(&self, backup: &str) -> Option<String> {
        let backup = self.backup(backup)?;
        if !backup.status.taken {
            return None;
        }
        let target = self
            .targets
            .iter()
            .find(|t| t.meta.name.to_string() == backup.spec.target)?;
        Some(backup_path(
            &target.spec.path,
            &backup.meta.name.to_string(),
        ))
    }
}

/// Where a pool reads the bytes a new volume starts as.
///
/// The *agent's* view of [`VolumeSource`], and the difference is the last
/// variant: a backup has already been resolved to a path by the time a backend
/// sees it. A path is a fact about one machine's filesystem, so the model must
/// not carry one — and a backend cannot resolve a backup's name, because that
/// needs the backup, the target it names, and the target's path. Whoever has
/// all three does the resolving, once, here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin<'a> {
    Blank,
    /// An image, by name **and** by what it is called on disk.
    ///
    /// Two fields because the two backends need different halves and neither
    /// can work out the other's. Ceph needs the *name*: an RBD image is filed
    /// under one, and a clone names its parent. A directory or an LVM pool
    /// needs the *file*, and a node files an image under its digest —
    /// `sha256-<hex>` — because the bytes have one identity and the names for
    /// them are many.
    ///
    /// That was the bug: each backend guessed the other's spelling. The
    /// directory pool looked for the resource name with its slashes flattened,
    /// LVM treated the name as a path outright, and only Ceph was right. A
    /// first-class operation, advertised in the API, the console and the
    /// contract, worked on one backend of three.
    ///
    /// `stored` is `None` for an image whose digest could not be read — the
    /// object is gone, or a cell that hands this agent no images at all. The
    /// backends then say so rather than opening a path they invented.
    Image {
        name: &'a str,
        stored: Option<&'a str>,
        digest: Option<&'a str>,
        source: Option<ImageSource<'a>>,
        /// What the image's record says it is.
        format: ImageFormat,
    },
    Snapshot(&'a str),
    /// A file on this machine — a backup on a target that is mounted here.
    File(Disk<'a>),
}

/// Fetch an image before a pool reads it. The node and pool agents share the
/// same content-addressed cache and the same digest verification path.
pub async fn image_on_disk(
    dir: &std::path::Path,
    name: &str,
    stored: Option<&str>,
    digest: Option<&str>,
    source: Option<ImageSource<'_>>,
) -> Result<std::path::PathBuf> {
    let Some(stored) = stored else {
        return Err(HostError::failed(format!(
            "{name} carries no digest this pool could read, so there is no image to copy"
        )));
    };
    let path = dir.join(stored);
    if !path.exists() {
        let (Some(digest), Some(source)) = (digest, source) else {
            return Err(HostError::failed(format!(
                "{name} is not cached at {} and its source is unavailable",
                path.display()
            )));
        };
        let layout = crate::hostfs::Layout {
            image_dir: dir.to_path_buf(),
            incoming_dir: dir.join("incoming"),
            ..Default::default()
        };
        crate::image_fetch::fetch_image(&layout, name, digest, source).await?;
    }
    Ok(path)
}

/// Where one backup's bytes go inside a target.
///
/// The resource's name with its slashes flattened, exactly as an image is
/// stored on a node — so a person looking at a target with `ls` can read which
/// copy is which, and two cells sharing a target cannot collide.
/// The snapshot id a backup takes its moment under.
///
/// Derived from the backup's own name so it is stable across passes: the same
/// backup asks for the same moment, and a leftover from a crashed pass is
/// recognisable rather than mistaken for somebody else's snapshot.
pub fn backup_moment(backup: &str) -> String {
    format!("backup-{}", backup.rsplit('/').next().unwrap_or(backup))
}

pub fn backup_path(target_path: &str, backup: &str) -> String {
    format!(
        "{}/{}",
        target_path.trim_end_matches('/'),
        backup.replace('/', "~")
    )
}

/// A storage backend. One implementation per real technology; the fake is what
/// every test uses.
#[async_trait::async_trait]
pub trait Storage: Send + Sync {
    /// Actual directory holding this pool's bytes, when it is a directory pool.
    /// This comes from the running backend, including externally configured pools.
    fn directory_root(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// What [`copy_out_snapshot`](Self::copy_out_snapshot) writes.
    fn backup_format(&self) -> ImageFormat {
        ImageFormat::Qcow2
    }

    async fn observe(&self) -> Result<PoolState>;
    /// Create the backing store, from whatever `source` says it starts as.
    ///
    /// Cloning is part of creating it, never a step afterwards — a volume that
    /// exists blank for one pass is a volume a guest can be started from, and
    /// the guest that boots it finds nothing.
    ///
    /// Takes the model's own [`VolumeSource`] rather than a pair of options, so
    /// "an image" and "a snapshot" cannot both be set by a caller that has not
    /// thought about which wins.
    async fn provision(
        &self,
        volume: &str,
        gib: u64,
        source: Origin<'_>,
        encryption_key: Option<&str>,
    ) -> Result<()>;
    /// Where this backend keeps a volume's bytes, in the words the machine
    /// opening them needs: a path for a directory or LVM pool, an `rbd:` name
    /// for Ceph.
    ///
    /// `None` when the volume is not this pool's, or when this backend has
    /// nothing a hypervisor could open directly.
    ///
    /// It is asked of the backend rather than derived from the volume's name
    /// because deriving it means every backend agreeing on a layout none of them
    /// share — which is precisely the mistake that left attaching a disk broken:
    /// the node built `…/instances/<guest>/<volume>`, a path nothing ever writes.
    async fn at(&self, volume: &str) -> Option<String>;

    async fn grow(&self, volume: &str, to_gib: u64) -> Result<()>;
    async fn destroy(&self, volume: &str) -> Result<()>;
    /// Remove what is left of a volume that was being made and never was one.
    ///
    /// [`Storage::observe`] does not count such a volume, so nothing would ask
    /// to destroy it when its object goes. A backend that leaves nothing behind
    /// has nothing to do.
    async fn clear_unfinished(&self, _volume: &str) -> Result<()> {
        Ok(())
    }

    /// Copy `volume` as it stands, under this name.
    ///
    /// Not "start copying": when this returns the copy is a copy of the moment
    /// it was asked for. A backend that returned early would have the pool
    /// report `taken` over a half-written file, and `reconcile_snapshot`
    /// deliberately never takes a snapshot twice — so a copy reported before it
    /// is one is a copy that is wrong for ever.
    async fn take_snapshot(&self, snapshot: &str, volume: &str) -> Result<()>;

    /// Destroy the copy. The volume it was taken from is untouched.
    async fn destroy_snapshot(&self, snapshot: &str) -> Result<()>;

    /// Write this volume's bytes out to `path`, and answer how many landed.
    ///
    /// The other half of a snapshot, and deliberately a different method: a
    /// snapshot stays in the pool and is cheap because it shares blocks with
    /// the volume; this leaves the pool entirely, which is the whole point and
    /// also why it costs a full copy. A backend that cannot do it says so
    /// rather than pretending — an empty file reported as a backup is worse
    /// than no backup, because somebody will believe it.
    ///
    /// Like `take_snapshot`, this returns when the copy *is* one. A backend
    /// that returned early would have the agent report `taken` over a
    /// half-written file, and a backup is never taken twice: the second copy
    /// would be of a different moment under a name somebody trusts.
    async fn copy_out(&self, volume: &str, path: &str) -> Result<u64>;

    /// The same, from a snapshot rather than from the live volume.
    ///
    /// This is what a backup uses. Reading a device a guest is still writing
    /// to for minutes does not produce an image of a moment: it produces
    /// blocks from many moments, which is strictly worse than the
    /// crash-consistent copy the contract promises, and which no filesystem
    /// checker can put back together. A snapshot is a moment, and every
    /// backend here already knows how to take one.
    ///
    /// The cost is not free and is worth stating: on a directory pool a
    /// snapshot is a second copy of the file, so a backup there needs the
    /// volume's size in spare room while it runs.
    async fn copy_out_snapshot(&self, snapshot: &str, path: &str) -> Result<u64>;
}

#[derive(Clone, Debug)]
pub struct PoolConfig {
    pub pool: String,
    pub placement: Placement,
    pub resync: Duration,
    pub agent_version: String,
    /// How this pool fetches an image it makes a volume from.
    pub fetching: Fetching,
}

impl PoolConfig {
    pub fn new(pool: &str, region: &str, cell: &str) -> Self {
        Self {
            pool: pool.to_string(),
            placement: Placement::new(region, cell),
            resync: Duration::from_secs(30),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            fetching: Fetching::default(),
        }
    }
}

#[derive(Clone)]
pub struct PoolAgent {
    config: PoolConfig,
    writer: Writer,
    /// Written, not read: what this pool reports about a volume it holds. What
    /// it is *told* about comes through `cell`.
    volumes: TypedStore<VolumeSpec, VolumeStatus>,
    snapshots: TypedStore<SnapshotSpec, SnapshotStatus>,
    backups: TypedStore<
        velstra_cloud_model::backup::BackupSpec,
        velstra_cloud_model::backup::BackupStatus,
    >,
    targets: TypedStore<
        velstra_cloud_model::backup::BackupTargetSpec,
        velstra_cloud_model::backup::BackupTargetStatus,
    >,
    pools: TypedStore<PoolSpec, PoolStatus>,
    /// Everything this pool reads about the cell — the only thing that grew with
    /// the cell rather than with this pool's own work. See [`crate::cell`].
    cell: Arc<dyn PoolReader>,
    storage: Arc<dyn Storage>,
    /// Where this pool's status writes go.
    ///
    /// `None` is the store, directly, which is what a pool on the same machine
    /// as etcd does. `Some` is the API — and until this existed, a pool anywhere
    /// else could not run at all: the agent opened the store unconditionally and
    /// died with `invalid uri: empty string` on a machine whose seed named an
    /// API and no store. It had grown the *reading* half of the API path and its
    /// own comment said so.
    sink: Option<Arc<dyn crate::sink::StatusSink>>,
    /// How the room left on a backup target is measured. Always [`free_gib`]
    /// outside this module's tests; see [`FreeSpace`].
    free_space: FreeSpace,
}

/// Keep disk exports out of the reconciliation loop. A source stays reserved
/// until its worker has finished, including hashing and temporary cleanup.
#[derive(Default)]
struct BackupWorkers {
    tasks: tokio::task::JoinSet<(String, Pass)>,
    active: BTreeMap<String, String>,
    attempted: BTreeMap<String, (u64, bool, std::time::Instant)>,
}

impl BackupWorkers {
    const LIMIT: usize = 4;

    fn holds_volume(&self, name: &str) -> bool {
        self.active.values().any(|source| source == name)
    }

    fn finished(&mut self, result: std::result::Result<(String, Pass), tokio::task::JoinError>) {
        match result {
            Ok((name, pass)) => {
                self.active.remove(&name);
                if pass.failures > 0 || pass.refused > 0 {
                    tracing::warn!(backup = %name, failures = pass.failures,
                        refused = pass.refused, "backup worker did not finish cleanly");
                }
            }
            Err(error) => {
                // Do not release unknown reservations and race an export.
                // A panicking worker is a process-level failure, not success.
                panic!("backup worker terminated unexpectedly: {error}");
            }
        }
    }
}

impl PoolAgent {
    /// Reads the store directly. [`PoolAgent::reading`] is the same agent
    /// pointed at something that hands it only its own share.
    pub fn new(store: Arc<dyn Store>, config: PoolConfig, storage: Arc<dyn Storage>) -> Self {
        let reader = Arc::new(crate::cell::StorePool::new(
            store.clone(),
            &config.placement.cell,
        ));
        Self::reading(store, config, storage, reader)
    }

    /// The same agent, writing through the API rather than to the store.
    ///
    /// What a pool on any machine but the control plane's needs. Reading was
    /// already possible that way; writing was not, so the role the setup wizard
    /// offers — a second machine that is `pool + hypervisor` — produced a unit
    /// that could not start.
    pub fn through(mut self, sink: Arc<dyn crate::sink::StatusSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    pub fn reading(
        store: Arc<dyn Store>,
        config: PoolConfig,
        storage: Arc<dyn Storage>,
        reader: Arc<dyn PoolReader>,
    ) -> Self {
        let cell = config.placement.cell.clone();
        Self {
            // A pool writes under its own name, so a store refusal says which
            // pool tried — the same identity discipline as a node.
            writer: Writer::agent(&config.pool),
            volumes: TypedStore::new(store.clone(), &cell, "volumes"),
            snapshots: TypedStore::new(store.clone(), &cell, "snapshots"),
            backups: TypedStore::new(store.clone(), &cell, "backups"),
            targets: TypedStore::new(store.clone(), &cell, "backup-targets"),
            pools: TypedStore::new(store, &cell, "pools"),
            config,
            cell: reader,
            storage,
            sink: None,
            free_space: free_gib,
        }
    }

    /// The same agent, measuring backup targets with `free_space` instead of
    /// `df`. Only for tests: a fixture's room must not depend on the disk the
    /// test happens to run on.
    #[cfg(test)]
    fn measuring_free_space_with(mut self, free_space: FreeSpace) -> Self {
        self.free_space = free_space;
        self
    }

    pub fn pool(&self) -> &str {
        &self.config.pool
    }

    /// Reconcile changes promptly, with a periodic fallback for missed events.
    pub async fn run(&self, shutdown: impl std::future::Future<Output = ()> + Send) {
        let mut wake = self.cell.wake().await;
        let mut watching = true;
        let mut ticker = tokio::time::interval(self.config.resync);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::pin!(shutdown);
        let mut workers = BackupWorkers::default();
        loop {
            tokio::select! {
                _ = &mut shutdown => {
                    // Finish exports before releasing their source reservations.
                    // Dropping a subprocess future is not proof its I/O stopped.
                    while let Some(result) = workers.tasks.join_next().await {
                        workers.finished(result);
                    }
                    return;
                },
                result = workers.tasks.join_next(), if !workers.tasks.is_empty() => {
                    if let Some(result) = result { workers.finished(result); }
                },
                _ = ticker.tick() => {},
                event = wake.recv(), if watching => {
                    if event.is_none() {
                        watching = false;
                        continue;
                    }
                }
                () = self.config.fetching.has_ended_one() => {},
            }
            while wake.try_recv().is_ok() {}
            let pass = self.resync_with_workers(Some(&mut workers)).await;
            if pass.failures > 0 || pass.refused > 0 {
                tracing::warn!(
                    pool = %self.config.pool,
                    failures = pass.failures,
                    refused = pass.refused,
                    "a pool pass did not go cleanly"
                );
            }
        }
    }

    /// One full pass: every volume assigned here, then the pool's own object.
    pub async fn resync(&self) -> Pass {
        self.resync_with_workers(None).await
    }

    async fn resync_with_workers(&self, mut workers: Option<&mut BackupWorkers>) -> Pass {
        let mut pass = Pass::default();

        let seen = match self.storage.observe().await {
            Ok(seen) => seen,
            Err(e) => {
                // Without a reading of the backend there is nothing to compare
                // against, and acting on the last known picture is how a volume
                // gets created twice. So nothing is *done* this pass — but it
                // is said.
                //
                // It used to only be logged, and that made an unreachable
                // backend the quietest failure in the platform: every volume on
                // it sat unprovisioned with no condition, no reason and no
                // event, and the only record was a line on whichever machine
                // runs this pool. Which is exactly the argument `backup_trouble`
                // makes a few hundred lines down — somebody asking "why is
                // there no volume" is looking at the object, months later, and a
                // log line is not where they will look.
                //
                // On the pool and not on the volumes: one backend being down is
                // one fact, and writing it onto a hundred objects would be a
                // hundred writes saying the same thing, all of which then have
                // to be cleaned up.
                tracing::error!(error = %e, "could not read this pool; doing nothing this pass");
                pass.failures += 1;
                self.unreachable(&e.to_string(), &mut pass).await;
                return pass;
            }
        };

        // A declarative pool must never be served by a different backend. Do
        // this before walking volumes: reporting the mismatch after an LVM
        // agent had already provisioned a volume meant the warning described
        // data that had just been written to the wrong place.
        //
        // And before anything is written where it cannot be checked: a read
        // that fails says nothing about the backend.
        let registered = match self.cell.pool(&self.config.pool).await {
            Ok(registered) => registered,
            Err(e) => {
                tracing::error!(error = %e, "could not read this pool's own object; doing nothing this pass");
                pass.failures += 1;
                return pass;
            }
        };
        if let Some(stored) = registered
            && let Some(expected) = expected_backend(stored.spec.backend)
            && expected != seen.backend
        {
            self.backend_mismatch(&stored, expected, &seen.backend, &mut pass)
                .await;
            return pass;
        }

        let volumes = match self.cell.volumes().await {
            Ok(volumes) => volumes,
            Err(e) => {
                tracing::error!(error = %e, "could not list volumes");
                pass.failures += 1;
                return pass;
            }
        };
        // Read once for the whole pass and handed to both halves: a volume
        // being restored needs to find its copy, and a backup being taken needs
        // its target. Two lists rather than one per object, for the same reason
        // the targets are read once rather than per backup.
        let mut copies = self.copies(&mut pass).await;
        // The targets first, and their answers kept: a volume being restored
        // and a backup being taken are both judged against what a target says
        // about itself, and a list read before anybody looked says nothing.
        copies.targets = self.target_sweep(copies.targets, &mut pass).await;

        for volume in volumes.iter().filter(|v| v.spec.pool == self.config.pool) {
            if workers.as_ref().is_some_and(|w| {
                w.holds_volume(&volume.meta.name.to_string())
                    || volume
                        .spec
                        .source_backup
                        .as_ref()
                        .is_some_and(|name| w.active.contains_key(name))
            }) {
                continue;
            }
            self.volume_pass(volume, &seen, &copies, &mut pass).await;
        }

        // Volumes first, copies second: a snapshot is of a volume, and a copy
        // asked for in the same pass that provisions its source would be a copy
        // of something not there yet. The other order converges one pass sooner
        // when a volume and its snapshots are deleted together, which is the
        // cheaper of the two problems to have.
        match self.cell.snapshots().await {
            Ok(snapshots) => {
                for snapshot in snapshots.iter().filter(|s| s.spec.pool == self.config.pool) {
                    let name = snapshot.meta.name.to_string();
                    let source = name.rsplit_once("/snapshots/").map(|(source, _)| source);
                    if workers
                        .as_ref()
                        .is_some_and(|w| source.is_some_and(|s| w.holds_volume(s)))
                    {
                        continue;
                    }
                    self.snapshot_pass(snapshot, &mut pass).await;
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "could not list snapshots");
                pass.failures += 1;
            }
        }

        // Copies that leave the pool, last: a backup is of a volume, and one
        // asked for in the same pass that provisions its source would be a copy
        // of something not there yet.
        if let Some(workers) = workers.as_mut() {
            self.dispatch_backups(&copies, workers, &mut pass).await;
        } else {
            self.backup_sweep(&copies, &mut pass).await;
        }

        self.pool_pass(&volumes, &seen, &mut pass).await;
        pass
    }

    async fn volume_pass(
        &self,
        stored: &Volume,
        seen: &PoolState,
        copies: &Copies,
        pass: &mut Pass,
    ) {
        let name = stored.meta.name.to_string();

        // Claim first, act never before. A volume whose status another pool
        // still owns is one that pool has not let go of, and provisioning it
        // here would put the same name on two backends.
        match stored.status.pool.as_deref() {
            Some(owner) if owner == self.config.pool => {}
            Some(_) => return,
            None => {
                let me = self.config.pool.clone();
                reporting::claim(
                    &self.volumes,
                    self.sink.as_ref(),
                    stored,
                    |status| status.pool = Some(me),
                    &self.writer,
                    pass,
                )
                .await;
                return;
            }
        }

        let here = seen.of(&name);

        let may_have_leftovers = |volume: &Volume| {
            volume.meta.is_deleting()
                && !here.exists
                && holds_its_name(volume, &volume.status.conditions)
        };
        let now;
        let stored = if may_have_leftovers(stored) || !reconcile_volume(stored, here).is_empty() {
            now = match self.volume_now(stored, pass).await {
                Some(now) => now,
                None => return,
            };
            &now
        } else {
            stored
        };

        // What is here already is looked after whatever it was made from. It is
        // the filling of a new one that would read somebody else's bytes.
        let stranger = stranger_in(stored).filter(|_| !here.exists && !stored.meta.is_deleting());
        if is_not_held_yet(&stored.meta)
            && stranger.is_none()
            && !reconcile_volume(stored, here).is_empty()
        {
            let conditions = |status: &mut VolumeStatus, waits| {
                set_condition(&mut status.conditions, waits);
            };
            return self
                .waits_to_be_held(&self.volumes, stored, conditions, pass)
                .await;
        }

        let mut next = stored.clone();
        let mut trouble = None;
        let mut waits = None;
        // Before it is reported as released, or its space is never given back.
        if may_have_leftovers(stored)
            && let Err(e) = self.storage.clear_unfinished(&name).await
        {
            tracing::warn!(volume = %name, error = %e, "what is left of this volume could not be removed");
            pass.failures += 1;
            trouble = Some(("PoolFailed", e.to_string()));
        }
        let actions = match stranger {
            Some(stranger) => {
                trouble = Some((NOT_OF_THIS_PROJECT, format!("{stranger}; nothing was made")));
                Vec::new()
            }
            // Said to be let go of, and here: it is reported as held first.
            None if stored.meta.is_deleting()
                && !holds_its_name(stored, &stored.status.conditions) =>
            {
                Vec::new()
            }
            None => reconcile_volume(stored, here),
        };
        for action in actions {
            match self.perform(&action, copies).await {
                Ok(()) => pass.actions += 1,
                Err(HostError::Waiting(what)) => {
                    waits = Some(what);
                    break;
                }
                Err(e) => {
                    tracing::warn!(volume = %name, error = %e, "this volume could not be brought into line");
                    pass.failures += 1;
                    trouble = Some(("PoolFailed", e.to_string()));
                    break;
                }
            }
        }

        // Re-read: acting changed the pool, and reporting the picture from
        // before it would be a status that describes a world one pass old.
        let after = match self.storage.observe().await {
            Ok(after) => after.of(&name),
            Err(e) => {
                tracing::error!(error = %e, "could not re-read this pool after acting");
                pass.failures += 1;
                here
            }
        };

        next.status.provisioned = after.exists;
        next.status.actual_size_gib = after.gib;
        // Where the bytes are, for whoever has to open them. Only once they
        // exist: a path to a volume that is not provisioned yet is a promise
        // this pool cannot keep, and a node acting on it fails in the confusing
        // way rather than waiting in the obvious one.
        next.status.at = match after.exists {
            true => self.storage.at(&name).await,
            false => None,
        };
        next.status.observed_generation = stored.meta.generation;
        let is_gone = !after.exists && trouble.is_none();
        set_condition(
            &mut next.status.conditions,
            match trouble {
                Some((reason, why)) => Condition::new(
                    "Ready",
                    ConditionStatus::False,
                    reason,
                    &why,
                    stored.meta.generation,
                ),
                None => match waits {
                    Some(what) => Condition::new(
                        "Ready",
                        ConditionStatus::Unknown,
                        "FetchingImage",
                        &what,
                        stored.meta.generation,
                    ),
                    None => volume_condition(stored, after),
                },
            },
        );
        // The pool cannot drop its own finalizer — `meta` belongs to a
        // controller — so it publishes the one fact a controller needs to drop
        // it. An explicit condition rather than a controller inferring release
        // from `provisioned == false`, because that inference would be a second
        // definition of "let go" living somewhere else, and the two would
        // disagree the first time a volume failed to provision.
        set_condition(
            &mut next.status.conditions,
            release_condition(is_gone, stored.meta.is_deleting(), stored.meta.generation),
        );
        reporting::report(
            &self.volumes,
            self.sink.as_ref(),
            stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    /// Every copy this pool owes a target.
    ///
    /// Read as two lists — the backups and the targets — because a target is
    /// one row per place copies are kept, and forty backups pointing at three
    /// targets should be three reads rather than forty.
    /// The cell's copies and the places they are kept, read once per pass.
    ///
    /// Empty when they cannot be read, and that direction is deliberate: a
    /// restore then refuses with "no copy this pool can read", which is
    /// recoverable and true, rather than provisioning a blank volume under a
    /// name somebody expects their data to be behind.
    async fn copies(&self, pass: &mut Pass) -> Copies {
        let backups = match self.cell.backups().await {
            Ok(backups) => backups,
            Err(e) => {
                tracing::error!(error = %e, "could not list backups");
                pass.failures += 1;
                return Copies::unread(&e);
            }
        };
        let targets = match self.cell.backup_targets().await {
            Ok(targets) => targets,
            Err(e) => {
                tracing::error!(error = %e, "could not list backup targets");
                pass.failures += 1;
                return Copies::unread(&e);
            }
        };
        // Not fatal: without the images this still restores, snapshots and
        // provisions blank volumes. Only a volume *from an image* needs them,
        // and that one waits and says why.
        let (images, mut unread) = match self.cell.images().await {
            Ok(images) => (images, None),
            Err(e) => {
                tracing::error!(error = %e, "could not list images");
                pass.failures += 1;
                (Default::default(), Some(e.to_string()))
            }
        };
        let left_out = velstra_cloud_model::unread::names(
            [&backups.unreadable, &targets.unreadable, &images.unreadable]
                .into_iter()
                .flatten(),
        );
        if unread.is_none() && !left_out.is_empty() {
            unread = Some(format!("{left_out} cannot be read"));
        }
        Copies {
            // A copy whose target cannot be read is left for a later pass.
            // Judged now it would be told that its target does not exist.
            backups: backups
                .items
                .into_iter()
                .filter(|b| !targets.leaves_out(&b.spec.target))
                .collect(),
            targets: targets.items,
            images: images.items,
            unread,
        }
    }

    /// What each target looks like from this machine.
    ///
    /// The one thing worth reporting about a target, and it was consulted long
    /// before anything wrote it: `may_back_up` refuses a target that is not
    /// writable, so with nobody reporting, *every* backup was refused — the
    /// platform holding a door shut and blaming the door.
    ///
    /// Claimed like anything else, and the claim matters more here than usual:
    /// a target can be mounted on several machines, and two pools reporting on
    /// one object would be two answers to "is the mount up" from two different
    /// mounts.
    /// Hands back what it wrote, rather than leaving the pass to re-read it.
    ///
    /// The targets were read at the top of the pass, and looking at them
    /// changes them — so a backup judged against the list as it was read would
    /// be judged against a target that had not reported yet, and refused for a
    /// pass. Returning the updated rows costs nothing and removes the whole
    /// question.
    async fn target_sweep(
        &self,
        targets: Vec<velstra_cloud_model::resources::BackupTarget>,
        pass: &mut Pass,
    ) -> Vec<velstra_cloud_model::resources::BackupTarget> {
        let mut out = Vec::with_capacity(targets.len());
        for target in targets {
            let target = &target;
            // Only what an operator gave this pool. A target names its reporter
            // in its spec; one that names another pool — or nobody — is not
            // this agent's to answer for, and the access rule would refuse the
            // write anyway.
            if target.spec.agent != self.config.pool {
                out.push(target.clone());
                continue;
            }
            // Claimed in the same breath as the first report: the assignment
            // is already an operator's decision, so there is nothing to race
            // over and nothing to wait a pass for.
            let mut next = target.clone();
            if next.status.agent.as_deref() != Some(self.config.pool.as_str()) {
                next.status.agent = Some(self.config.pool.clone());
            }
            out.push(self.look_and_report(target, next, pass).await);
        }
        out
    }

    /// Look at one target and say what is there.
    async fn look_and_report(
        &self,
        target: &velstra_cloud_model::resources::BackupTarget,
        mut next: velstra_cloud_model::resources::BackupTarget,
        pass: &mut Pass,
    ) -> velstra_cloud_model::resources::BackupTarget {
        {
            let (writable, free_gib, why) = look_at_target(&target.spec.path, self.free_space);
            next.status.writable = Some(writable);
            next.status.free_gib = free_gib;
            next.status.observed_generation = target.meta.generation;
            set_condition(
                &mut next.status.conditions,
                match &why {
                    Some(why) => Condition::new(
                        "Ready",
                        ConditionStatus::False,
                        "NotWritable",
                        why,
                        target.meta.generation,
                    ),
                    None => Condition::new(
                        "Ready",
                        ConditionStatus::True,
                        "Writable",
                        "",
                        target.meta.generation,
                    ),
                },
            );
            reporting::report(
                &self.targets,
                self.sink.as_ref(),
                target,
                next.clone(),
                &self.writer,
                pass,
            )
            .await;
            next
        }
    }

    async fn dispatch_backups(
        &self,
        copies: &Copies,
        workers: &mut BackupWorkers,
        pass: &mut Pass,
    ) {
        // What is not in a list nobody could read is not gone, and forgetting
        // when it was last tried is trying it again at once.
        workers.attempted.retain(|name, _| {
            copies.unread.is_some()
                || copies
                    .backups
                    .iter()
                    .any(|b| b.meta.name.to_string() == *name)
        });
        for backup in copies
            .backups
            .iter()
            .filter(|b| b.spec.pool == self.config.pool)
        {
            let name = backup.meta.name.to_string();
            if workers.active.contains_key(&name) {
                continue;
            }
            if backup.status.agent.is_none() {
                // Claiming is a status write, not a disk operation; do not queue
                // it behind an export or delay the first copy by a retry period.
                self.backup_pass(backup, &copies.targets, pass).await;
                continue;
            }
            if backup.status.agent.as_deref() == Some(&self.config.pool)
                && !backup.status.taken
                && !backup.meta.is_deleting()
                && self
                    .backup_destination(backup, &copies.targets, pass)
                    .await
                    .is_none()
            {
                continue;
            }
            // Not tried, so that it is not kept waiting once it is held.
            if backup.status.agent.as_deref() == Some(&self.config.pool)
                && !is_settled(backup)
                && is_not_held_yet(&backup.meta)
            {
                self.backup_waits_to_be_held(backup, pass).await;
                continue;
            }
            if backup.status.agent.as_deref() != Some(&self.config.pool)
                || (backup.status.taken && !backup.meta.is_deleting())
                || workers.tasks.len() >= BackupWorkers::LIMIT
                || workers.holds_volume(&backup.spec.volume)
            {
                continue;
            }
            if workers
                .attempted
                .get(&name)
                .is_some_and(|(generation, deleting, at)| {
                    *generation == backup.meta.generation
                        && *deleting == backup.meta.is_deleting()
                        && at.elapsed() < self.config.resync
                })
            {
                continue;
            }
            workers.attempted.insert(
                name.clone(),
                (
                    backup.meta.generation,
                    backup.meta.is_deleting(),
                    std::time::Instant::now(),
                ),
            );
            workers
                .active
                .insert(name.clone(), backup.spec.volume.clone());
            let agent = self.clone();
            let backup = backup.clone();
            let targets = copies.targets.clone();
            workers.tasks.spawn(async move {
                let mut pass = Pass::default();
                agent.backup_pass(&backup, &targets, &mut pass).await;
                (name, pass)
            });
        }
        for (backup, path) in self.verification_candidates(copies) {
            let name = backup.meta.name.to_string();
            if workers.tasks.len() >= BackupWorkers::LIMIT
                || workers.active.contains_key(&name)
                || workers.holds_volume(&backup.spec.volume)
            {
                continue;
            }
            if workers
                .attempted
                .get(&name)
                .is_some_and(|(generation, deleting, at)| {
                    *generation == backup.meta.generation
                        && *deleting == backup.meta.is_deleting()
                        && at.elapsed() < self.config.resync
                })
            {
                continue;
            }
            workers.attempted.insert(
                name.clone(),
                (
                    backup.meta.generation,
                    backup.meta.is_deleting(),
                    std::time::Instant::now(),
                ),
            );
            workers
                .active
                .insert(name.clone(), backup.spec.volume.clone());
            let agent = self.clone();
            workers.tasks.spawn(async move {
                let mut pass = Pass::default();
                agent.verify_one(&backup, &path, &mut pass).await;
                (name, pass)
            });
        }
    }

    async fn backup_sweep(&self, copies: &Copies, pass: &mut Pass) {
        for backup in copies
            .backups
            .iter()
            .filter(|b| b.spec.pool == self.config.pool)
        {
            self.backup_pass(backup, &copies.targets, pass).await;
        }
        self.verify_sweep(copies, pass).await;
    }

    /// Read one copy back per target and check it against its digest.
    ///
    /// Until this existed the platform could say a backup had been *written*
    /// and nothing more. That is a weaker claim than it looks: bit rot, a
    /// filesystem that lied about a flush, a target quietly remounted read-only
    /// over an old copy of itself — none of them change the fact that bytes
    /// were once written, and all of them are found at restore time, which is
    /// the worst moment to find anything.
    ///
    /// One copy per target per pass. The pass also provisions volumes and takes
    /// snapshots, and those are not optional; reading every overdue copy would
    /// let a target with a hundred of them starve the work somebody is waiting
    /// on. See [`velstra_cloud_model::backup::next_to_verify`].
    fn verification_candidates(
        &self,
        copies: &Copies,
    ) -> Vec<(velstra_cloud_model::resources::Backup, String)> {
        let mut selected = Vec::new();
        for target in &copies.targets {
            let target_name = target.meta.name.to_string();
            // Only the agent that owns the target reads from it. A shared mount
            // visible to three machines would otherwise be read by all three,
            // which triples the I/O to answer one question.
            if target.spec.agent != self.config.pool {
                continue;
            }
            if target.spec.verify_every_hours == 0 {
                continue;
            }

            // Only copies this pool made: a backup's bytes came out of one pool
            // and its object is claimed by that pool's agent.
            let mine: Vec<velstra_cloud_model::backup::CopyView> = copies
                .backups
                .iter()
                .filter(|b| b.spec.pool == self.config.pool)
                .filter(|b| b.spec.target == target_name)
                .filter(|b| b.status.taken)
                .filter_map(|b| {
                    Some(velstra_cloud_model::backup::CopyView {
                        name: b.meta.name.to_string(),
                        taken_at: b.status.taken_at?,
                        verified_at: b.status.verified_at,
                        deleting: b.meta.is_deleting(),
                    })
                })
                .collect();

            let Some(chosen) = velstra_cloud_model::backup::next_to_verify(
                target.spec.verify_every_hours,
                &mine,
                Timestamp::now(),
            ) else {
                continue;
            };
            let Some(stored) = copies
                .backups
                .iter()
                .find(|b| b.meta.name.to_string() == chosen)
            else {
                continue;
            };
            selected.push((stored.clone(), target.spec.path.clone()));
        }
        selected
    }

    async fn verify_sweep(&self, copies: &Copies, pass: &mut Pass) {
        for (stored, path) in self.verification_candidates(copies) {
            self.verify_one(&stored, &path, pass).await;
        }
    }

    /// Read one copy back, compare, and say what was found on the backup.
    async fn verify_one(
        &self,
        stored: &velstra_cloud_model::resources::Backup,
        target_path: &str,
        pass: &mut Pass,
    ) {
        let name = stored.meta.name.to_string();
        let path = backup_path(target_path, &name);

        // A copy written before digests existed. It is not sound and not
        // broken: nobody can tell, and saying so is the only honest answer.
        // Recording a digest now would bless whatever is on the target today,
        // which is exactly the question being asked.
        let Some(want) = stored.status.digest.clone() else {
            let mut next = stored.clone();
            next.status.verify_error = Some(
                "no digest was recorded when this copy was made, so reading it back \
                 proves nothing; the next copy of this volume will carry one"
                    .into(),
            );
            next.status.observed_generation = stored.meta.generation;
            set_condition(
                &mut next.status.conditions,
                Condition::new(
                    "Ready",
                    ConditionStatus::True,
                    "Unverifiable",
                    "the copy is here; whether it is intact cannot be established",
                    stored.meta.generation,
                ),
            );
            reporting::report(
                &self.backups,
                self.sink.as_ref(),
                stored,
                next,
                &self.writer,
                pass,
            )
            .await;
            return;
        };

        pass.actions += 1;
        let found = match crate::hostfs::sha256_file(std::path::Path::new(&path)).await {
            Ok(hex) => format!("sha256:{hex}"),
            Err(e) => {
                // The copy could not be read at all — gone, or a mount that is
                // no longer there. Louder than a mismatch, not different in
                // kind: either way this is not a backup any more.
                pass.failures += 1;
                self.verify_failed(
                    stored,
                    format!("this copy could not be read back from {path}: {e}"),
                    "Unreadable",
                    pass,
                )
                .await;
                return;
            }
        };

        if found != want {
            pass.failures += 1;
            self.verify_failed(
                stored,
                format!(
                    "this copy no longer matches what was written: expected {want}, \
                     found {found}. The bytes are still on the target and nothing here \
                     will remove them — a restore from this copy would not be the volume \
                     it was made from"
                ),
                "DigestMismatch",
                pass,
            )
            .await;
            return;
        }

        let mut next = stored.clone();
        next.status.verified_at = Some(Timestamp::now());
        next.status.verify_error = None;
        next.status.observed_generation = stored.meta.generation;
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::True,
                "Verified",
                &format!("read back from {path} and it matches"),
                stored.meta.generation,
            ),
        );
        reporting::report(
            &self.backups,
            self.sink.as_ref(),
            stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    /// Say on the backup that reading it back did not work out.
    ///
    /// The copy is never deleted. A failed verification is the one moment
    /// somebody has to look themselves: it may be the copy that rotted, or the
    /// filesystem under it, or a restore already running from this very file.
    /// Destroying the only artefact would take that decision away, and it is
    /// not the platform's to take.
    async fn verify_failed(
        &self,
        stored: &velstra_cloud_model::resources::Backup,
        why: String,
        reason: &str,
        pass: &mut Pass,
    ) {
        tracing::error!(backup = %stored.meta.name, reason, "{why}");
        let mut next = stored.clone();
        next.status.verify_error = Some(why.clone());
        next.status.observed_generation = stored.meta.generation;
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::False,
                reason,
                &why,
                stored.meta.generation,
            ),
        );
        reporting::report(
            &self.backups,
            self.sink.as_ref(),
            stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    /// One backup: claim it, copy the bytes out, report what is on the target.
    ///
    /// The same shape as a snapshot and the same reason for it — `status.taken`
    /// is consulted, not just reported, so a copy is never made twice. What is
    /// different is where the bytes go: out of the pool entirely, which is the
    /// whole point of a backup and also why it costs a full copy rather than a
    /// share of blocks.
    async fn backup_pass(
        &self,
        stored: &velstra_cloud_model::resources::Backup,
        targets: &[velstra_cloud_model::resources::BackupTarget],
        pass: &mut Pass,
    ) {
        let name = stored.meta.name.to_string();

        match stored.status.agent.as_deref() {
            Some(owner) if owner == self.config.pool => {}
            Some(_) => return,
            None => {
                let me = self.config.pool.clone();
                reporting::claim(
                    &self.backups,
                    self.sink.as_ref(),
                    stored,
                    |status| status.agent = Some(me),
                    &self.writer,
                    pass,
                )
                .await;
                return;
            }
        }

        // Already made, or already let go of. This is every pass after the
        // first, and it has to cost one comparison.
        if is_settled(stored) {
            return;
        }
        // A copy is found by its name, and made or removed for good.
        let Some(stored) = &self.backup_now(stored, pass).await else {
            return;
        };
        if is_settled(stored) {
            return;
        }

        // Deleting: take the bytes off the target and say so, before anything
        // else. Without this a `keep: 7` schedule expired the *record* every
        // day and left the file — half a terabyte a week of copies nothing
        // referenced, nothing counted and nothing could ever find again.
        if stored.meta.is_deleting() {
            self.release_copy(stored, targets, pass).await;
            return;
        }

        let Some(target_path) = self.backup_destination(stored, targets, pass).await else {
            return;
        };
        if is_not_held_yet(&stored.meta) {
            return self.backup_waits_to_be_held(stored, pass).await;
        }
        let path = backup_path(&target_path, &name);
        // A snapshot first, and the copy from that. Reading a device the guest
        // is still writing to for minutes gives blocks from many moments,
        // which is not the crash-consistent copy the contract promises and is
        // not something a filesystem checker can repair. Named after the
        // backup, so a leftover from an agent that died mid-copy is
        // identifiable and is retaken rather than restored from.
        let moment = format!("{}/snapshots/{}", stored.spec.volume, backup_moment(&name));
        // Taken fresh every time: a leftover from a crashed pass is of the
        // wrong moment, and a copy of it would wear this backup's name.
        let _ = self.storage.destroy_snapshot(&moment).await;
        if let Err(e) = self
            .storage
            .take_snapshot(&moment, &stored.spec.volume)
            .await
        {
            self.backup_trouble(
                stored,
                format!("could not take the moment to copy: {e}"),
                "NoMoment",
                pass,
            )
            .await;
            return;
        }
        let copied = self.storage.copy_out_snapshot(&moment, &path).await;
        // The export has stopped reading the snapshot on both outcomes. A
        // failed target must not pin source blocks until the next retry (which
        // may never happen if the backup is deleted or its target disabled).
        if let Err(e) = self.storage.destroy_snapshot(&moment).await {
            tracing::warn!(backup = %name, error = %e, "the moment taken for this copy could not be removed");
        }
        let written = match copied {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!(backup = %name, error = %e, "this copy could not be made");
                pass.failures += 1;
                self.backup_trouble(stored, e.to_string(), "CopyFailed", pass)
                    .await;
                return;
            }
        };
        pass.actions += 1;

        // The source's size as this pool has it, which is the smallest volume
        // that can be restored from the copy — a different number from what the
        // copy occupies, and both are worth knowing.
        let size_gib = self
            .storage
            .observe()
            .await
            .ok()
            .and_then(|seen| seen.volumes.get(&stored.spec.volume).copied())
            .unwrap_or(0);

        // Hash what was just written, while it is still the thing that was
        // written. This is the only moment a digest is worth anything: taken
        // now, it is a record of bytes known good, and every later read-back is
        // measured against it. Computed on a second pass it would only ever
        // certify whatever the target holds by then.
        //
        // A hash that cannot be computed is not a failed backup. The copy is
        // there and restorable; what is missing is the ability to prove it
        // later, so the copy stands and the field stays `None` — which reads
        // exactly as it should when verification comes round.
        let digest = match crate::hostfs::sha256_file(std::path::Path::new(&path)).await {
            Ok(hex) => Some(format!("sha256:{hex}")),
            Err(e) => {
                tracing::warn!(
                    backup = %name,
                    error = %e,
                    "the copy was made but could not be hashed; it cannot be verified later"
                );
                None
            }
        };

        let mut next = stored.clone();
        next.status.taken = true;
        next.status.size_gib = size_gib;
        next.status.stored_bytes = written;
        next.status.format = Some(self.storage.backup_format());
        next.status.digest = digest;
        next.status.taken_at = Some(Timestamp::now());
        next.status.observed_generation = stored.meta.generation;
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::True,
                "Taken",
                &format!("copied to {path}"),
                stored.meta.generation,
            ),
        );
        reporting::report(
            &self.backups,
            self.sink.as_ref(),
            stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    /// Admission remains responsive even when every disk worker is occupied.
    async fn backup_destination(
        &self,
        stored: &velstra_cloud_model::resources::Backup,
        targets: &[velstra_cloud_model::resources::BackupTarget],
        pass: &mut Pass,
    ) -> Option<String> {
        if let Some(stranger) = stranger_in(stored) {
            let why = format!("{stranger}; nothing was copied");
            self.backup_trouble(stored, why, NOT_OF_THIS_PROJECT, pass)
                .await;
            return None;
        }
        let Some(target) = targets
            .iter()
            .find(|t| t.meta.name.to_string() == stored.spec.target)
        else {
            self.backup_trouble(
                stored,
                format!("{} does not exist", stored.spec.target),
                "NoTarget",
                pass,
            )
            .await;
            return None;
        };

        // The model's rule, asked here rather than re-derived: a target that is
        // the volume's own pool is a copy that dies with what it was copied
        // from, and it is refused by name.
        let view = velstra_cloud_model::backup::TargetView {
            name: target.meta.name.to_string(),
            path: target.spec.path.clone(),
            accepting: target.spec.accepting && !target.meta.is_deleting(),
            writable: target.status.writable,
            same_pool_as: self
                .storage
                .directory_root()
                .filter(|root| {
                    let target_path = std::fs::canonicalize(&target.spec.path)
                        .unwrap_or_else(|_| std::path::PathBuf::from(&target.spec.path));
                    velstra_cloud_model::backup::path_is_within(
                        &target_path.to_string_lossy(),
                        &root.to_string_lossy(),
                    )
                })
                .map(|_| self.config.pool.clone()),
        };
        if let Err(why) =
            velstra_cloud_model::backup::may_back_up(&stored.spec.volume, &self.config.pool, &view)
        {
            self.backup_trouble(stored, why.to_string(), "TargetUnusable", pass)
                .await;
            return None;
        }

        // Is there room to write at all? Asked before a byte is read, because
        // the alternative is discovering it after minutes of copying — with a
        // truncated file on the target and a filesystem too full for anybody
        // else's backup, or for the delete that would make room. Skipped when
        // nobody reports on the target: unknown is not "full", and the copy
        // then fails on the write, loudly, on this backup. Same rule as
        // writability, and see `room_on` for why this is not "does this copy
        // fit".
        if target.status.agent.is_some()
            && let Err(why) = velstra_cloud_model::backup::room_on(
                &target.meta.name.to_string(),
                target.status.free_gib,
            )
        {
            self.backup_trouble(stored, why.to_string(), "NoRoom", pass)
                .await;
            return None;
        }

        Some(target.spec.path.clone())
    }

    /// Say on the object why a copy has not been made.
    ///
    /// On the backup rather than in a log on whichever machine happens to run
    /// this pool: "why is there no copy" is asked by somebody looking at the
    /// backup, months later, and a log line is not where they will look.
    /// Remove a deleted backup's bytes from the target, and let the record go.
    ///
    /// The path is derived the same way it was written, so this finds the file
    /// the copy went to and nothing else. A copy that is already gone is not a
    /// failure — a delete whose answer was lost has to be safe to ask again.
    ///
    /// A target that no longer exists is the one case where the bytes cannot
    /// be reached. The record is released anyway, with the reason on it: a
    /// backup held for ever by a target somebody removed is a project that can
    /// never be deleted, and those bytes went with the target's filesystem.
    async fn release_copy(
        &self,
        stored: &velstra_cloud_model::resources::Backup,
        targets: &[velstra_cloud_model::resources::BackupTarget],
        pass: &mut Pass,
    ) {
        let name = stored.meta.name.to_string();
        let mut gone = true;
        let mut why = String::new();
        match targets
            .iter()
            .find(|t| t.meta.name.to_string() == stored.spec.target)
        {
            Some(target) => {
                let path = backup_path(&target.spec.path, &name);
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => {
                        pass.actions += 1;
                        tracing::info!(backup = %name, %path, "took a deleted copy off the target");
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        gone = false;
                        why = format!("{path}: {e}");
                        pass.failures += 1;
                        tracing::warn!(backup = %name, error = %e, "could not remove a deleted copy");
                    }
                }
            }
            None => {
                why = format!(
                    "{} no longer exists, so this copy's bytes cannot be reached from here",
                    stored.spec.target
                );
                tracing::warn!(backup = %name, "released a copy whose target is gone");
            }
        }
        let mut next = stored.clone();
        next.status.taken = false;
        next.status.observed_generation = stored.meta.generation;
        if !why.is_empty() {
            set_condition(
                &mut next.status.conditions,
                Condition::new(
                    "Ready",
                    ConditionStatus::False,
                    "CopyNotRemoved",
                    &why,
                    stored.meta.generation,
                ),
            );
        }
        set_condition(
            &mut next.status.conditions,
            release_condition(gone, true, stored.meta.generation),
        );
        reporting::report(
            &self.backups,
            self.sink.as_ref(),
            stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    async fn backup_trouble(
        &self,
        stored: &velstra_cloud_model::resources::Backup,
        why: String,
        reason: &str,
        pass: &mut Pass,
    ) {
        let mut next = stored.clone();
        next.status.observed_generation = stored.meta.generation;
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::False,
                reason,
                &why,
                stored.meta.generation,
            ),
        );
        reporting::report(
            &self.backups,
            self.sink.as_ref(),
            stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    /// One snapshot: claim it, do what the model says, report what is there.
    ///
    /// The pool is re-observed rather than reasoned about, exactly as for a
    /// volume — and here it matters more, because `status.taken` is the one
    /// stored value the model *consults*. Setting it from what was attempted
    /// rather than from what is there would make a failed copy permanent: a
    /// snapshot that says `taken` is never taken again, on purpose, because a
    /// copy made later is a copy of a different moment under a name somebody
    /// trusts.
    async fn snapshot_pass(&self, stored: &Snapshot, pass: &mut Pass) {
        let name = stored.meta.name.to_string();

        match stored.status.pool.as_deref() {
            Some(owner) if owner == self.config.pool => {}
            Some(_) => return,
            None => {
                let me = self.config.pool.clone();
                reporting::claim(
                    &self.snapshots,
                    self.sink.as_ref(),
                    stored,
                    |status| status.pool = Some(me),
                    &self.writer,
                    pass,
                )
                .await;
                return;
            }
        }

        // Read again rather than reuse the pass's picture: a volume acted on
        // earlier in this same pass may have changed what is here, and taking a
        // copy of a stale reading is how one gets made twice.
        let before = match self.storage.observe().await {
            Ok(seen) => seen.snapshot_of(&name),
            Err(e) => {
                tracing::error!(error = %e, "could not read this pool before a snapshot");
                pass.failures += 1;
                return;
            }
        };

        let now;
        let stored = if reconcile_snapshot(stored, before).is_empty() {
            stored
        } else {
            now = match self.snapshot_now(stored, pass).await {
                Some(now) => now,
                None => return,
            };
            &now
        };
        if is_not_held_yet(&stored.meta) && !reconcile_snapshot(stored, before).is_empty() {
            let conditions = |status: &mut SnapshotStatus, waits| {
                set_condition(&mut status.conditions, waits);
            };
            return self
                .waits_to_be_held(&self.snapshots, stored, conditions, pass)
                .await;
        }
        // Said to be let go of, and here: it is reported as held first.
        let actions =
            match stored.meta.is_deleting() && !holds_its_name(stored, &stored.status.conditions) {
                true => Vec::new(),
                false => reconcile_snapshot(stored, before),
            };

        let mut trouble = None;
        for action in actions {
            let done = match &action {
                SnapshotAction::Take { snapshot, volume } => {
                    self.storage.take_snapshot(snapshot, volume).await
                }
                SnapshotAction::Destroy { snapshot } => {
                    self.storage.destroy_snapshot(snapshot).await
                }
            };
            match done {
                Ok(()) => pass.actions += 1,
                Err(e) => {
                    tracing::warn!(snapshot = %name, error = %e, "this copy could not be brought into line");
                    pass.failures += 1;
                    trouble = Some(e.to_string());
                    break;
                }
            }
        }

        let after = match self.storage.observe().await {
            Ok(seen) => seen.snapshot_of(&name),
            Err(e) => {
                tracing::error!(error = %e, "could not re-read this pool after a snapshot");
                pass.failures += 1;
                before
            }
        };

        let mut next = stored.clone();
        next.status.taken = after.exists;
        next.status.size_gib = after.gib;
        next.status.observed_generation = stored.meta.generation;
        set_condition(
            &mut next.status.conditions,
            match trouble {
                Some(why) => Condition::new(
                    "Ready",
                    ConditionStatus::False,
                    "PoolFailed",
                    &why,
                    stored.meta.generation,
                ),
                None => snapshot_condition(stored, after),
            },
        );
        set_condition(
            &mut next.status.conditions,
            release_condition(
                !after.exists,
                stored.meta.is_deleting(),
                stored.meta.generation,
            ),
        );
        reporting::report(
            &self.snapshots,
            self.sink.as_ref(),
            stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    /// What a backup is, from its record.
    fn format_of(&self, name: &str, copies: &Copies) -> Result<ImageFormat> {
        let backup = copies
            .backup(name)
            .ok_or_else(|| HostError::failed(format!("{name} is not a backup in this cell")))?;
        backup
            .status
            .format
            .ok_or_else(|| HostError::failed(format!("{name} does not say what format it is in")))
    }

    async fn perform(&self, action: &VolumeAction, copies: &Copies) -> Result<()> {
        match action {
            VolumeAction::Provision {
                volume,
                gib,
                source,
                encryption_key,
            } => {
                // A backup is resolved here and nowhere else: it takes the
                // backup, the target it names and that target's path, and a
                // backend has none of the three. What a backend is handed is a
                // file it can open.
                let stored = match source {
                    VolumeSource::Image(image) => copies.stored_name_of(image),
                    _ => None,
                };
                let local_roots = copies.target_paths();
                let origin = match source {
                    VolumeSource::Blank => Origin::Blank,
                    // Resolved here and nowhere else, exactly as a backup is:
                    // it takes the image object and this pool has one, while a
                    // backend has neither.
                    VolumeSource::Image(image) => {
                        let object = copies.known(image, copies.image(image))?;
                        if let Some(object) = object.filter(|i| !i.status.is_verified_for(&i.spec))
                        {
                            return Err(HostError::failed(not_verified(object)));
                        }
                        Origin::Image {
                            name: image,
                            stored: stored.as_deref(),
                            digest: object.map(|object| object.spec.digest.as_str()),
                            source: object.and_then(|object| {
                                ImageSource::of(object, &local_roots, &self.config.fetching)
                            }),
                            format: object.map(|object| object.spec.format).unwrap_or_default(),
                        }
                    }
                    VolumeSource::Snapshot(snapshot) => Origin::Snapshot(snapshot),
                    VolumeSource::Backup(backup) => {
                        let Some(path) = copies.known(backup, copies.path_of(backup))? else {
                            // Refused rather than made blank. A volume that was
                            // asked to be a restore and quietly came up empty
                            // is the worst outcome available: it boots, it is
                            // the right size, and everything that was on it is
                            // gone.
                            return Err(HostError::failed(format!(
                                "{backup} has no copy on a target this pool can read, so there is \
                                 nothing to restore from. A backup that was never taken, or whose \
                                 target is not mounted here, is not an empty volume."
                            )));
                        };
                        let copy = Disk {
                            path: std::path::Path::new(&path),
                            format: self.format_of(backup, copies)?,
                        };
                        return self
                            .storage
                            .provision(volume, *gib, Origin::File(copy), encryption_key.as_deref())
                            .await;
                    }
                };
                self.storage
                    .provision(volume, *gib, origin, encryption_key.as_deref())
                    .await
            }
            VolumeAction::Grow { volume, to_gib } => self.storage.grow(volume, *to_gib).await,
            VolumeAction::Destroy { volume } => self.storage.destroy(volume).await,
        }
    }

    /// The pool's own object: capacity, what is used, and a heartbeat.
    ///
    /// `allocated_gib` is counted from the volumes this pool holds rather than
    /// tracked as a running total — the same reason quota is counted. A total
    /// that is incremented and decremented drifts; a count of what exists
    /// cannot.
    async fn pool_pass(
        &self,
        volumes: &crate::listed::Listed<Volume>,
        seen: &PoolState,
        pass: &mut Pass,
    ) {
        // Through the cell reader, not off a store handle. An agent talking to
        // the API has no store: this read came back "no such pool" from a
        // placeholder, the pass returned early, and the pool sat `unreported`
        // on the board while its agent logged that it was running.
        let stored = match self.cell.pool(&self.config.pool).await {
            Ok(Some(pool)) => pool,
            // A pool nobody registered is not this agent's to invent. Said out
            // loud, because it is also what a mis-typed `--pool` looks like and
            // silence sent somebody to read the agent's source.
            Ok(None) => {
                tracing::warn!(
                    pool = %self.config.pool,
                    "this cell has no pool by that name, so there is nothing to report on"
                );
                return;
            }
            Err(e) => {
                tracing::error!(error = %e, "could not read this pool's own object");
                pass.failures += 1;
                return;
            }
        };

        let counted: u64 = volumes
            .iter()
            .filter(|v| v.spec.pool == self.config.pool && !v.meta.is_deleting())
            .map(|v| v.spec.size_gib)
            .sum();
        // A volume that is there and cannot be read takes its room all the
        // same, and leaving it out promises that room to somebody else.
        let allocated = if volumes.is_whole() {
            counted
        } else {
            counted.max(stored.status.allocated_gib)
        };

        let mut next: Pool = stored.clone();
        next.status.observed_generation = stored.meta.generation;
        next.status.backend = seen.backend.clone();
        next.status.capacity_gib = seen.capacity_gib;
        next.status.allocated_gib = allocated;
        next.status.agent_version = self.config.agent_version.clone();
        next.status.last_heartbeat = Timestamp::now();
        if let Some(root) = self.storage.directory_root() {
            set_condition(
                &mut next.status.conditions,
                Condition::new(
                    "Located",
                    ConditionStatus::True,
                    "PathIs",
                    &root.to_string_lossy(),
                    stored.meta.generation,
                ),
            );
        } else {
            // A backend change must not retain a previous directory's identity.
            next.status
                .conditions
                .retain(|condition| condition.kind != "Located");
        }
        let expected = expected_backend(stored.spec.backend);
        let mismatch = expected.filter(|expected| *expected != seen.backend);
        set_condition(
            &mut next.status.conditions,
            if let Some(expected) = mismatch {
                Condition::new(
                    "Ready",
                    ConditionStatus::False,
                    "BackendMismatch",
                    &format!(
                        "this pool asks for {expected}, but its agent is serving {}",
                        seen.backend
                    ),
                    stored.meta.generation,
                )
            } else {
                Condition::new(
                    "Ready",
                    ConditionStatus::True,
                    "Ready",
                    "the pool agent is running and answering",
                    stored.meta.generation,
                )
            },
        );
        reporting::report(
            &self.pools,
            self.sink.as_ref(),
            &stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    async fn backend_mismatch(&self, stored: &Pool, expected: &str, actual: &str, pass: &mut Pass) {
        let mut next = stored.clone();
        next.status.observed_generation = stored.meta.generation;
        next.status.backend = actual.to_string();
        next.status.agent_version = self.config.agent_version.clone();
        next.status.last_heartbeat = Timestamp::now();
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::False,
                "BackendMismatch",
                &format!("this pool asks for {expected}, but its agent is serving {actual}"),
                stored.meta.generation,
            ),
        );
        reporting::report(
            &self.pools,
            self.sink.as_ref(),
            stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }

    /// Say on the pool that its backend could not be read.
    ///
    /// Deliberately does **not** touch capacity or what is allocated: those are
    /// the last numbers anybody read off a working cluster, and replacing them
    /// with zeroes would tell the scheduler this pool is full — turning "we
    /// cannot see it" into "it has no room", which is a different and much
    /// worse claim. They stay, stale, next to a condition saying they are.
    async fn unreachable(&self, why: &str, pass: &mut Pass) {
        // Through the cell reader, for the same reason `pool_pass` reads that
        // way: an agent with no store of its own would otherwise report nothing
        // at exactly the moment it has something to report.
        let stored = match self.cell.pool(&self.config.pool).await {
            Ok(Some(stored)) => stored,
            // A pool nobody registered is not this agent's to invent — the same
            // rule `pool_pass` holds to. There is nowhere to say this, and
            // saying it in a place of our own choosing would be worse.
            Ok(None) => return,
            Err(e) => {
                tracing::error!(error = %e, "could not read this pool's own object, so its state is said nowhere else");
                pass.failures += 1;
                return;
            }
        };
        let mut next: Pool = stored.clone();
        next.status.observed_generation = stored.meta.generation;
        next.status.agent_version = self.config.agent_version.clone();
        // The heartbeat still moves: the *agent* is alive and answering, and it
        // is the agent that would otherwise look dead. What is unreachable is
        // the storage behind it, and the condition is where that is said.
        next.status.last_heartbeat = Timestamp::now();
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::False,
                "BackendUnreachable",
                &format!(
                    "the pool agent is running but could not read its backend, so nothing \
                     here is being provisioned: {why}"
                ),
                stored.meta.generation,
            ),
        );
        reporting::report(
            &self.pools,
            self.sink.as_ref(),
            &stored,
            next,
            &self.writer,
            pass,
        )
        .await;
    }
}

fn expected_backend(backend: PoolBackend) -> Option<&'static str> {
    match backend {
        PoolBackend::External => None,
        PoolBackend::Ceph => Some("ceph"),
        PoolBackend::Directory => Some("directory"),
        PoolBackend::Lvm => Some("lvm"),
    }
}

/// Whether there is nothing left to do for a backup.
///
/// A copy that exists is never made again, because a copy made later is of a
/// different moment under a name somebody trusts. One that has a digest was
/// finished, whatever else its record says. And once a copy was let go of, the
/// file of that name may be another backup's.
fn is_settled(backup: &velstra_cloud_model::resources::Backup) -> bool {
    match backup.meta.is_deleting() {
        true => !holds_its_name(backup, &backup.status.conditions),
        false => backup.status.taken || backup.status.digest.is_some(),
    }
}

/// Whether this pool still holds any of a volume that is being deleted.
///
/// The same shape the node agent uses for its own finalizer, and for the same
/// reason: an agent may not write `meta`, so it states the fact and a controller
/// acts on it.
fn release_condition(gone: bool, deleting: bool, at_generation: u64) -> Condition {
    if !deleting {
        return Condition::new(
            "Released",
            ConditionStatus::False,
            "InUse",
            "",
            at_generation,
        );
    }
    if gone {
        Condition::new(
            "Released",
            ConditionStatus::True,
            "Released",
            "the pool holds nothing of it; the finalizer may go",
            at_generation,
        )
    } else {
        Condition::new(
            "Released",
            ConditionStatus::False,
            "Destroying",
            "the backing store is still here",
            at_generation,
        )
    }
}

/// The finalizer every volume in a pool carries. Placed by the volume
/// controller; dropped by it once this agent reports `Released`.
pub const RELEASE: &str = POOL_RELEASE_FINALIZER;

// ---- the fake ------------------------------------------------------------

/// An in-process pool. Cloning shares the storage.
#[derive(Clone, Default)]
pub struct FakePool {
    inner: Arc<std::sync::Mutex<FakeInner>>,
    #[cfg(test)]
    copy_gate: Arc<std::sync::Mutex<Option<CopyGate>>>,
}

#[cfg(test)]
#[derive(Clone)]
struct CopyGate {
    started: Arc<std::sync::atomic::AtomicUsize>,
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct FakeInner {
    volumes: BTreeMap<String, u64>,
    capacity_gib: u64,
    faults: BTreeMap<String, String>,
    /// Volumes whose image is on its way.
    waiting: std::collections::BTreeSet<String>,
    /// What each volume was cloned from, so a test can prove a bootable volume
    /// was never briefly blank.
    from_image: BTreeMap<String, String>,
    /// Where the source of each of those was allowed to be, if it is a file.
    image_roots: BTreeMap<String, Vec<std::path::PathBuf>>,
    /// The same, for volumes made from a snapshot.
    from_snapshot: BTreeMap<String, String>,
    /// And for volumes restored from a file on a target.
    from_file: BTreeMap<String, String>,
    /// Every copy this fake holds.
    snapshots: BTreeMap<String, SnapshotInPool>,
    encrypted: BTreeMap<String, String>,
    preparing: BTreeMap<String, u8>,
    /// Every copy that has left this pool, by the path it was written to. A
    /// test asks this the way an operator would ask a target: is it there, and
    /// what is it a copy of.
    copied_out: BTreeMap<String, (String, u64)>,
}

impl FakePool {
    pub fn new(capacity_gib: u64) -> Self {
        let me = Self::default();
        me.inner.lock().unwrap().capacity_gib = capacity_gib;
        me
    }

    /// What a volume was restored from, if it was.
    pub fn restored_from(&self, volume: &str) -> Option<String> {
        self.inner.lock().unwrap().from_file.get(volume).cloned()
    }

    /// What was written out to `path`, if anything: the volume it came from
    /// and how large that volume was.
    pub fn copied_out(&self, path: &str) -> Option<(String, u64)> {
        self.inner.lock().unwrap().copied_out.get(path).cloned()
    }

    /// Make one operation fail. `what` is `provision`, `grow`, `destroy` or
    /// `observe`; `target` is the volume name, or empty for `observe`.
    pub fn fail(&self, what: &str, target: &str, why: &str) {
        self.inner
            .lock()
            .unwrap()
            .faults
            .insert(format!("{what}:{target}"), why.to_string());
    }

    pub fn heal(&self, what: &str, target: &str) {
        self.inner
            .lock()
            .unwrap()
            .faults
            .remove(&format!("{what}:{target}"));
    }

    /// Whether the image of this volume is still on its way.
    pub fn image_is_slow(&self, volume: &str, is_slow: bool) {
        let waiting = &mut self.inner.lock().unwrap().waiting;
        match is_slow {
            true => waiting.insert(volume.to_string()),
            false => waiting.remove(volume),
        };
    }

    /// Say that this volume's space is being cleared, or that it no longer is.
    pub fn prepare(&self, volume: &str, percent: Option<u8>) {
        let mut inner = self.inner.lock().unwrap();
        match percent {
            Some(percent) => inner.preparing.insert(volume.to_string(), percent),
            None => inner.preparing.remove(volume),
        };
    }

    pub fn has(&self, volume: &str) -> bool {
        self.inner.lock().unwrap().volumes.contains_key(volume)
    }

    pub fn size_of(&self, volume: &str) -> Option<u64> {
        self.inner.lock().unwrap().volumes.get(volume).copied()
    }

    pub fn cloned_from(&self, volume: &str) -> Option<String> {
        self.inner.lock().unwrap().from_image.get(volume).cloned()
    }

    pub fn is_encrypted(&self, volume: &str) -> bool {
        self.inner.lock().unwrap().encrypted.contains_key(volume)
    }

    /// Delete a volume behind the platform's back, the way a person with a
    /// shell does.
    pub fn vanish(&self, volume: &str) {
        self.inner.lock().unwrap().volumes.remove(volume);
    }

    /// The same for a copy — which is the more interesting case, because the
    /// model refuses to take it again.
    pub fn vanish_snapshot(&self, snapshot: &str) {
        self.inner.lock().unwrap().snapshots.remove(snapshot);
    }

    pub fn has_snapshot(&self, snapshot: &str) -> bool {
        self.inner.lock().unwrap().snapshots.contains_key(snapshot)
    }

    /// The volume a copy was taken from, so a test can prove it was taken from
    /// the right one.
    pub fn snapshot_of(&self, snapshot: &str) -> Option<SnapshotInPool> {
        self.inner.lock().unwrap().snapshots.get(snapshot).cloned()
    }

    fn fault(&self, what: &str, target: &str) -> Result<()> {
        let inner = self.inner.lock().unwrap();
        for key in [format!("{what}:{target}"), format!("{what}:")] {
            if let Some(why) = inner.faults.get(&key) {
                return Err(HostError::failed(why));
            }
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Storage for FakePool {
    async fn at(&self, volume: &str) -> Option<String> {
        Some(format!("/fake/{}", crate::hostfs::slug(volume)))
    }

    async fn observe(&self) -> Result<PoolState> {
        self.fault("observe", "")?;
        let inner = self.inner.lock().unwrap();
        Ok(PoolState {
            volumes: inner.volumes.clone(),
            capacity_gib: inner.capacity_gib,
            backend: "fake".to_string(),
            snapshots: inner.snapshots.clone(),
            preparing: inner.preparing.clone(),
        })
    }

    async fn provision(
        &self,
        volume: &str,
        gib: u64,
        source: Origin<'_>,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        self.fault("provision", volume)?;
        let mut inner = self.inner.lock().unwrap();
        if inner.waiting.contains(volume) {
            return Err(HostError::Waiting("its image is on its way".into()));
        }
        // A volume made from a snapshot that this pool does not hold is not an
        // empty volume, it is a mistake — and a fake that quietly made one
        // anyway could not be used to prove the platform refuses it.
        if let Origin::Snapshot(snapshot) = source
            && !inner.snapshots.contains_key(snapshot)
        {
            return Err(HostError::failed(format!(
                "{snapshot} is not in this pool, so nothing can be copied from it"
            )));
        }
        // The same rule for a restore: a file that is not there is not an empty
        // volume. This is the fake's stand-in for the copy existing on the
        // target — nothing was written there, so what it knows is what it was
        // asked to write.
        if let Origin::File(copy) = source
            && !inner
                .copied_out
                .contains_key(&copy.path.display().to_string())
        {
            let path = copy.path.display();
            return Err(HostError::failed(format!(
                "{path} is not on this machine, so nothing can be restored from it"
            )));
        }
        inner.volumes.insert(volume.to_string(), gib);
        match source {
            Origin::Image { name, source, .. } => {
                inner
                    .from_image
                    .insert(volume.to_string(), name.to_string());
                let roots = source.map(|source| source.local_roots.to_vec());
                inner
                    .image_roots
                    .insert(volume.to_string(), roots.unwrap_or_default());
            }
            Origin::Snapshot(snapshot) => {
                inner
                    .from_snapshot
                    .insert(volume.to_string(), snapshot.to_string());
            }
            Origin::File(copy) => {
                inner
                    .from_file
                    .insert(volume.to_string(), copy.path.display().to_string());
            }
            Origin::Blank => {}
        }
        if let Some(key) = encryption_key {
            inner.encrypted.insert(volume.to_string(), key.to_string());
        }
        Ok(())
    }

    async fn grow(&self, volume: &str, to_gib: u64) -> Result<()> {
        self.fault("grow", volume)?;
        let mut inner = self.inner.lock().unwrap();
        if let Some(size) = inner.volumes.get_mut(volume) {
            // Even the fake refuses to shrink: a fake that would do the thing
            // the platform forbids cannot be used to prove the platform does not
            // ask for it.
            if to_gib >= *size {
                *size = to_gib;
            }
        }
        Ok(())
    }

    async fn clear_unfinished(&self, volume: &str) -> Result<()> {
        self.fault("clear_unfinished", volume)?;
        self.inner.lock().unwrap().preparing.remove(volume);
        Ok(())
    }

    async fn destroy(&self, volume: &str) -> Result<()> {
        self.fault("destroy", volume)?;
        self.inner.lock().unwrap().volumes.remove(volume);
        Ok(())
    }

    async fn take_snapshot(&self, snapshot: &str, volume: &str) -> Result<()> {
        self.fault("take_snapshot", snapshot)?;
        let mut inner = self.inner.lock().unwrap();
        // A copy of nothing is not an empty copy, it is a mistake — and a fake
        // that made one anyway could not be used to prove the platform refuses
        // it. Same shape as provisioning from a snapshot that is not here.
        let Some(gib) = inner.volumes.get(volume).copied() else {
            return Err(HostError::failed(format!(
                "{volume} is not in this pool, so there is nothing to copy"
            )));
        };
        inner.snapshots.insert(
            snapshot.to_string(),
            SnapshotInPool {
                volume: volume.to_string(),
                gib,
            },
        );
        Ok(())
    }

    async fn destroy_snapshot(&self, snapshot: &str) -> Result<()> {
        self.fault("destroy_snapshot", snapshot)?;
        self.inner.lock().unwrap().snapshots.remove(snapshot);
        Ok(())
    }

    async fn copy_out(&self, volume: &str, path: &str) -> Result<u64> {
        self.fault("copy_out", volume)?;
        let mut inner = self.inner.lock().unwrap();
        // A copy of nothing is a mistake, not an empty copy — the same rule
        // `take_snapshot` holds to, and for the same reason: a fake that made
        // one anyway could not be used to prove the platform refuses it.
        let Some(gib) = inner.volumes.get(volume).copied() else {
            return Err(HostError::failed(format!(
                "{volume} is not in this pool, so there is nothing to copy out"
            )));
        };
        inner
            .copied_out
            .insert(path.to_string(), (volume.to_string(), gib));
        // Real bytes, small and deterministic.
        //
        // This used to write nothing and return a plausible number, which made
        // every reader of a copy untestable — including the one that reads a
        // copy back to check it, which is the entire point of having made one.
        // A fake that only records that a copy "happened" can prove the copy
        // was requested and nothing about the copy.
        //
        // Deterministic in the volume and its size so that a test can corrupt a
        // copy and know the difference is the corruption.
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                HostError::failed(format!("{} could not be made: {e}", parent.display()))
            })?;
        }
        let body = format!("velstra fake copy of {volume} at {gib} GiB\n");
        std::fs::write(path, &body)
            .map_err(|e| HostError::failed(format!("{path} could not be written: {e}")))?;
        // What the caller is told is what a real backend reports: the size of
        // the source, not of whatever this fake happened to put on disk. A
        // target's free space is computed from the former.
        Ok(gib * 1024 * 1024 * 1024)
    }

    /// From a snapshot, which is what a backup copies. The bytes are those of
    /// the volume the snapshot was taken from, so a test that corrupts a copy
    /// still knows what the difference is.
    async fn copy_out_snapshot(&self, snapshot: &str, path: &str) -> Result<u64> {
        #[cfg(test)]
        {
            let gate = self.copy_gate.lock().unwrap().clone();
            if let Some(gate) = gate {
                gate.started
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                gate.entered.notify_one();
                gate.release.notified().await;
            }
        }
        self.fault("copy_out", snapshot)?;
        let volume = {
            let inner = self.inner.lock().unwrap();
            let Some(taken) = inner.snapshots.get(snapshot) else {
                return Err(HostError::failed(format!(
                    "{snapshot} is not in this pool, so there is nothing to copy out"
                )));
            };
            taken.volume.clone()
        };
        self.copy_out(&volume, path).await
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, ResourceName},
        resources::Resource,
    };
    use velstra_cloud_store::MemoryStore;

    use super::*;

    const VOLUME: &str = "projects/p1/volumes/data-1";
    /// What a fixture backup target reports as free: far above the headroom.
    const AMPLE_GIB: u64 = 1000;

    #[tokio::test]
    async fn a_pool_fetches_and_verifies_an_uncached_image_before_using_it() {
        let root = std::env::temp_dir().join(format!(
            "velstra-pool-image-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let stored = digest.replace(':', "-");
        let source = root.join(&stored);
        std::fs::write(&source, b"abc").unwrap();
        let cache = root.join("cache");
        let url = format!("file://{}", source.display());
        let from = ImageSource {
            url: &url,
            size_bytes: 3,
            local_roots: std::slice::from_ref(&root),
            fetching: &Fetching::new(velstra_cloud_fetch::Fetcher::new(Vec::new()), 0),
        };
        let ask = || {
            image_on_disk(
                &cache,
                "images/test",
                Some(&stored),
                Some(digest),
                Some(from),
            )
        };
        // The pass goes on meanwhile, and is told when it is here.
        assert!(matches!(ask().await, Err(HostError::Waiting(_))));
        let ended = from.fetching.has_ended_one();
        let in_time = tokio::time::timeout(Duration::from_secs(20), ended).await;
        in_time.expect("it ends");
        let result = ask().await.unwrap();
        assert_eq!(std::fs::read(&result).unwrap(), b"abc");
        std::fs::remove_file(source).unwrap();
        assert_eq!(ask().await.unwrap(), result);
        std::fs::remove_dir_all(root).unwrap();
    }

    struct Cell {
        volumes: TypedStore<VolumeSpec, VolumeStatus>,
        snapshots: TypedStore<SnapshotSpec, SnapshotStatus>,
        pools: TypedStore<PoolSpec, PoolStatus>,
        backups: TypedStore<
            velstra_cloud_model::backup::BackupSpec,
            velstra_cloud_model::backup::BackupStatus,
        >,
        targets: TypedStore<
            velstra_cloud_model::backup::BackupTargetSpec,
            velstra_cloud_model::backup::BackupTargetStatus,
        >,
        fake: FakePool,
        /// Unique per cell, so two tests running side by side do not share a
        /// backup target directory.
        ///
        /// It used to be keyed on the process id alone, which was fine only
        /// because the fake pool wrote no bytes: every test used the target id
        /// "archive" and the backup id "b1", so they all pointed at one path
        /// that never had anything in it. The moment `copy_out` became honest,
        /// tests that passed alone started failing together — and would have
        /// gone on doing it intermittently, which is the worst way to find out.
        tag: u64,
        /// The store behind every handle above, so a test can build a second
        /// agent that reaches it from somewhere else.
        store: Arc<dyn Store>,
    }

    /// One status write, into whichever collection it is for.
    async fn write_one<S, T>(
        store: &Arc<dyn Store>,
        kind: &'static str,
        object: &serde_json::Value,
        writer: &velstra_cloud_model::access::Writer,
    ) -> crate::sink::SinkOutcome
    where
        S: serde::Serialize
            + serde::de::DeserializeOwned
            + PartialEq
            + Clone
            + velstra_cloud_model::resources::Assigned
            + Send
            + Sync,
        T: serde::Serialize
            + serde::de::DeserializeOwned
            + PartialEq
            + Clone
            + velstra_cloud_model::resources::Observed
            + Send
            + Sync,
    {
        // The name is segments in the model and one string on the wire, which is
        // the same conversion the real sink runs before it builds a URL.
        let name = velstra_cloud_wire::to_wire(object.clone())["meta"]["name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let typed: TypedStore<S, T> = TypedStore::new(store.clone(), "cell-1", kind);
        let Ok(Some(stored)) = typed.get(&name).await else {
            return crate::sink::SinkOutcome::Failed(format!("no {name} here"));
        };
        let mut next = stored.clone();
        let Ok(status) = serde_json::from_value(object["status"].clone()) else {
            return crate::sink::SinkOutcome::Failed(format!(
                "{name} reported a status this could not read"
            ));
        };
        next.status = status;
        match typed.update(&next, writer).await {
            Ok(_) => crate::sink::SinkOutcome::Wrote,
            Err(e) => crate::sink::SinkOutcome::Failed(e.to_string()),
        }
    }

    /// A sink that writes into a store other than the agent's own.
    ///
    /// The shape `--api` mode really has: the agent's own store handle is a
    /// placeholder — a machine talking to the API has no etcd — and both the
    /// read and the write go somewhere else. Without a test in that shape, every
    /// pool test passes against an agent whose store *is* the cell, which is the
    /// one arrangement the defect could not happen in.
    struct Elsewhere(Arc<dyn Store>);

    #[async_trait::async_trait]
    impl crate::sink::StatusSink for Elsewhere {
        async fn write_status(
            &self,
            kind: &str,
            object: &serde_json::Value,
            writer: &velstra_cloud_model::access::Writer,
        ) -> crate::sink::SinkOutcome {
            // Every kind this agent reports on, because the real sink is the
            // API and it takes them all. One that knew only pools would let a
            // test pass while the write it did not know about went nowhere.
            use velstra_cloud_model::{backup as bk, resources as rs};
            // `&'static str` because that is what a collection name is here;
            // the sink is handed one of a fixed set.
            let kind: &'static str = match kind {
                "pools" => "pools",
                "volumes" => "volumes",
                "snapshots" => "snapshots",
                "backups" => "backups",
                "backup-targets" => "backup-targets",
                other => {
                    return crate::sink::SinkOutcome::Failed(format!(
                        "nothing here reports on {other}"
                    ));
                }
            };
            match kind {
                "pools" => {
                    write_one::<rs::PoolSpec, rs::PoolStatus>(&self.0, kind, object, writer).await
                }
                "volumes" => {
                    write_one::<rs::VolumeSpec, rs::VolumeStatus>(&self.0, kind, object, writer)
                        .await
                }
                "snapshots" => {
                    write_one::<rs::SnapshotSpec, rs::SnapshotStatus>(&self.0, kind, object, writer)
                        .await
                }
                "backups" => {
                    write_one::<bk::BackupSpec, bk::BackupStatus>(&self.0, kind, object, writer)
                        .await
                }
                "backup-targets" => {
                    write_one::<bk::BackupTargetSpec, bk::BackupTargetStatus>(
                        &self.0, kind, object, writer,
                    )
                    .await
                }
                other => {
                    crate::sink::SinkOutcome::Failed(format!("nothing here reports on {other}"))
                }
            }
        }
        fn describe(&self) -> String {
            "a store that is not this agent's".to_string()
        }
    }

    fn cell(pool: &str) -> (Cell, PoolAgent) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let fake = FakePool::new(1000);
        let cell = Cell {
            tag: NEXT.fetch_add(1, Ordering::Relaxed),
            store: store.clone(),
            volumes: TypedStore::new(store.clone(), "cell-1", "volumes"),
            snapshots: TypedStore::new(store.clone(), "cell-1", "snapshots"),
            pools: TypedStore::new(store.clone(), "cell-1", "pools"),
            backups: TypedStore::new(store.clone(), "cell-1", "backups"),
            targets: TypedStore::new(store.clone(), "cell-1", "backup-targets"),
            fake: fake.clone(),
        };
        // Every fixture target has ample room, whatever the disk under
        // `$TMPDIR` has left. The one test about a full target says so itself.
        let agent = PoolAgent::new(store, PoolConfig::new(pool, "eu", "cell-1"), Arc::new(fake))
            .measuring_free_space_with(|_| AMPLE_GIB);
        (cell, agent)
    }

    impl Cell {
        async fn volume(&self, pool: &str, gib: u64) -> Volume {
            let mut v: Volume = Resource::new(
                Meta::new(
                    ResourceName::parse(VOLUME).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                VolumeSpec {
                    source_backup: None,
                    size_gib: gib,
                    pool: pool.to_string(),
                    encryption_key: None,
                    source_image: None,
                    source_snapshot: None,
                    limits: Default::default(),
                },
                VolumeStatus::default(),
            );
            v.meta.finalizers = vec![POOL_RELEASE_FINALIZER.to_string()];
            self.volumes
                .create(&v, &velstra_cloud_model::access::Writer::controller("pool"))
                .await
                .unwrap();
            self.reload().await
        }

        /// A place copies are kept, as an operator declares one.
        ///
        /// A real directory when it is meant to be usable, because the agent
        /// now *looks*: it writes a probe file and removes it, which is the
        /// only way to tell a writable directory from an empty mountpoint on
        /// the root disk. A fixture that only set `writable: true` in the
        /// status would be testing a field the agent overwrites.
        async fn target(&self, id: &str, accepting: bool, writable: bool) {
            let t: velstra_cloud_model::resources::BackupTarget = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("backup-targets/{id}")).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                velstra_cloud_model::backup::BackupTargetSpec {
                    kind: velstra_cloud_model::backup::TargetKind::Directory,
                    path: self.target_dir(id, writable),
                    accepting,
                    // Named by the operator, as the model requires: a target
                    // assigned to nobody is one no agent may report on.
                    agent: "nvme".into(),
                    verify_every_hours: 0,
                },
                velstra_cloud_model::backup::BackupTargetStatus::default(),
            );
            self.targets
                .create(&t, &velstra_cloud_model::access::Writer::controller("pool"))
                .await
                .unwrap();
        }

        /// A copy somebody asked for, as the API stores it.
        async fn backup(
            &self,
            id: &str,
            pool: &str,
            target: &str,
        ) -> velstra_cloud_model::resources::Backup {
            let mut b: velstra_cloud_model::resources::Backup = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("projects/p1/backups/{id}")).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                velstra_cloud_model::backup::BackupSpec {
                    volume: VOLUME.to_string(),
                    target: format!("backup-targets/{target}"),
                    pool: pool.to_string(),
                    schedule: None,
                    schedule_uid: None,
                },
                Default::default(),
            );
            b.meta.finalizers = vec![POOL_RELEASE_FINALIZER.to_string()];
            self.backups
                .create(&b, &velstra_cloud_model::access::Writer::controller("pool"))
                .await
                .unwrap();
            self.reload_backup(id).await
        }

        /// Where a target points. Real and made when it is meant to be
        /// usable; a path that is not there when it is not.
        fn target_dir(&self, id: &str, usable: bool) -> String {
            let dir = std::env::temp_dir().join(format!(
                "velstra-target-{}-{}-{id}",
                std::process::id(),
                self.tag
            ));
            if usable {
                std::fs::create_dir_all(&dir).unwrap();
            } else {
                let _ = std::fs::remove_dir_all(&dir);
            }
            dir.to_string_lossy().to_string()
        }

        async fn reload_target(&self, id: &str) -> velstra_cloud_model::resources::BackupTarget {
            self.targets
                .get(&format!("backup-targets/{id}"))
                .await
                .unwrap()
                .unwrap()
        }

        /// Ask for a backup to go, the way the API does: a deletion stamp and
        /// the finalizer still on it.
        async fn delete_backup(&self, id: &str) {
            let mut b = self.reload_backup(id).await;
            b.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
            self.backups
                .update(&b, &velstra_cloud_model::access::Writer::controller("pool"))
                .await
                .unwrap();
        }

        async fn reload_backup(&self, id: &str) -> velstra_cloud_model::resources::Backup {
            self.backups
                .get(&format!("projects/p1/backups/{id}"))
                .await
                .unwrap()
                .unwrap()
        }

        /// A writable, accepting target that reads its copies back.
        async fn target_verifying(&self, id: &str, hours: u32) {
            self.target(id, true, true).await;
            self.set_verify(id, hours).await;
        }

        /// Change how often this target verifies, as an operator would.
        async fn set_verify(&self, id: &str, hours: u32) {
            let name = format!("backup-targets/{id}");
            let mut t = self.targets.get(&name).await.unwrap().unwrap();
            // Setting it to what it already is is not an edit, and the store
            // says so (`GenerationWithoutChange`). Worth keeping rather than
            // working around: a generation that moved without a spec changing
            // is how a controller convinces itself it has work to do.
            if t.spec.verify_every_hours == hours {
                return;
            }
            t.spec.verify_every_hours = hours;
            t.meta.generation += 1;
            self.targets
                .update(&t, &velstra_cloud_model::access::Writer::controller("pool"))
                .await
                .unwrap();
        }

        /// Age a finished copy, so its proof is stale enough to be due.
        ///
        /// The clock is moved rather than the test waiting: verification is
        /// deliberately not something that happens the moment a copy lands, so
        /// there is no way to observe it without time having passed.
        async fn backdate_backup(&self, id: &str, by_ms: u64) {
            let mut b = self.reload_backup(id).await;
            if let Some(at) = b.status.taken_at {
                b.status.taken_at = Some(Timestamp(at.0.saturating_sub(by_ms)));
            }
            if let Some(at) = b.status.verified_at {
                b.status.verified_at = Some(Timestamp(at.0.saturating_sub(by_ms)));
            }
            self.backups
                .update(&b, &velstra_cloud_model::access::Writer::agent("nvme"))
                .await
                .unwrap();
        }

        /// A copy as it would look if it had been made before digests existed.
        async fn forget_digest(&self, id: &str) {
            let mut b = self.reload_backup(id).await;
            b.status.digest = None;
            self.backups
                .update(&b, &velstra_cloud_model::access::Writer::agent("nvme"))
                .await
                .unwrap();
        }

        async fn register_pool(&self, id: &str) {
            let p: Pool = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("pools/{id}")).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                PoolSpec {
                    scope: Default::default(),
                    backend: Default::default(),
                    backend_target: String::new(),
                    thin_pool: String::new(),
                    accepting: true,
                    node: String::new(),
                    labels: vec![],
                    projects: vec![],
                    volume_ceiling: Default::default(),
                },
                PoolStatus::default(),
            );
            self.pools
                .create(&p, &velstra_cloud_model::access::Writer::controller("pool"))
                .await
                .unwrap();
        }

        async fn reload_pool(&self, id: &str) -> Pool {
            self.pools
                .get(&format!("pools/{id}"))
                .await
                .unwrap()
                .unwrap()
        }

        async fn reload(&self) -> Volume {
            self.volumes.get(VOLUME).await.unwrap().unwrap()
        }

        async fn reload_named(&self, id: &str) -> Volume {
            self.volumes
                .get(&format!("projects/p1/volumes/{id}"))
                .await
                .unwrap()
                .unwrap()
        }

        /// A volume asked to be a restore of a copy.
        async fn restored(&self, id: &str, pool: &str, backup: &str) -> Volume {
            let mut v: Volume = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("projects/p1/volumes/{id}")).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                VolumeSpec {
                    source_backup: Some(backup.to_string()),
                    size_gib: 40,
                    pool: pool.to_string(),
                    encryption_key: None,
                    source_image: None,
                    source_snapshot: None,
                    limits: Default::default(),
                },
                VolumeStatus::default(),
            );
            v.meta.finalizers = vec![POOL_RELEASE_FINALIZER.to_string()];
            self.volumes
                .create(&v, &velstra_cloud_model::access::Writer::controller("pool"))
                .await
                .unwrap();
            self.reload_named(id).await
        }

        async fn snapshot(&self, id: &str, pool: &str) -> Snapshot {
            // Under the volume, because a snapshot's source is in its identity
            // rather than in a field — `source_volume` reads the parent.
            let mut s: Snapshot = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("{VOLUME}/snapshots/{id}")).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                SnapshotSpec {
                    pool: pool.to_string(),
                    schedule_uid: None,
                },
                SnapshotStatus::default(),
            );
            s.meta.finalizers = vec![POOL_RELEASE_FINALIZER.to_string()];
            self.snapshots
                .create(&s, &velstra_cloud_model::access::Writer::controller("pool"))
                .await
                .unwrap();
            self.reload_snapshot(id).await
        }

        async fn reload_snapshot(&self, id: &str) -> Snapshot {
            self.snapshots
                .get(&format!("{VOLUME}/snapshots/{id}"))
                .await
                .unwrap()
                .unwrap()
        }
    }

    #[tokio::test]
    async fn new_volume_is_claimed_and_provisioned_without_waiting_for_resync() {
        let (cell, mut agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        agent.config.resync = Duration::from_secs(3600);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            agent
                .run(async {
                    let _ = stopped.await;
                })
                .await;
        });
        // Let the initial empty sweep finish before creating work.
        tokio::time::sleep(Duration::from_millis(50)).await;
        cell.volume("pool-a", 1).await;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !cell.reload().await.status.provisioned {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("volume waited for the hourly reconciliation timer");
        let _ = stop.send(());
        task.await.unwrap();
        assert!(cell.fake.has(VOLUME));
    }

    #[tokio::test]
    async fn a_volume_that_nothing_provisioned_is_provisioned_and_reported() {
        // The gap this whole file closes: before it, `data-1` sat at generation
        // 1 with observed 0 and no conditions, because the access rule refused
        // every writer there could be.
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;

        // First pass claims — and touches nothing on the backend, because a
        // volume whose ownership is unsettled must not be created twice.
        agent.resync().await;
        assert_eq!(cell.reload().await.status.pool.as_deref(), Some("pool-a"));
        assert!(
            !cell.fake.has(VOLUME),
            "the pool acted before it owned the object"
        );

        agent.resync().await;
        assert!(cell.fake.has(VOLUME));
        let v = cell.reload().await;
        assert!(v.status.provisioned);
        assert_eq!(v.status.actual_size_gib, 100);
        assert!(
            v.converged(),
            "the volume never caught up with its own spec"
        );

        // Settled: nothing happens to the volume on a further pass.
        //
        // Asserted on the volume rather than on the pass's write count, because
        // the pool's own object carries a heartbeat and that is *supposed* to be
        // written every time. Counting all writes made this test pass only when
        // two resyncs happened to land in the same millisecond — green on an
        // idle machine, red under load, and about the clock either way.
        let before = cell.reload().await;
        let quiet = agent.resync().await;
        let after = cell.reload().await;
        assert_eq!(quiet.actions, 0, "a settled volume was acted on again");
        assert_eq!(
            before.meta.revision, after.meta.revision,
            "a settled volume was written to again"
        );
    }

    #[tokio::test]
    async fn a_volume_belonging_to_another_pool_is_not_touched() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-b", 100).await;

        let pass = agent.resync().await;
        assert_eq!(pass.actions, 0);
        assert!(!cell.fake.has(VOLUME));
        assert_eq!(cell.reload().await.status.pool, None);
    }

    #[tokio::test]
    async fn a_volume_is_grown_and_never_shrunk() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;
        assert_eq!(cell.fake.size_of(VOLUME), Some(100));

        let mut bigger = cell.reload().await;
        bigger.spec.size_gib = 200;
        bigger.meta.generation += 1;
        cell.volumes
            .update(&bigger, &Writer::controller("test"))
            .await
            .unwrap();
        agent.resync().await;
        assert_eq!(cell.fake.size_of(VOLUME), Some(200));

        // Now ask for less. Nothing happens to the bytes, and the object says
        // why rather than sitting there looking converged.
        let mut smaller = cell.reload().await;
        smaller.spec.size_gib = 50;
        smaller.meta.generation += 1;
        cell.volumes
            .update(&smaller, &Writer::controller("test"))
            .await
            .unwrap();
        agent.resync().await;

        assert_eq!(cell.fake.size_of(VOLUME), Some(200), "data was destroyed");
        let v = cell.reload().await;
        let ready = v
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Ready")
            .expect("it says something about itself");
        assert_eq!(ready.reason, "WillNotShrink");
        assert!(ready.message.contains("copy"), "{}", ready.message);
    }

    #[tokio::test]
    async fn the_bytes_go_before_the_object_does() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;
        assert!(cell.fake.has(VOLUME));

        let mut going = cell.reload().await;
        going.meta.deleted_at = Some(Timestamp::now());
        cell.volumes
            .update(&going, &Writer::controller("test"))
            .await
            .unwrap();

        agent.resync().await;
        assert!(!cell.fake.has(VOLUME), "the storage outlived the delete");

        // The pool does not drop the finalizer itself — it may not write `meta`
        // — so what it owes is the fact a controller acts on, and it owes it
        // only once the bytes are observably gone.
        let mid = cell.reload().await;
        let said = mid
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Released")
            .expect("it says whether it has let go");
        assert_eq!(said.status, ConditionStatus::True, "{}", said.message);
    }

    #[tokio::test]
    async fn a_volume_whose_bytes_would_not_go_is_not_reported_as_released() {
        // The failure this prevents: the object disappears, the finalizer with
        // it, and the pool is left holding gigabytes nobody is billed for and
        // nobody can find.
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;

        cell.fake.fail("destroy", VOLUME, "the array is busy");
        let mut going = cell.reload().await;
        going.meta.deleted_at = Some(Timestamp::now());
        cell.volumes
            .update(&going, &Writer::controller("test"))
            .await
            .unwrap();

        agent.resync().await;
        assert!(cell.fake.has(VOLUME));
        let still = cell
            .reload()
            .await
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Released")
            .cloned()
            .expect("it says whether it has let go");
        assert_eq!(still.status, ConditionStatus::False);
        assert_eq!(still.reason, "Destroying");
    }

    /// Waiting for an image is no failure, and says so once.
    #[tokio::test]
    async fn a_volume_waits_for_an_image_that_is_on_its_way() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        cell.fake.image_is_slow(VOLUME, true);
        agent.resync().await;
        let pass = agent.resync().await;
        assert_eq!(pass.failures, 0, "{pass:?}");
        let waits = cell.reload().await;
        assert!(!waits.status.provisioned);
        let conditions = &waits.status.conditions;
        let ready = conditions.iter().find(|c| c.kind == "Ready").unwrap();
        assert_eq!(ready.status, ConditionStatus::Unknown);
        assert_eq!(ready.reason, "FetchingImage");
        agent.resync().await;
        assert_eq!(cell.reload().await.meta.revision, waits.meta.revision);

        cell.fake.image_is_slow(VOLUME, false);
        agent.resync().await;
        assert!(cell.reload().await.status.provisioned);
    }

    #[tokio::test]
    async fn a_volume_that_left_something_behind_is_not_reported_as_released() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        cell.fake.fail("provision", VOLUME, "the array is busy");
        agent.resync().await;
        agent.resync().await;
        let mut going = cell.reload().await;
        going.meta.deleted_at = Some(Timestamp::now());
        cell.volumes
            .update(&going, &Writer::controller("test"))
            .await
            .unwrap();

        let say = async |kind: &str| {
            let volume = cell.reload().await;
            let said = volume.status.conditions.iter().find(|c| c.kind == kind);
            said.cloned().expect("it says so")
        };
        let why = "nobody can say whose it is";
        cell.fake.fail("clear_unfinished", VOLUME, why);
        agent.resync().await;
        assert_eq!(say("Released").await.status, ConditionStatus::False);
        assert!(say("Ready").await.message.contains(why));

        cell.fake.heal("clear_unfinished", VOLUME);
        agent.resync().await;
        assert_eq!(say("Released").await.status, ConditionStatus::True);
    }

    #[tokio::test]
    async fn a_volume_whose_space_is_being_cleared_says_so_and_is_left_alone() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        cell.fake.prepare(VOLUME, Some(40));
        agent.resync().await;
        agent.resync().await;
        assert!(!cell.fake.has(VOLUME), "it was made twice");
        let volume = cell.reload().await;
        assert!(!volume.status.provisioned && volume.status.at.is_none());
        let ready = volume.status.conditions.iter().find(|c| c.kind == "Ready");
        let ready = ready.unwrap();
        assert_eq!(ready.reason, "Preparing");
        assert!(ready.message.contains("40 %"), "{}", ready.message);

        cell.fake.prepare(VOLUME, None);
        agent.resync().await;
        assert!(cell.reload().await.status.provisioned);
    }

    #[tokio::test]
    async fn a_backend_that_fails_says_so_on_the_volume_and_keeps_trying() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        cell.fake
            .fail("provision", VOLUME, "the volume group is full");

        agent.resync().await;
        let pass = agent.resync().await;
        assert_eq!(pass.failures, 1);
        let v = cell.reload().await;
        assert!(!v.status.provisioned);
        let ready = v
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Ready")
            .unwrap();
        assert_eq!(ready.reason, "PoolFailed");
        assert!(
            ready.message.contains("volume group is full"),
            "the backend's own words are not on the object: {}",
            ready.message
        );

        // Nothing is stuck: the moment the backend works, the next pass closes
        // the gap without anybody clearing a state.
        cell.fake.heal("provision", VOLUME);
        agent.resync().await;
        assert!(cell.fake.has(VOLUME));
        assert!(cell.reload().await.status.provisioned);
    }

    #[tokio::test]
    async fn a_volume_deleted_behind_the_platforms_back_is_made_again() {
        // The reason `observe()` is re-read every pass instead of trusting
        // `status.provisioned`: believing the object here leaves a volume that
        // reads "ready" while every guest that opens it fails.
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;

        cell.fake.vanish(VOLUME);
        agent.resync().await;
        assert!(
            cell.fake.has(VOLUME),
            "the platform believed its own record"
        );
    }

    #[tokio::test]
    async fn the_pool_reports_what_it_holds_rather_than_counting_up() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;

        let pool = cell.pools.get("pools/pool-a").await.unwrap().unwrap();
        assert_eq!(pool.status.backend, "fake");
        assert_eq!(pool.status.capacity_gib, 1000);
        assert_eq!(pool.status.allocated_gib, 100);
        assert!(
            pool.status
                .conditions
                .iter()
                .any(|c| c.kind == "Ready" && c.status == ConditionStatus::True)
        );
    }

    #[tokio::test]
    async fn a_pool_agent_on_the_wrong_backend_writes_no_volume() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        let mut pool = cell.pools.get("pools/pool-a").await.unwrap().unwrap();
        pool.spec.backend = PoolBackend::Ceph;
        pool.meta.generation += 1;
        cell.pools
            .update(&pool, &Writer::controller("test"))
            .await
            .unwrap();
        cell.volume("pool-a", 100).await;

        agent.resync().await;

        assert!(
            !cell.fake.has(VOLUME),
            "the fake backend received a Ceph pool's volume"
        );
        let pool = cell.pools.get("pools/pool-a").await.unwrap().unwrap();
        let ready = pool
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Ready")
            .unwrap();
        assert_eq!(ready.status, ConditionStatus::False);
        assert_eq!(ready.reason, "BackendMismatch");
    }

    #[tokio::test]
    async fn a_pool_that_cannot_be_read_does_nothing_rather_than_guessing() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        cell.fake.fail("observe", "", "the array is not answering");

        let pass = agent.resync().await;
        assert_eq!(pass.failures, 1);
        assert_eq!(pass.actions, 0, "it acted on a picture it could not read");

        // Zero *actions* is the invariant; zero writes was the old one, and it
        // was wrong.
        //
        // The argument for silence was that "a pool reporting a heartbeat it
        // could not verify would look alive". True of a bare heartbeat — and it
        // assumed those were the only two options. They are not: the agent
        // reports the heartbeat *and* a false `Ready` naming the backend, which
        // says the one thing neither alternative could. Silence is
        // indistinguishable from a dead agent, and those are different problems
        // with different fixes; a bare heartbeat is a lie. This is neither.
        //
        // Safe to move the heartbeat because nothing consults a *pool's*:
        // fencing and recovery read a node's (`ha.rs`), and the only reader here
        // is a person, for whom "heard two seconds ago, and it says its backend
        // is unreachable" beats "not heard from in ten minutes".
        assert_eq!(
            pass.reports, 1,
            "an unreadable backend said nothing anywhere"
        );
        let pool = cell.reload_pool("pool-a").await;
        let ready = ready_condition(&pool.status.conditions);
        assert_eq!(ready.status, ConditionStatus::False, "{ready:?}");
        assert_eq!(ready.reason, "BackendUnreachable", "{ready:?}");
        assert!(
            ready.message.contains("the array is not answering"),
            "{ready:?}"
        );
        // And the volume was not touched: one backend being down is one fact,
        // written once, not onto every object that depends on it.
        let v = cell.reload().await;
        assert!(!v.status.provisioned);
    }
    // ---- copies ----------------------------------------------------------
    //
    // `reconcile_snapshot`, `snapshot_condition` and `source_volume` were
    // written, reasoned about at length and fully tested in the model — and had
    // no caller anywhere. A Snapshot could be created through the API and
    // nothing on any machine would ever make one. These are the tests for the
    // half that was missing.

    #[tokio::test]
    async fn a_snapshot_is_claimed_before_it_is_taken() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await; // claim the volume
        agent.resync().await; // provision it
        cell.snapshot("s1", "pool-a").await;

        // Claiming touches nothing: a copy taken before ownership is settled is
        // a copy two pools could each make under one name.
        agent.resync().await;
        assert_eq!(
            cell.reload_snapshot("s1").await.status.pool.as_deref(),
            Some("pool-a")
        );
        assert!(
            !cell.fake.has_snapshot(&format!("{VOLUME}/snapshots/s1")),
            "the pool copied before it owned the object"
        );

        agent.resync().await;
        let after = cell.reload_snapshot("s1").await;
        assert!(after.status.taken, "the copy was never made");
        assert_eq!(
            after.status.size_gib, 100,
            "the copy does not know its size"
        );
        assert_eq!(
            cell.fake
                .snapshot_of(&format!("{VOLUME}/snapshots/s1"))
                .map(|c| c.volume),
            Some(VOLUME.to_string()),
            "the copy was taken from the wrong volume"
        );
    }

    #[tokio::test]
    async fn a_copy_that_vanished_is_not_quietly_made_again() {
        // The one property the model insists on and the reason `status.taken`
        // is the only stored value it consults: a copy made now is a copy of a
        // *different moment*, and it would wear the name of the one somebody is
        // about to restore from. Losing the copy has to be said out loud.
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;
        cell.snapshot("s1", "pool-a").await;
        agent.resync().await;
        agent.resync().await;
        assert!(cell.reload_snapshot("s1").await.status.taken);

        // Somebody with a shell removes it.
        cell.fake.vanish_snapshot(&format!("{VOLUME}/snapshots/s1"));
        agent.resync().await;

        assert!(
            !cell.fake.has_snapshot(&format!("{VOLUME}/snapshots/s1")),
            "a lost copy was silently remade, of a different moment, under the same name"
        );
        let after = cell.reload_snapshot("s1").await;
        assert!(!after.status.taken);
        let ready = after
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Ready")
            .expect("nothing said the copy was gone");
        assert_eq!(ready.reason, "Vanished", "{ready:?}");
    }

    #[tokio::test]
    async fn a_volume_is_not_destroyed_under_the_copies_taken_from_it() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;
        cell.snapshot("s1", "pool-a").await;
        agent.resync().await;
        agent.resync().await;

        // Delete the volume while the copy is still there.
        let mut v = cell.reload().await;
        v.meta.deleted_at = Some(Timestamp::now());
        cell.volumes
            .update(&v, &Writer::controller("test"))
            .await
            .unwrap();
        agent.resync().await;

        assert!(
            cell.fake.has(VOLUME),
            "the volume was destroyed while a copy is read through it"
        );
        let ready = cell
            .reload()
            .await
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Ready")
            .cloned()
            .expect("nothing said why the volume is still here");
        assert!(
            ready.message.contains("snapshots"),
            "the refusal does not say what is holding it: {ready:?}"
        );
    }

    #[tokio::test]
    async fn deleting_a_copy_destroys_it_and_says_the_finalizer_may_go() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;
        cell.snapshot("s1", "pool-a").await;
        agent.resync().await;
        agent.resync().await;

        let mut s = cell.reload_snapshot("s1").await;
        s.meta.deleted_at = Some(Timestamp::now());
        cell.snapshots
            .update(&s, &Writer::controller("test"))
            .await
            .unwrap();
        agent.resync().await;

        assert!(!cell.fake.has_snapshot(&format!("{VOLUME}/snapshots/s1")));
        let after = cell.reload_snapshot("s1").await;
        assert!(!after.status.taken);
        let released = after
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Released")
            .expect("nothing said whether the bytes are gone");
        assert_eq!(
            released.status,
            ConditionStatus::True,
            "the controller is never told it may drop the finalizer: {released:?}"
        );
    }

    #[tokio::test]
    async fn a_copy_that_could_not_be_made_does_not_report_itself_made() {
        // If a failed take set `taken`, the model would refuse to try again for
        // ever — a snapshot that can never exist and can never be retried.
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;
        cell.snapshot("s1", "pool-a").await;
        agent.resync().await; // claim
        cell.fake.fail(
            "take_snapshot",
            &format!("{VOLUME}/snapshots/s1"),
            "the disks said no",
        );
        agent.resync().await;

        let after = cell.reload_snapshot("s1").await;
        assert!(
            !after.status.taken,
            "a copy that was never made says it was"
        );
        let ready = after
            .status
            .conditions
            .iter()
            .find(|c| c.kind == "Ready")
            .expect("nothing said the copy failed");
        assert!(ready.message.contains("the disks said no"), "{ready:?}");

        // And it is retried once the pool is well again, which is the whole
        // point of not having written `taken`.
        cell.fake
            .heal("take_snapshot", &format!("{VOLUME}/snapshots/s1"));
        agent.resync().await;
        assert!(cell.reload_snapshot("s1").await.status.taken);
    }

    #[tokio::test]
    async fn a_copy_in_another_pool_is_left_alone() {
        let (cell, agent) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;
        agent.resync().await;
        agent.resync().await;
        cell.snapshot("s1", "pool-b").await;
        agent.resync().await;
        agent.resync().await;

        assert!(!cell.fake.has_snapshot(&format!("{VOLUME}/snapshots/s1")));
        assert_eq!(cell.reload_snapshot("s1").await.status.pool, None);
    }

    /// A backup is bytes leaving the pool, and until this the platform had the
    /// object, the schedule, the retention and the console — and nothing that
    /// ever wrote one.
    /// A copy is of a moment, not of a device the guest is still writing to.
    /// A minutes-long read of a live volume gives blocks from many moments,
    /// which is not the crash-consistent copy the contract promises — and the
    /// moment is put back afterwards, or every backup would leave one behind.
    async fn blocked_backup() -> (
        Cell,
        CopyGate,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let (cell, mut agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 1).await;
        cell.target("archive", true, true).await;
        agent.resync().await;
        agent.resync().await;
        cell.backup("slow", "nvme", "archive").await;
        agent.resync().await; // Claim before starting the controlled copy.
        let gate = CopyGate {
            started: Arc::default(),
            entered: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        *cell.fake.copy_gate.lock().unwrap() = Some(gate.clone());
        agent.config.resync = Duration::from_millis(20);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            agent
                .run(async {
                    let _ = stopped.await;
                })
                .await;
        });
        tokio::time::timeout(Duration::from_secs(2), gate.entered.notified())
            .await
            .expect("backup did not reach its copy operation");
        (cell, gate, stop, task)
    }

    async fn finish_backup(
        gate: &CopyGate,
        stop: tokio::sync::oneshot::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    ) {
        let _ = stop.send(());
        gate.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_running_backup_does_not_block_an_unrelated_volume() {
        let (cell, gate, stop, task) = blocked_backup().await;
        let source = cell.reload().await;
        let name = "projects/p1/volumes/independent";
        let mut volume: Volume = Resource::new(
            Meta::new(
                ResourceName::parse(name).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            source.spec,
            VolumeStatus::default(),
        );
        volume.meta.finalizers = vec![POOL_RELEASE_FINALIZER.to_string()];
        cell.volumes
            .create(&volume, &Writer::controller("pool"))
            .await
            .unwrap();
        let ready = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if cell
                    .volumes
                    .get(name)
                    .await
                    .unwrap()
                    .unwrap()
                    .status
                    .provisioned
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        gate.release.notify_one();
        let _ = stop.send(());
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            ready.is_ok(),
            "unrelated volume waited for a blocked backup export"
        );
    }

    #[tokio::test]
    async fn an_export_does_not_block_heartbeat_or_backup_refusals() {
        let (cell, gate, stop, task) = blocked_backup().await;
        let before = cell.reload_pool("nvme").await.status.last_heartbeat;
        cell.backup("invalid", "nvme", "missing-target").await;
        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let failed = cell.reload_backup("invalid").await;
                let heartbeat = cell.reload_pool("nvme").await.status.last_heartbeat;
                if failed
                    .status
                    .conditions
                    .iter()
                    .any(|c| c.reason == "NoTarget")
                    && heartbeat > before
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        finish_backup(&gate, stop, task).await;
        assert!(
            result.is_ok(),
            "a disk export delayed heartbeat or independent admission"
        );
    }

    #[tokio::test]
    async fn source_changes_wait_until_the_export_finishes_then_resume() {
        let (cell, gate, stop, task) = blocked_backup().await;
        let mut source = cell.reload().await;
        source.spec.size_gib = 2;
        source.meta.generation += 1;
        cell.volumes
            .update(&source, &Writer::controller("test"))
            .await
            .unwrap();
        let before = cell.reload_pool("nvme").await.status.last_heartbeat;
        let loop_ran = tokio::time::timeout(Duration::from_secs(2), async {
            while cell.reload_pool("nvme").await.status.last_heartbeat <= before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let during = cell.fake.observe().await.unwrap().volumes[VOLUME];
        gate.release.notify_one();
        let resized = tokio::time::timeout(Duration::from_secs(2), async {
            while cell.fake.observe().await.unwrap().volumes[VOLUME] != 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        finish_backup(&gate, stop, task).await;
        assert!(loop_ran.is_ok(), "main reconciliation stopped");
        assert_eq!(during, 1, "source changed while its export was reading it");
        assert!(resized.is_ok(), "source reservation was never released");
    }

    #[tokio::test]
    async fn backup_workers_are_bounded_and_never_duplicate_an_inflight_copy() {
        use std::sync::atomic::Ordering;
        let (cell, mut agent) = cell("nvme");
        cell.register_pool("nvme").await;
        let source = cell.volume("nvme", 1).await;
        cell.target("archive", true, true).await;
        for index in 0..5 {
            let mut volume: Volume = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("projects/p1/volumes/source-{index}")).unwrap(),
                    Placement::new("eu", "cell-1"),
                ),
                source.spec.clone(),
                VolumeStatus::default(),
            );
            volume.meta.add_finalizer(POOL_RELEASE_FINALIZER);
            cell.volumes
                .create(&volume, &Writer::controller("test"))
                .await
                .unwrap();
        }
        agent.resync().await;
        agent.resync().await;
        for index in 0..5 {
            let mut backup = cell
                .backup(&format!("copy-{index}"), "nvme", "archive")
                .await;
            backup.spec.volume = format!("projects/p1/volumes/source-{index}");
            backup.meta.generation += 1;
            cell.backups
                .update(&backup, &Writer::controller("test"))
                .await
                .unwrap();
        }
        agent.resync().await;
        let gate = CopyGate {
            started: Arc::default(),
            entered: Arc::default(),
            release: Arc::default(),
        };
        *cell.fake.copy_gate.lock().unwrap() = Some(gate.clone());
        agent.config.resync = Duration::from_millis(20);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            agent
                .run(async {
                    let _ = stopped.await;
                })
                .await;
        });
        let started = tokio::time::timeout(Duration::from_secs(2), async {
            while gate.started.load(Ordering::SeqCst) < BackupWorkers::LIMIT {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let count = gate.started.load(Ordering::SeqCst);
        let _ = stop.send(());
        *cell.fake.copy_gate.lock().unwrap() = None;
        gate.release.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            started.is_ok(),
            "independent copies were unnecessarily serialized"
        );
        assert_eq!(
            count,
            BackupWorkers::LIMIT,
            "unbounded or duplicate disk operations"
        );
    }

    #[tokio::test]
    async fn deleting_an_export_waits_for_its_writer_then_removes_the_copy() {
        let (cell, gate, stop, task) = blocked_backup().await;
        cell.delete_backup("slow").await;
        let before = cell.reload_pool("nvme").await.status.last_heartbeat;
        let loop_ran = tokio::time::timeout(Duration::from_secs(2), async {
            while cell.reload_pool("nvme").await.status.last_heartbeat <= before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let during = cell.reload_backup("slow").await;
        let released_early = during
            .status
            .conditions
            .iter()
            .any(|c| c.kind == "Released" && c.status == ConditionStatus::True);
        gate.release.notify_one();
        let released = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let backup = cell.reload_backup("slow").await;
                if backup
                    .status
                    .conditions
                    .iter()
                    .any(|c| c.kind == "Released" && c.status == ConditionStatus::True)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        finish_backup(&gate, stop, task).await;
        assert!(
            loop_ran.is_ok(),
            "the deletion was never reconciled during export"
        );
        assert!(
            !released_early,
            "copy was released while its writer was still active"
        );
        assert!(
            released.is_ok(),
            "deletion never recovered after the export completed"
        );
        let path = backup_path(
            &cell.target_dir("archive", true),
            "projects/p1/backups/slow",
        );
        assert!(
            !std::path::Path::new(&path).exists(),
            "deleted copy reappeared after its writer finished"
        );
        assert!(cell.fake.observe().await.unwrap().snapshots.is_empty());
    }

    #[tokio::test]
    async fn shutdown_drains_the_export_before_returning() {
        let (cell, gate, stop, task) = blocked_backup().await;
        stop.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let returned_early = task.is_finished();
        gate.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !returned_early,
            "shutdown abandoned an export still reading its source"
        );
        assert!(cell.reload_backup("slow").await.status.taken);
        assert!(cell.fake.observe().await.unwrap().snapshots.is_empty());
    }

    #[tokio::test]
    async fn a_copy_is_taken_from_a_moment_and_the_moment_is_put_back() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        agent.resync().await;
        cell.backup("b1", "nvme", "archive").await;
        agent.resync().await;
        agent.resync().await;

        let taken = cell.reload_backup("b1").await;
        assert!(taken.status.taken, "the copy was never made");
        let seen = cell.fake.observe().await.unwrap();
        assert_eq!(
            seen.snapshots.len(),
            0,
            "the moment taken for the copy was left in the pool: {:?}",
            seen.snapshots.keys().collect::<Vec<_>>()
        );
    }

    /// Deleting a backup used to take the record and leave the file: `keep: 7`
    /// on a nightly schedule added the volume's size to the target every day,
    /// for ever, uncounted and unreachable once the record was gone.
    #[tokio::test]
    async fn deleting_a_backup_takes_its_bytes_off_the_target() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        agent.resync().await;
        cell.backup("b1", "nvme", "archive").await;
        agent.resync().await;
        agent.resync().await;
        let taken = cell.reload_backup("b1").await;
        assert!(taken.status.taken);
        let path = backup_path(
            &cell.target_dir("archive", true),
            &taken.meta.name.to_string(),
        );
        assert!(
            std::path::Path::new(&path).exists(),
            "the copy was never written to {path}"
        );

        cell.delete_backup("b1").await;
        agent.resync().await;

        assert!(
            !std::path::Path::new(&path).exists(),
            "the record went and the bytes stayed at {path}"
        );
        let released = cell.reload_backup("b1").await;
        assert_eq!(
            velstra_cloud_model::meta::condition(&released.status.conditions, "Released")
                .map(|c| c.status),
            Some(ConditionStatus::True),
            "the agent did not say it had let go"
        );
    }

    #[tokio::test]
    async fn failed_backup_copy_releases_its_temporary_snapshot_and_can_retry() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        agent.resync().await;
        cell.backup("b1", "nvme", "archive").await;
        agent.resync().await;
        let moment = format!(
            "{VOLUME}/snapshots/{}",
            backup_moment("projects/p1/backups/b1")
        );
        cell.fake.fail("copy_out", &moment, "target unavailable");
        agent.resync().await;
        let failed = cell.reload_backup("b1").await;
        assert!(!failed.status.taken);
        assert!(
            failed
                .status
                .conditions
                .iter()
                .any(|c| c.reason == "CopyFailed")
        );
        assert!(
            !cell.fake.has_snapshot(&moment),
            "failed export leaked its temporary snapshot"
        );
        cell.fake.heal("copy_out", &moment);
        agent.resync().await;
        assert!(cell.reload_backup("b1").await.status.taken);
        assert!(!cell.fake.has_snapshot(&moment));
    }

    fn made_from(source: VolumeSource) -> VolumeAction {
        VolumeAction::Provision {
            volume: VOLUME.into(),
            gib: 1,
            source,
            encryption_key: None,
        }
    }

    /// A backend is told where a file may come from, and that is the targets.
    #[tokio::test]
    async fn an_image_may_only_come_from_a_file_on_a_target() {
        let (cell, agent) = cell("nvme");
        cell.target("archive", true, true).await;
        let mut image: velstra_cloud_model::resources::Image = Resource::new(
            Meta::new(
                ResourceName::parse("images/golden").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            Default::default(),
            Default::default(),
        );
        image.spec.digest = format!("sha256:{}", "a".repeat(64));
        image.spec.source_url = "https://example.invalid/golden".into();
        image.status.was_verified(&image.spec, 1);
        let mut copies = agent.copies(&mut Pass::default()).await;
        copies.images.push(image);
        agent
            .perform(
                &made_from(VolumeSource::Image("images/golden".into())),
                &copies,
            )
            .await
            .unwrap();
        let roots = cell.fake.inner.lock().unwrap().image_roots[VOLUME].clone();
        assert_eq!(
            roots,
            [std::path::PathBuf::from(cell.target_dir("archive", true))]
        );
    }

    /// What was verified is what is used, not what the record says since.
    #[tokio::test]
    async fn an_image_changed_after_its_check_makes_no_volume() {
        let (cell, agent) = cell("nvme");
        let mut image: velstra_cloud_model::resources::Image = Resource::new(
            Meta::new(
                ResourceName::parse("images/golden").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            Default::default(),
            Default::default(),
        );
        image.spec.digest = "sha256:abc".into();
        image.spec.source_url = "https://example.invalid/verified".into();
        image.status.verified_digest = image.spec.digest.clone();
        image.status.verified_format = Some(image.spec.format);
        image.status.verified_source_url = image.spec.source_url.clone();
        let mut changed = image.clone();
        changed.spec.source_url = "https://example.invalid/other".into();
        for (image, works) in [(changed, false), (image, true)] {
            let mut copies = agent.copies(&mut Pass::default()).await;
            copies.images.push(image);
            let made = agent
                .perform(
                    &made_from(VolumeSource::Image("images/golden".into())),
                    &copies,
                )
                .await;
            assert_eq!(made.is_ok(), works, "{made:?}");
            let has_it = cell
                .fake
                .observe()
                .await
                .unwrap()
                .volumes
                .contains_key(VOLUME);
            assert_eq!(has_it, works);
        }
    }

    /// "There is no such backup" would send somebody to look for one that is
    /// where it always was.
    #[tokio::test]
    async fn a_list_that_could_not_be_read_is_not_an_empty_one() {
        let (_cell, agent) = cell("nvme");
        let unread = Copies::unread(&HostError::failed("the store is away"));
        for source in [
            VolumeSource::Backup("projects/p1/backups/b1".into()),
            VolumeSource::Image("images/golden".into()),
        ] {
            let why = agent
                .perform(&made_from(source), &unread)
                .await
                .unwrap_err();
            assert!(why.to_string().contains("the store is away"), "{why}");
        }
        agent
            .perform(&made_from(VolumeSource::Blank), &unread)
            .await
            .expect("an empty volume needs no list");
    }

    #[tokio::test]
    async fn a_backup_is_what_its_record_says() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.backup("b1", "nvme", "archive").await;
        let name = |id: &str| format!("projects/p1/backups/{id}");

        let mut copies = agent.copies(&mut Pass::default()).await;
        let why = agent.format_of(&name("b1"), &copies).unwrap_err();
        assert!(
            why.to_string().contains("does not say what format"),
            "{why}"
        );
        assert!(agent.format_of(&name("b2"), &copies).is_err());

        copies.backups[0].status.format = Some(ImageFormat::Raw);
        let said = agent.format_of(&name("b1"), &copies).unwrap();
        assert_eq!(said, ImageFormat::Raw);
    }

    #[tokio::test]
    async fn a_backup_is_claimed_copied_out_and_reported() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        agent.resync().await;

        cell.backup("b1", "nvme", "archive").await;

        // First pass claims it. A pool that copied before claiming would have
        // two pools copying one volume the first time somebody added a second.
        agent.resync().await;
        let claimed = cell.reload_backup("b1").await;
        assert_eq!(claimed.status.agent.as_deref(), Some("nvme"));
        assert!(!claimed.status.taken, "it was copied before it was claimed");

        agent.resync().await;
        let taken = cell.reload_backup("b1").await;
        assert!(taken.status.taken, "the copy was never made");
        assert_eq!(
            taken.status.size_gib, 40,
            "the smallest volume this can be restored into is not recorded"
        );
        assert!(taken.status.stored_bytes > 0, "the copy occupies nothing");
        assert_eq!(
            taken.status.format,
            Some(ImageFormat::Qcow2),
            "a restore cannot know what the copy is"
        );
        assert!(taken.status.taken_at.is_some());

        // And the bytes really left the pool, under a name a person can read
        // off the target with `ls`.
        let path = backup_path(&cell.target_dir("archive", true), "projects/p1/backups/b1");
        assert!(path.ends_with("/projects~p1~backups~b1"), "{path}");
        let (from, gib) = cell
            .fake
            .copied_out(&path)
            .expect("nothing was written to the target");
        assert_eq!(from, VOLUME);
        assert_eq!(gib, 40);
    }

    /// A copy that exists is never made again. The whole reason `taken` is
    /// consulted and not merely reported: a second copy would be of a different
    /// moment under a name somebody trusts.
    #[tokio::test]
    async fn a_backup_that_has_been_made_is_not_made_again() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        cell.backup("b1", "nvme", "archive").await;
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(cell.reload_backup("b1").await.status.taken);

        let before = cell.reload_backup("b1").await.meta.revision;
        let pass = agent.resync().await;
        assert_eq!(
            cell.reload_backup("b1").await.meta.revision,
            before,
            "a settled backup was written again"
        );
        assert_eq!(pass.actions, 0, "a copy that exists was made a second time");
    }

    /// A target whose mount has gone reports itself unwritable, and the copies
    /// pointed at it stop rather than being written to the empty mountpoint on
    /// the root disk.
    ///
    /// Answered by writing a probe file and removing it, because that is the
    /// only way to tell the two apart: an empty mountpoint has the same mode
    /// bits as the directory that was mounted over it.
    #[tokio::test]
    async fn a_target_that_is_not_there_says_so_and_takes_nothing() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        // Declared, and the path is not a directory on this machine.
        cell.target("gone", true, false).await;
        cell.backup("b1", "nvme", "gone").await;
        for _ in 0..3 {
            agent.resync().await;
        }

        let target = cell.reload_target("gone").await;
        assert_eq!(target.status.agent.as_deref(), Some("nvme"));
        assert_eq!(
            target.status.writable,
            Some(false),
            "a missing directory did not report itself unwritable"
        );
        let ready = velstra_cloud_model::meta::condition(&target.status.conditions, "Ready")
            .expect("a target that cannot be written says so");
        assert!(
            ready.message.contains("mounted"),
            "the reason does not point at the likely cause: {}",
            ready.message
        );

        let backup = cell.reload_backup("b1").await;
        assert!(
            !backup.status.taken,
            "a copy was reported onto a target that is not there"
        );
    }

    /// A target that is not accepting is refused, and the reason is on the
    /// backup rather than in a log on whichever machine happens to run this
    /// pool — "why is there no copy" is asked months later by somebody looking
    /// at the backup.
    #[tokio::test]
    async fn a_target_that_will_not_take_it_says_so_on_the_object() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", false, true).await;
        cell.backup("b1", "nvme", "archive").await;
        for _ in 0..3 {
            agent.resync().await;
        }

        let refused = cell.reload_backup("b1").await;
        assert!(!refused.status.taken);
        let ready = velstra_cloud_model::meta::condition(&refused.status.conditions, "Ready")
            .expect("a backup that was not made says why");
        assert_eq!(ready.status, ConditionStatus::False);
        assert!(
            ready.message.contains("not accepting"),
            "the reason is not the model's own words: {}",
            ready.message
        );
        assert!(
            cell.fake
                .copied_out(&backup_path(
                    &cell.target_dir("archive", true),
                    "projects/p1/backups/b1"
                ))
                .is_none(),
            "bytes were written to a target that is not accepting"
        );
    }

    /// A target with less than the headroom left refuses the copy before a
    /// byte is read, and says so on the backup. The room is the agent's own
    /// measurement, injected here so the test does not depend on how full the
    /// disk under `$TMPDIR` is (STATIC-12) — and asserted on the target, so
    /// the refusal is known to come from that measurement and not from
    /// something earlier in the pass.
    #[tokio::test]
    async fn a_target_below_the_headroom_refuses_the_copy_and_says_so() {
        let (cell, agent) = cell("nvme");
        let agent = agent
            .measuring_free_space_with(|_| velstra_cloud_model::backup::TARGET_HEADROOM_GIB - 4);
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        cell.backup("b1", "nvme", "archive").await;
        for _ in 0..3 {
            agent.resync().await;
        }

        let target = cell.reload_target("archive").await;
        assert_eq!(target.status.writable, Some(true), "{:?}", target.status);
        assert_eq!(
            target.status.free_gib,
            velstra_cloud_model::backup::TARGET_HEADROOM_GIB - 4,
            "the pass never measured the target"
        );
        let refused = cell.reload_backup("b1").await;
        assert!(!refused.status.taken, "a copy was made onto a full target");
        let ready = velstra_cloud_model::meta::condition(&refused.status.conditions, "Ready")
            .expect("a backup that was not made says why");
        assert_eq!(ready.status, ConditionStatus::False);
        assert_eq!(ready.reason, "NoRoom", "{ready:?}");
        assert!(
            cell.fake
                .copied_out(&backup_path(
                    &cell.target_dir("archive", true),
                    "projects/p1/backups/b1"
                ))
                .is_none(),
            "bytes were written to a target below the headroom"
        );
    }

    /// A copy that could not be written is not reported as one. The failure
    /// mode this guards is the worst one a backup has: a file that is believed.
    #[tokio::test]
    async fn a_copy_that_failed_is_never_reported_as_taken() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        cell.backup("b1", "nvme", "archive").await;
        cell.fake.fail("copy_out", VOLUME, "the target filled up");

        for _ in 0..3 {
            agent.resync().await;
        }
        let after = cell.reload_backup("b1").await;
        assert!(
            !after.status.taken,
            "a copy that failed was reported as made"
        );
        let ready = velstra_cloud_model::meta::condition(&after.status.conditions, "Ready")
            .expect("a backup that failed says why");
        assert!(ready.message.contains("filled up"), "{}", ready.message);
    }

    /// The other half, and the one that matters when somebody is having a bad
    /// day: a volume made *from* a backup.
    #[tokio::test]
    async fn a_volume_is_restored_from_a_backup_that_was_taken() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        cell.backup("b1", "nvme", "archive").await;
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(cell.reload_backup("b1").await.status.taken);

        cell.restored("restored", "nvme", "projects/p1/backups/b1")
            .await;
        for _ in 0..3 {
            agent.resync().await;
        }

        let volume = cell.reload_named("restored").await;
        assert!(volume.status.provisioned, "the restore never happened");
        assert_eq!(
            cell.fake.restored_from("projects/p1/volumes/restored"),
            Some(backup_path(
                &cell.target_dir("archive", true),
                "projects/p1/backups/b1"
            )),
            "the volume was made from something other than the copy it named"
        );
    }

    /// A restore that cannot find its copy is **refused**, never made blank.
    ///
    /// The worst outcome available: a volume that boots, is the right size, and
    /// has nothing on it — under a name somebody expects their data behind.
    #[tokio::test]
    async fn a_restore_with_no_copy_to_read_is_refused_rather_than_made_empty() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        // Asked for, never taken — the schedule has not run, or the copy
        // failed.
        cell.backup("b1", "nvme", "archive").await;
        cell.restored("restored", "nvme", "projects/p1/backups/b1")
            .await;

        for _ in 0..2 {
            agent.resync().await;
        }
        let volume = cell.reload_named("restored").await;
        assert!(
            !volume.status.provisioned,
            "a volume was made blank in place of a restore"
        );
        let ready = velstra_cloud_model::meta::condition(&volume.status.conditions, "Ready")
            .expect("a volume that could not be restored says why");
        assert_eq!(ready.status, ConditionStatus::False);
        assert!(
            ready.message.contains("not an empty volume"),
            "the reason does not say what was avoided: {}",
            ready.message
        );
    }

    /// Another pool's copies are not this pool's business.
    #[tokio::test]
    async fn a_backup_of_another_pool_is_left_alone() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        cell.backup("b1", "spinning-rust", "archive").await;
        for _ in 0..3 {
            agent.resync().await;
        }
        let untouched = cell.reload_backup("b1").await;
        assert_eq!(untouched.status.agent, None);
        assert!(!untouched.status.taken);
    }

    /// The `Ready` condition an object is carrying.
    fn ready_condition(conditions: &[Condition]) -> &Condition {
        conditions
            .iter()
            .find(|c| c.kind == "Ready")
            .expect("it says nothing about itself")
    }

    /// Turn a target's verification on and hand back the path of a finished
    /// copy, so a test can go and do something to it.
    async fn a_verified_copy(hours: u32) -> (Cell, PoolAgent, String) {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target_verifying("archive", hours).await;
        cell.backup("b1", "nvme", "archive").await;
        // Claim, then copy.
        agent.resync().await;
        agent.resync().await;
        let path = backup_path(&cell.target_dir("archive", true), "projects/p1/backups/b1");
        (cell, agent, path)
    }

    /// The digest is taken when the bytes are written, because that is the only
    /// moment it means anything.
    #[tokio::test]
    async fn a_copy_records_what_it_hashed_to_when_it_was_written() {
        let (cell, _agent, path) = a_verified_copy(1).await;
        let taken = cell.reload_backup("b1").await;
        let digest = taken.status.digest.expect("the copy carries no digest");
        assert!(digest.starts_with("sha256:"), "{digest}");
        // Which algorithm it was is part of the answer, not folklore.
        let want = crate::hostfs::sha256_file(std::path::Path::new(&path))
            .await
            .unwrap();
        assert_eq!(digest, format!("sha256:{want}"));
    }

    /// The pass that makes "a backup exists" into "somebody has read it".
    #[tokio::test]
    async fn a_copy_is_read_back_and_says_when_it_last_matched() {
        let (cell, agent, _path) = a_verified_copy(0).await;
        // Not asked to verify: nothing is read back, however long it sits.
        agent.resync().await;
        assert!(
            cell.reload_backup("b1").await.status.verified_at.is_none(),
            "a target nobody asked to verify read a copy back anyway"
        );

        // Asked to verify, and the copy is older than the interval.
        cell.set_verify("archive", 1).await;
        cell.backdate_backup("b1", 4 * 3_600_000).await;
        agent.resync().await;

        let checked = cell.reload_backup("b1").await;
        assert!(
            checked.status.verified_at.is_some(),
            "the copy was never read back"
        );
        assert_eq!(checked.status.verify_error, None);
        let ready = ready_condition(&checked.status.conditions);
        assert_eq!(ready.reason, "Verified", "{ready:?}");
    }

    /// The failure this whole feature exists to find: bytes that are no longer
    /// the bytes that were written. Nothing else in the platform would notice
    /// until somebody tried to restore from it.
    #[tokio::test]
    async fn a_copy_that_has_rotted_is_reported_and_never_deleted() {
        let (cell, agent, path) = a_verified_copy(1).await;
        cell.backdate_backup("b1", 4 * 3_600_000).await;

        // One flipped byte is enough, and is what rot looks like.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();

        agent.resync().await;

        let bad = cell.reload_backup("b1").await;
        let why = bad
            .status
            .verify_error
            .expect("the corruption went unnoticed");
        assert!(why.contains("no longer matches"), "{why}");
        // It says what a restore from it would actually mean, because that is
        // the decision the reader has to make.
        assert!(
            why.contains("would not be the volume it was made from"),
            "{why}"
        );
        let ready = ready_condition(&bad.status.conditions);
        assert_eq!(ready.status, ConditionStatus::False, "{ready:?}");
        assert_eq!(ready.reason, "DigestMismatch", "{ready:?}");

        // And the bytes are still there. A failed verification is the one
        // moment somebody has to look themselves — it may be the copy that
        // rotted, or the filesystem under it, or a restore already running
        // from this very file. Deleting the only artefact takes that away.
        assert!(
            std::path::Path::new(&path).exists(),
            "the platform destroyed the copy it was asked to check"
        );
        assert!(bad.status.taken, "a failed check un-made the copy");
    }

    /// A copy that has gone missing entirely is louder, not different in kind.
    #[tokio::test]
    async fn a_copy_that_cannot_be_read_at_all_says_so() {
        let (cell, agent, path) = a_verified_copy(1).await;
        cell.backdate_backup("b1", 4 * 3_600_000).await;
        std::fs::remove_file(&path).unwrap();

        agent.resync().await;

        let gone = cell.reload_backup("b1").await;
        let why = gone
            .status
            .verify_error
            .expect("a missing copy went unnoticed");
        assert!(why.contains("could not be read back"), "{why}");
        assert_eq!(
            ready_condition(&gone.status.conditions).reason,
            "Unreadable"
        );
    }

    /// A copy from before digests existed. Not sound and not broken — nobody
    /// can tell, and a digest recorded now would only bless whatever is on the
    /// target today, which is the very thing being asked about.
    /// A pool agent on a machine with no store of its own still reports.
    ///
    /// The `--api` arrangement, in the shape it really has: the agent's own
    /// store handle is a placeholder, and both the read and the write go
    /// elsewhere. Reading its own object off that handle answered "no such
    /// pool", `pool_pass` returned early on the rule that a pool nobody
    /// registered is not an agent's to invent, and the pool sat `unreported` on
    /// the board while the agent logged that it was running. Found on the
    /// second of two real machines.
    #[tokio::test]
    async fn a_pool_agent_with_no_store_of_its_own_still_reports() {
        let (cell, _) = cell("pool-a");
        cell.register_pool("pool-a").await;
        cell.volume("pool-a", 100).await;

        // Everything the agent can reach is somewhere else: the reader is the
        // cell's store, the sink writes there, and its own handle is empty.
        let real: Arc<dyn Store> = cell.store.clone();
        let nothing: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let agent = PoolAgent::reading(
            nothing,
            PoolConfig::new("pool-a", "eu", "cell-1"),
            Arc::new(cell.fake.clone()),
            Arc::new(crate::cell::StorePool::new(real.clone(), "cell-1")),
        )
        .through(Arc::new(Elsewhere(real)));

        let first = agent.resync().await;
        let second = agent.resync().await;
        assert_eq!(first.failures + second.failures, 0, "{first:?} {second:?}");

        let pool = cell.reload_pool("pool-a").await;
        assert_eq!(pool.status.backend, "fake", "the pool never reported");
        assert_eq!(pool.status.capacity_gib, 1000);
        assert_eq!(pool.status.allocated_gib, 100);
        assert!(
            pool.status
                .conditions
                .iter()
                .any(|c| c.kind == "Ready" && c.status == ConditionStatus::True),
            "{:?}",
            pool.status.conditions
        );
    }

    #[tokio::test]
    async fn a_copy_with_no_digest_is_called_unverifiable_rather_than_assumed_good() {
        let (cell, agent, _path) = a_verified_copy(1).await;
        cell.forget_digest("b1").await;
        cell.backdate_backup("b1", 4 * 3_600_000).await;

        agent.resync().await;

        let old = cell.reload_backup("b1").await;
        let why = old
            .status
            .verify_error
            .expect("it claimed to have checked something");
        assert!(why.contains("proves nothing"), "{why}");
        assert!(
            old.status.verified_at.is_none(),
            "it recorded a check it did not do"
        );
        let ready = ready_condition(&old.status.conditions);
        // The copy is here and restorable; what is unknown is whether it is
        // intact. That is not a broken backup, so `Ready` stays true.
        assert_eq!(ready.status, ConditionStatus::True, "{ready:?}");
        assert_eq!(ready.reason, "Unverifiable", "{ready:?}");
        assert_eq!(
            old.status.digest, None,
            "verification invented a digest, which would certify the wrong moment"
        );
    }
    #[tokio::test]
    async fn directory_backups_refuse_the_source_tree_and_symlink_aliases_before_copying() {
        let (cell, _) = cell("nvme");
        cell.register_pool("nvme").await;
        let root = std::path::PathBuf::from(cell.target_dir("source", true));
        let child = root.join("copies");
        std::fs::create_dir(&child).unwrap();
        let alias = root.with_extension("alias");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let storage = Arc::new(crate::directory_pool::DirectoryPool::new(
            &root,
            root.join("images"),
        ));
        let agent = PoolAgent::new(
            cell.store.clone(),
            PoolConfig::new("nvme", "eu", "cell-1"),
            storage,
        );
        cell.target("archive", true, true).await;
        let mut target = cell
            .targets
            .get("backup-targets/archive")
            .await
            .unwrap()
            .unwrap();
        let mut paths = vec![root.clone(), child];
        #[cfg(unix)]
        paths.push(alias.clone());
        for (index, path) in paths.iter().enumerate() {
            target.spec.path = path.to_string_lossy().into_owned();
            let id = format!("b{index}");
            let backup = cell.backup(&id, "nvme", "archive").await;
            agent
                .backup_pass(&backup, &[target.clone()], &mut Pass::default())
                .await;
            let claimed = cell.reload_backup(&id).await;
            agent
                .backup_pass(&claimed, &[target.clone()], &mut Pass::default())
                .await;
            let rejected = cell.reload_backup(&id).await;
            assert!(!rejected.status.taken);
            assert!(
                rejected
                    .status
                    .conditions
                    .iter()
                    .any(|c| c.reason == "TargetUnusable"
                        && c.message.contains("lost with the pool")),
                "{:?}",
                rejected.status
            );
            assert!(
                !std::path::Path::new(&backup_path(
                    &target.spec.path,
                    &backup.meta.name.to_string()
                ))
                .exists()
            );
        }
        agent
            .pool_pass(
                &Default::default(),
                &PoolState {
                    backend: "directory".into(),
                    ..Default::default()
                },
                &mut Pass::default(),
            )
            .await;
        let pool = cell.pools.get("pools/nvme").await.unwrap().unwrap();
        let located = pool
            .status
            .conditions
            .iter()
            .find(|c| c.reason == "PathIs")
            .unwrap();
        assert_eq!(
            located.message,
            std::fs::canonicalize(&root).unwrap().to_string_lossy()
        );
        assert_eq!(located.status, ConditionStatus::True);
        #[cfg(unix)]
        std::fs::remove_file(alias).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    fn why_not(conditions: &[Condition]) -> (&str, &str) {
        let ready = ready_condition(conditions);
        (&ready.reason, &ready.message)
    }

    #[tokio::test]
    async fn a_volume_is_not_filled_from_a_backup_of_another_project() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        cell.backup("b1", "nvme", "archive").await;
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(cell.reload_backup("b1").await.status.taken);

        let name = "projects/p2/volumes/copy";
        let spec = VolumeSpec {
            size_gib: 40,
            pool: "nvme".into(),
            source_backup: Some("projects/p1/backups/b1".into()),
            ..Default::default()
        };
        let meta = Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu", "cell-1"),
        );
        let copy = Resource::new(meta, spec, VolumeStatus::default());
        let writer = Writer::controller("pool");
        cell.volumes.create(&copy, &writer).await.unwrap();
        for _ in 0..3 {
            agent.resync().await;
        }
        let copy = cell.volumes.get(name).await.unwrap().unwrap();
        assert!(!copy.status.provisioned);
        assert_eq!(cell.fake.restored_from(name), None);
        let (reason, why) = why_not(&copy.status.conditions);
        assert_eq!(reason, NOT_OF_THIS_PROJECT);
        assert!(why.contains("projects/p1/backups/b1"), "{why}");
    }

    #[tokio::test]
    async fn a_volume_of_another_project_is_not_copied_out() {
        let (cell, agent) = cell("nvme");
        cell.register_pool("nvme").await;
        cell.volume("nvme", 40).await;
        cell.target("archive", true, true).await;
        let name = "projects/p2/backups/b1";
        let spec = velstra_cloud_model::backup::BackupSpec {
            volume: VOLUME.into(),
            target: "backup-targets/archive".into(),
            pool: "nvme".into(),
            schedule: None,
            schedule_uid: None,
        };
        let meta = Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu", "cell-1"),
        );
        let copy = Resource::new(meta, spec, Default::default());
        let writer = Writer::controller("pool");
        cell.backups.create(&copy, &writer).await.unwrap();
        for _ in 0..4 {
            agent.resync().await;
        }
        let copy = cell.backups.get(name).await.unwrap().unwrap();
        assert!(!copy.status.taken);
        let path = backup_path(&cell.target_dir("archive", true), name);
        assert_eq!(cell.fake.copied_out(&path), None);
        assert_eq!(why_not(&copy.status.conditions).0, NOT_OF_THIS_PROJECT);
    }
}
