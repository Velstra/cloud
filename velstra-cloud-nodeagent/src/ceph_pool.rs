//! A pool that is an RBD pool in a Ceph cluster.
//!
//! ## What this changes, and it is not speed
//!
//! Every other backend answers "make a volume from this image" by *copying* the
//! image. On a directory pool that is a `qemu-img convert` per volume, and the
//! image has to be on that machine first — which is why a node reports
//! `status.images` and why the platform computes which nodes hold what.
//!
//! Ceph answers it with `rbd clone`, against a snapshot of an image that lives
//! **once** in the cluster. No bytes move, the volume is ready immediately, and
//! the question "which nodes hold this image" stops existing: any node with
//! cluster access reaches it. That is the structural win. The speed is a
//! consequence.
//!
//! ## Two pools, on purpose
//!
//! Images and volumes are separate RBD pools ([`CephConfig::image_pool`],
//! [`CephConfig::pool`]). They have genuinely different lifecycles — an image is
//! written once and read for years, a volume is written constantly — so they
//! want different replication, different placement and different quota. RBD
//! clones across pools have been supported since Jewel and cost nothing.
//!
//! ## Why the `rbd` command and not librbd
//!
//! The same reason [`crate::directory_pool`] shells out to `qemu-img`: linking
//! librbd means a C toolchain, Ceph headers at build time, and a version of the
//! library that has to match a cluster this repository cannot have. The command
//! is a stable, documented interface with a `--format json` mode, and it is what
//! an operator would type to check the answer by hand.
//!
//! The cost is honest and worth stating: every operation is a process, so this
//! is not the backend for a pool doing thousands of volume operations a second.
//! Nothing in this platform does.
//!
//! ## What is testable here, and what is not
//!
//! Everything that decides — which command, with which arguments, and what its
//! output means — is a pure function with tests. What cannot be tested without a
//! cluster is that Ceph does what its manual says. So the argv construction and
//! the JSON parsing are pinned here, and the integration is pinned by a live
//! cluster or not at all; pretending otherwise would be a test that asserts a
//! mock agrees with itself.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use velstra_cloud_model::{meta::ResourceName, resources::ImageFormat};

use crate::{
    disk_image::{Disk, check_image, convert},
    file_calls::on_file,
    host::{HostError, Result},
    pool::{Origin, PoolState, SnapshotInPool, Storage},
};

/// The snapshot every image carries, and what a volume is cloned from.
///
/// One well-known name rather than one per image: a clone needs a *protected*
/// snapshot, protecting is a separate act, and a scheme where each image picked
/// its own name would mean discovering that name before every clone. `base` is
/// what OpenStack's Cinder uses against Glance-on-Ceph, for the same reason.
pub const IMAGE_BASE_SNAPSHOT: &str = "base";

/// On an image that was held against its record before it was imported. An
/// earlier release did not, and its images are imported once more.
const CHECKED: &str = "velstra.checked";

/// After the name of what is still being imported. `rbd import` makes the image
/// first and fills it then, so one that was cut short is there and not whole.
///
/// With a character that is in no resource name, so it is never the name of
/// something else, and no listing takes it for a volume.
const IMPORTING: &str = "_importing";

/// The same for an image that another one took the place of.
const REPLACED: &str = "_replaced";

/// How this agent reaches its cluster.
#[derive(Clone, Debug)]
pub struct CephConfig {
    /// The RBD pool volumes and their snapshots live in.
    pub pool: String,
    /// The RBD pool images live in. Separate from `pool`; see the module doc.
    pub image_pool: String,
    /// The Ceph client name, e.g. `client.velstra`. Its keyring has to be where
    /// `rbd` looks for it — this agent does not manage credentials, because a
    /// process that could write its own keyring could grant itself a cluster.
    pub user: String,
    /// `ceph.conf`, when it is not in the default place.
    pub conf: Option<String>,
    /// The `rbd` binary. Overridable so a test can point at something else and
    /// an operator can point at a build that is not on the path.
    pub rbd: String,
    /// The `ceph` binary, for the same reason and by the same argument.
    ///
    /// It was a literal in the one call site that needs it, which made this
    /// backend half-configurable: an operator could point `rbd` at their own
    /// build and `ceph df` would still go to whatever was on `PATH`. It also
    /// meant no test could substitute it, which is why the pool path had unit
    /// tests about argv and nothing that ran the loop.
    pub ceph: String,
    /// Where verified image files live on this machine, if any do.
    ///
    /// The node agent's image directory, under the same naming
    /// (`sha256-<hex>`), so a pool and a node on one machine share the bytes.
    /// It is what makes a volume-from-image work at all here: cloning needs the
    /// image *in the cluster*, and the only thing that ever put one there was
    /// an operator running `--import-image` by hand. A tenant who picked an
    /// image the cluster had not been given got a volume that never
    /// provisioned and a sentence only visible in an agent's log.
    ///
    /// `None` — the default — keeps the old behaviour: refuse and say the
    /// image was never imported.
    pub images: Option<std::path::PathBuf>,
}

impl CephConfig {
    pub fn new(pool: &str, image_pool: &str) -> Self {
        Self {
            pool: pool.to_string(),
            image_pool: image_pool.to_string(),
            user: "client.admin".to_string(),
            conf: None,
            images: None,
            rbd: "rbd".to_string(),
            ceph: "ceph".to_string(),
        }
    }

    /// The arguments every `rbd` invocation carries.
    ///
    /// Built once here rather than repeated at each call site, because a
    /// forgotten `--id` is an operation that runs as the wrong client and either
    /// fails confusingly or succeeds where it should not have.
    fn common(&self) -> Vec<String> {
        let mut args = vec!["--id".into(), strip_client(&self.user).to_string()];
        if let Some(conf) = &self.conf {
            args.push("--conf".into());
            args.push(conf.clone());
        }
        args
    }
}

use crate::ceph_access::strip_client;

/// A resource name as an RBD image name.
///
/// RBD forbids `/`, and a resource name is full of them. `~` is the same
/// substitution [`crate::hostfs::slug`] makes for filenames, so one object has
/// one recognisable spelling wherever an operator meets it.
pub fn rbd_name(resource: &str) -> String {
    resource.replace('/', "~")
}

/// The inverse, for reading a pool's own listing back into resource names.
pub fn from_rbd_name(image: &str) -> String {
    image.replace('~', "/")
}

/// `pool/image`, the spelling every `rbd` subcommand takes.
fn spec(pool: &str, image: &str) -> String {
    format!("{pool}/{image}")
}

/// `pool/image@snapshot`.
fn snap_spec(pool: &str, image: &str, snapshot: &str) -> String {
    format!("{pool}/{image}@{snapshot}")
}

/// A volume's snapshot, as RBD holds it.
///
/// A snapshot's resource name is *under* its volume —
/// `projects/p1/volumes/v1/snapshots/s1` — which is exactly RBD's own model: a
/// snapshot belongs to an image and is named within it. So the volume becomes
/// the RBD image and the snapshot's **leaf id** becomes the RBD snapshot name,
/// and no separate mapping has to be kept anywhere.
///
/// Returns `None` for a name that is not a snapshot of a volume, which is the
/// same thing [`velstra_cloud_model::storage::source_volume`] refuses.
pub fn snapshot_location(snapshot: &str) -> Option<(String, String)> {
    let name = ResourceName::parse(snapshot).ok()?;
    let volume = name.parent().filter(|p| p.collection() == "volumes")?;
    Some((volume.to_string(), name.id().to_string()))
}

/// The resource name of the snapshot `snap` on the volume `volume`.
fn snapshot_name(volume: &str, snap: &str) -> String {
    format!("{volume}/snapshots/{snap}")
}

fn bytes_of(gib: u64) -> Result<u64> {
    gib.checked_mul(1024 * 1024 * 1024)
        .ok_or_else(|| HostError::failed("requested volume size exceeds the supported range"))
}

/// Bytes to GiB, rounded **up**.
///
/// Up, because this number is compared against what was asked for: rounding a
/// 10 GiB volume down to 9 would have the model see a volume smaller than its
/// spec and try to grow it on every pass, for ever.
fn gib_of(bytes: u64) -> u64 {
    bytes.div_ceil(1024 * 1024 * 1024)
}

// ---- what `rbd` says -------------------------------------------------------

/// One row of `rbd ls --long --format json`.
#[derive(serde::Deserialize)]
struct RbdImage {
    image: String,
    /// Long listings include snapshots under the same image name. Their
    /// historical size must never replace the current volume's size.
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    size: u64,
}

/// The current byte size returned by `rbd info --format json`.
#[derive(serde::Deserialize)]
struct RbdInfo {
    size: u64,
}

/// One row of `rbd snap ls --format json`.
#[derive(serde::Deserialize)]
struct RbdSnap {
    name: String,
    #[serde(default)]
    size: u64,
}

/// One row of `ceph df --format json`'s `pools`, which is where a pool's usable
/// size comes from.
#[derive(serde::Deserialize)]
struct CephDfPool {
    name: String,
    stats: CephDfStats,
}

#[derive(serde::Deserialize)]
struct CephDfStats {
    /// What can still be written, after replication. `max_avail` and not
    /// `stored`: a three-way replicated pool over 30 TiB of raw disk holds 10
    /// TiB of data, and reporting the raw number would have the scheduler
    /// place three times what fits.
    #[serde(default)]
    max_avail: u64,
    #[serde(default)]
    stored: u64,
}

/// Parse `rbd ls --long --format json` into `(resource name, gib)`.
///
/// Images whose names are not resource names are skipped rather than reported:
/// a pool may hold volumes this platform did not create, and claiming one would
/// have the model try to reconcile something nobody asked for.
pub fn parse_volumes(json: &str) -> Result<BTreeMap<String, u64>> {
    let rows: Vec<RbdImage> = serde_json::from_str(json)
        .map_err(|e| HostError::failed(format!("`rbd ls` did not answer with json: {e}")))?;
    Ok(rows
        .into_iter()
        .filter(|row| row.snapshot.is_none())
        .filter_map(|row| {
            let name = from_rbd_name(&row.image);
            ResourceName::parse(&name)
                .ok()
                .filter(|n| n.collection() == "volumes")
                .map(|_| (name, gib_of(row.size)))
        })
        .collect())
}

/// Parse `rbd snap ls <volume> --format json` for one volume.
///
/// The volume's own name is needed because RBD snapshot names are only unique
/// *within* an image, and the model's are full resource names.
pub fn parse_snapshots(volume: &str, json: &str) -> Result<BTreeMap<String, SnapshotInPool>> {
    let rows: Vec<RbdSnap> = serde_json::from_str(json)
        .map_err(|e| HostError::failed(format!("`rbd snap ls` did not answer with json: {e}")))?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                snapshot_name(volume, &row.name),
                SnapshotInPool {
                    volume: volume.to_string(),
                    gib: gib_of(row.size),
                },
            )
        })
        .collect())
}

/// Parse `ceph df --format json` for one pool's usable capacity, in GiB.
///
/// "Usable" is what is still free plus what this pool already holds — the
/// capacity of the pool as the scheduler means it, not the cluster's raw size.
pub fn parse_capacity(pool: &str, json: &str) -> Result<u64> {
    #[derive(serde::Deserialize)]
    struct Df {
        #[serde(default)]
        pools: Vec<CephDfPool>,
    }
    let df: Df = serde_json::from_str(json)
        .map_err(|e| HostError::failed(format!("`ceph df` did not answer with json: {e}")))?;
    let found = df.pools.iter().find(|p| p.name == pool).ok_or_else(|| {
        HostError::failed(format!(
            "the cluster has no pool called {pool}; `ceph osd pool ls` says what it does have"
        ))
    })?;
    Ok(gib_of(
        found.stats.max_avail.saturating_add(found.stats.stored),
    ))
}

// ---- the backend -----------------------------------------------------------

pub struct CephPool {
    config: CephConfig,
}

impl CephPool {
    pub fn new(config: CephConfig) -> Self {
        Self { config }
    }

    /// The argv for one `rbd` call, common arguments included.
    ///
    /// Public so the tests can pin it: which flags an operation carries is the
    /// part of this backend that decides whether it is correct, and it is the
    /// part that can be checked without a cluster.
    pub fn argv(&self, args: &[&str]) -> Vec<String> {
        let mut argv = self.config.common();
        argv.extend(args.iter().map(|a| a.to_string()));
        argv
    }

    async fn rbd(&self, args: &[&str]) -> Result<Vec<u8>> {
        let argv = self.argv(args);
        let output = tokio::process::Command::new(&self.config.rbd)
            .args(&argv)
            .output()
            .await
            .map_err(|e| {
                HostError::failed(format!(
                    "running `{} {}`: {e}. Is the rbd command installed?",
                    self.config.rbd,
                    argv.join(" ")
                ))
            })?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(HostError::failed(format!(
            "`{} {}` failed: {}",
            self.config.rbd,
            argv.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// `ceph df`, for the pool's capacity. A different binary from `rbd`, and
    /// the only place this backend needs it.
    async fn ceph_df(&self) -> Result<Vec<u8>> {
        let mut argv = self.config.common();
        argv.extend(["df".into(), "--format".into(), "json".into()]);
        let output = tokio::process::Command::new(&self.config.ceph)
            .args(&argv)
            .output()
            .await
            .map_err(|e| HostError::failed(format!("running `ceph df`: {e}")))?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(HostError::failed(format!(
            "`ceph df` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// Whether an image carries the protected snapshot a clone needs.
    ///
    /// Checked before cloning so the refusal names the missing act rather than
    /// echoing librbd's `error: parent snapshot must be protected`, which sends
    /// an operator looking at the volume rather than at the image.
    async fn image_is_clonable(&self, image: &str) -> Result<bool> {
        let out = self
            .rbd(&[
                "snap",
                "ls",
                &spec(&self.config.image_pool, image),
                "--format",
                "json",
            ])
            .await?;
        // Junk is an error, not "no snapshots": treating an unreadable answer as
        // an empty list would report the base snapshot absent and re-import an
        // image that is already there.
        let rows: Vec<RbdSnap> = serde_json::from_slice(&out).map_err(|e| {
            HostError::failed(format!("`rbd snap ls` did not answer with json: {e}"))
        })?;
        Ok(rows.iter().any(|s| s.name == IMAGE_BASE_SNAPSHOT))
    }

    async fn size_of(&self, image: &str) -> Result<u64> {
        let info = self.rbd(&["info", image, "--format", "json"]).await?;
        let info: RbdInfo = serde_json::from_slice(&info).map_err(|e| {
            HostError::failed(format!("`rbd info` did not answer with a size: {e}"))
        })?;
        Ok(info.size)
    }

    async fn resize(&self, image: &str, to_gib: u64) -> Result<()> {
        // `--allow-shrink` is deliberately not passed. The model refuses to
        // shrink a volume and this is the second lock on the same door: a spec
        // that somehow asked for less would have `rbd` refuse rather than
        // discard whatever is past the new end.
        self.rbd(&["resize", "--size", &format!("{to_gib}G"), image])
            .await
            .map(|_| ())
    }
}

/// A file that exists only while something is being imported.
///
/// Locked for as long, so that one an agent left behind when it was killed can
/// be told from one that another agent is filling.
struct Scratch {
    path: PathBuf,
    _locked: std::fs::File,
}

/// In the name of every [`Scratch`].
const SCRATCH: &str = ".ceph-import-";

/// Remove what agents that were killed left in `dir`.
fn remove_leftovers(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for entry in std::fs::read_dir(dir)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.contains(SCRATCH) || !name.ends_with(".raw") {
            continue;
        }
        let path = entry.path();
        let is_abandoned = std::fs::File::options()
            .write(true)
            .open(&path)
            .is_ok_and(|file| locked(&file));
        if is_abandoned && std::fs::remove_file(&path).is_ok() {
            removed.push(path);
        }
    }
    Ok(removed)
}

fn locked(file: &std::fs::File) -> bool {
    rustix::fs::flock(file, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_ok()
}

impl Scratch {
    fn create(beside: &Path) -> Result<Self> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let mut name = beside.file_name().unwrap_or_default().to_os_string();
        name.push(format!(
            "{SCRATCH}{}-{}.raw",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let path = beside.with_file_name(name);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::File::create_new(&path)
            .map_err(|e| HostError::failed(format!("creating a temporary image: {e}")))?;
        if !locked(&file) {
            tracing::warn!(path = %path.display(), "a temporary image could not be locked");
        }
        Ok(Self {
            path,
            _locked: file,
        })
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[async_trait::async_trait]
impl Storage for CephPool {
    /// `rbd export` writes the sectors out as they are.
    fn backup_format(&self) -> ImageFormat {
        ImageFormat::Raw
    }

    /// `rbd:<pool>/<image>`, which is what QEMU's rbd driver takes — not a
    /// path: nothing on this machine's filesystem is the volume.
    async fn at(&self, volume: &str) -> Option<String> {
        Some(format!("rbd:{}/{}", self.config.pool, rbd_name(volume)))
    }

    async fn observe(&self) -> Result<PoolState> {
        let listing = self
            .rbd(&["ls", "--long", "--format", "json", &self.config.pool])
            .await?;
        let volumes = parse_volumes(&String::from_utf8_lossy(&listing))?;

        // One `snap ls` per volume. A pool-wide listing would be one call, and
        // `rbd` has no such subcommand — so this is per-volume or it is nothing.
        // It is the reason this backend's observe cost grows with the pool, and
        // it is worth saying out loud rather than discovering at a thousand
        // volumes.
        let mut snapshots = BTreeMap::new();
        for volume in volumes.keys() {
            let out = self
                .rbd(&[
                    "snap",
                    "ls",
                    &spec(&self.config.pool, &rbd_name(volume)),
                    "--format",
                    "json",
                ])
                .await?;
            snapshots.extend(parse_snapshots(volume, &String::from_utf8_lossy(&out))?);
        }

        let df = self.ceph_df().await?;
        Ok(PoolState {
            volumes,
            capacity_gib: parse_capacity(&self.config.pool, &String::from_utf8_lossy(&df))?,
            backend: "ceph".to_string(),
            snapshots,
            preparing: BTreeMap::new(),
        })
    }

    async fn provision(
        &self,
        volume: &str,
        gib: u64,
        source: Origin<'_>,
        encryption_key: Option<&str>,
    ) -> Result<()> {
        if let Some(key) = encryption_key {
            // The same refusal the directory pool makes, and for the same
            // reason: RBD *can* encrypt (`rbd encryption format`), and this
            // agent still has no way to turn a KMS entry into key material.
            // Making it in plaintext and reporting it ready would be the
            // platform quietly declining to do the one thing asked of it.
            return Err(HostError::failed(format!(
                "this volume asks to be encrypted with {key}, which names an entry in the \
                 project's KMS — and there is no KMS for this pool to ask. It is refused rather \
                 than made in plaintext and reported ready."
            )));
        }
        let target = spec(&self.config.pool, &rbd_name(volume));

        if matches!(source, Origin::Blank) {
            let size = format!("{gib}G");
            return self
                .rbd(&["create", "--size", &size, &target])
                .await
                .map(|_| ());
        }
        // It has its size before it has its name: what the pool reports is whole
        // GiB, so one that is too small by less than that would not be grown
        // later.
        let unfinished = format!("{target}{IMPORTING}");
        self.clear_unfinished(volume).await?;
        match source {
            Origin::Blank => {}
            Origin::Image {
                name: image,
                stored,
                digest,
                source,
                format,
            } => {
                let parent = rbd_name(image);
                if !self.image_present(image).await? {
                    if let Some(dir) = &self.config.images {
                        crate::pool::image_on_disk(dir, image, stored, digest, source).await?;
                    }
                    // Bring it in, if this machine has the bytes. The import is
                    // idempotent and verifies the digest in the name, so doing
                    // it here is the same act an operator would have performed
                    // by hand — just at the moment somebody actually needs it,
                    // which is the only moment anybody knows they do.
                    self.bring_in(image, stored, format).await?;
                }
                // The whole point of this backend: copy-on-write, no bytes
                // moved, ready when the command returns. The clone lands in the
                // volume pool while its parent stays in the image pool.
                self.rbd(&[
                    "clone",
                    &snap_spec(&self.config.image_pool, &parent, IMAGE_BASE_SNAPSHOT),
                    &unfinished,
                ])
                .await?;
            }
            Origin::Snapshot(snapshot) => {
                let Some((from_volume, snap)) = snapshot_location(snapshot) else {
                    return Err(HostError::failed(format!(
                        "{snapshot} is not a snapshot of a volume, so there is nothing to clone \
                         it from"
                    )));
                };
                let parent = rbd_name(&from_volume);
                // A volume snapshot is not protected when it is taken — nothing
                // clones from one until somebody asks. Protecting is idempotent
                // in effect: a second attempt on an already-protected snapshot
                // is an error that means "already true", so it is not fatal.
                let _ = self
                    .rbd(&[
                        "snap",
                        "protect",
                        &snap_spec(&self.config.pool, &parent, &snap),
                    ])
                    .await;
                self.rbd(&[
                    "clone",
                    &snap_spec(&self.config.pool, &parent, &snap),
                    &unfinished,
                ])
                .await?;
            }
            // A restore: bytes from outside the cluster entirely. `rbd import`
            // creates the image from the file, which is why there is no
            // `create` before it — and does so before it has read the file, so
            // it gets its name only once it is whole.
            Origin::File(from) => {
                if !from.path.exists() {
                    return Err(HostError::failed(format!(
                        "{} is not on this machine, so nothing can be restored from it. Is \
                         the target mounted here?",
                        from.path.display()
                    )));
                }
                // Beside this machine's own images, because the target may be
                // full or read-only and the raw disk is the larger of the two.
                let beside = self
                    .scratch_dir()
                    .join(format!("restore-{}", rbd_name(volume)));
                self.import(from, &beside, &unfinished).await?;
            }
        }
        if self.size_of(&unfinished).await? < bytes_of(gib)? {
            self.resize(&unfinished, gib).await?;
        }
        self.rbd(&["mv", &unfinished, &target]).await?;
        // Says so when it is larger than asked for.
        self.grow(volume, gib).await
    }

    async fn clear_unfinished(&self, volume: &str) -> Result<()> {
        let name = format!("{}{IMPORTING}", rbd_name(volume));
        if self.is_in(&self.config.pool, &name).await? {
            self.rbd(&["rm", &spec(&self.config.pool, &name)]).await?;
        }
        Ok(())
    }

    async fn grow(&self, volume: &str, to_gib: u64) -> Result<()> {
        let target = spec(&self.config.pool, &rbd_name(volume));
        let (current, wanted) = (self.size_of(&target).await?, bytes_of(to_gib)?);
        if current == wanted {
            return Ok(());
        }
        if current > wanted {
            return Err(HostError::failed(format!(
                "{target} is already larger than the requested {to_gib} GiB; shrinking would discard data"
            )));
        }
        self.resize(&target, to_gib).await
    }

    async fn destroy(&self, volume: &str) -> Result<()> {
        // `rbd rm`, deliberately: a volume that still has clones cannot be
        // removed, and `rm` says so with `image has snapshots - not removing`.
        // That refusal is correct and this backend keeps it — the model's own
        // rule is that a volume with snapshots is not destroyed underneath them,
        // and Ceph enforcing it too means the two cannot disagree.
        self.rbd(&["rm", &spec(&self.config.pool, &rbd_name(volume))])
            .await
            .map(|_| ())
    }

    async fn copy_out(&self, volume: &str, path: &str) -> Result<u64> {
        self.export_to(&spec(&self.config.pool, &rbd_name(volume)), path)
            .await
    }

    /// From the snapshot, which RBD names with an `@`. A backup copies a
    /// moment; `rbd export` of a live image copies a smear of them.
    async fn copy_out_snapshot(&self, snapshot: &str, path: &str) -> Result<u64> {
        let Some((volume, snap)) = snapshot_location(snapshot) else {
            return Err(HostError::failed(format!(
                "{snapshot} is not a snapshot's name, so there is nothing to export"
            )));
        };
        let from = format!("{}@{snap}", spec(&self.config.pool, &rbd_name(&volume)));
        self.export_to(&from, path).await
    }

    async fn take_snapshot(&self, snapshot: &str, volume: &str) -> Result<()> {
        let Some((of_volume, snap)) = snapshot_location(snapshot) else {
            return Err(HostError::failed(format!(
                "{snapshot} is not a snapshot of a volume"
            )));
        };
        if of_volume != volume {
            // The name says one volume and the caller says another. Refusing is
            // the only safe answer: taking it under the caller's volume would
            // file a copy of the wrong disk under the right label, and the
            // model never takes a snapshot twice — so it would be wrong for ever.
            return Err(HostError::failed(format!(
                "{snapshot} names {of_volume} as its source and was asked for against {volume}"
            )));
        }
        // `rbd snap create` returns when the snapshot exists. RBD snapshots are
        // point-in-time by construction, so there is no half-written moment for
        // the pool to observe — which is what `Storage::take_snapshot` requires
        // and what the directory pool needs its rename dance to achieve.
        self.rbd(&[
            "snap",
            "create",
            &snap_spec(&self.config.pool, &rbd_name(volume), &snap),
        ])
        .await
        .map(|_| ())
    }

    async fn destroy_snapshot(&self, snapshot: &str) -> Result<()> {
        let Some((volume, snap)) = snapshot_location(snapshot) else {
            return Err(HostError::failed(format!(
                "{snapshot} is not a snapshot of a volume"
            )));
        };
        let target = snap_spec(&self.config.pool, &rbd_name(&volume), &snap);
        // Unprotect first, and ignore its failure: a snapshot nothing was ever
        // cloned from was never protected, and "it was not protected" is the
        // same outcome as "it no longer is". A snapshot that still has clones
        // fails the *remove* below, with the message that names them.
        let _ = self.rbd(&["snap", "unprotect", &target]).await;
        self.rbd(&["snap", "rm", &target]).await.map(|_| ())
    }
}

// ---- getting an image into the cluster -------------------------------------

/// Publishing an image into the cluster, so every node can clone from it.
///
/// This is the half a cloud usually calls an image service. It is small because
/// the platform's image model does the hard part already: an image is
/// **content-addressed** — its id *is* its digest — so "is this the right image"
/// is a question with an arithmetic answer rather than a registry to trust.
///
/// ## The order matters, and it is the whole of the correctness here
///
/// 1. Is it already there *and clonable*? A re-run then costs one cluster read
///    instead of hashing gigabytes.
/// 2. Hash the file and compare it against the name — before anything is
///    **written**. An image published under a name it does not match is one
///    every future volume silently inherits, and the digest is the only thing
///    that would have caught it.
/// 3. Import under a temporary name.
/// 4. Snapshot it and protect the snapshot.
/// 5. Rename into place.
///
/// Four and five are the reason for three. An image is clonable only once it has
/// a *protected* snapshot, so an agent that died between the import and the
/// protect would leave an image that exists, looks finished, and refuses every
/// clone — with an error about the parent, pointing an operator at the volume.
/// Publishing the name last means the name never exists unfinished, which is the
/// same discipline `directory_pool` gets from writing `.partial` and renaming.
impl CephPool {
    /// Where a disk is unpacked before it is imported.
    fn scratch_dir(&self) -> PathBuf {
        self.config
            .images
            .clone()
            .unwrap_or_else(std::env::temp_dir)
    }

    /// Remove the disks an agent was unpacking when it was killed. For when one
    /// starts; those another agent of this machine is filling stay.
    pub async fn remove_leftovers(&self) {
        match on_file(&self.scratch_dir(), remove_leftovers).await {
            Ok(removed) => {
                for path in removed {
                    tracing::info!(path = %path.display(), "removed what an earlier import left");
                }
            }
            Err(e) => tracing::warn!(error = %e, "could not look for what earlier imports left"),
        }
    }

    /// The image pool this publishes into.
    pub fn image_pool(&self) -> &str {
        &self.config.image_pool
    }

    /// Whether this image is already in the cluster, checked and clonable.
    ///
    /// All of it: an image that exists without its protected snapshot is not
    /// importable-as-done, it is half-imported, and reporting it present would
    /// leave it that way for ever. One without the mark was never held against
    /// its record.
    pub async fn image_present(&self, image: &str) -> Result<bool> {
        let name = rbd_name(image);
        Ok(self.is_in(&self.config.image_pool, &name).await?
            && self.image_is_clonable(&name).await?
            && self.image_is_checked(&name).await?)
    }

    async fn is_in(&self, pool: &str, name: &str) -> Result<bool> {
        let listing = self.rbd(&["ls", "--format", "json", pool]).await?;
        // Junk is an error, not "no images": an unreadable listing read as empty
        // would report the image absent and re-import it over a copy that exists.
        let names: Vec<String> = serde_json::from_slice(&listing)
            .map_err(|e| HostError::failed(format!("`rbd ls` did not answer with json: {e}")))?;
        Ok(names.iter().any(|n| n == name))
    }

    async fn image_is_checked(&self, name: &str) -> Result<bool> {
        let image = spec(&self.config.image_pool, name);
        let out = self
            .rbd(&["image-meta", "list", &image, "--format", "json"])
            .await?;
        // Nothing at all, and not `{}`, is how it says that there is none.
        if out.trim_ascii().is_empty() {
            return Ok(false);
        }
        let marks: BTreeMap<String, serde_json::Value> =
            serde_json::from_slice(&out).map_err(|e| {
                HostError::failed(format!("`rbd image-meta` did not answer with json: {e}"))
            })?;
        Ok(marks.contains_key(CHECKED))
    }

    /// Move an image out of the way of the one that replaces it.
    ///
    /// Its volumes read through it and find it under any name. Without one it is
    /// removed.
    async fn set_aside(&self, name: &str) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let aside = format!("{name}{REPLACED}-{now}");
        let pool = &self.config.image_pool;
        self.rbd(&["mv", &spec(pool, name), &spec(pool, &aside)])
            .await?;
        if self.discard_image(&aside).await.is_err() {
            tracing::info!(image = %aside, "kept, because volumes were cloned from it");
        }
        Ok(())
    }

    /// Remove an image and its base snapshot. Fails while a volume hangs off it.
    async fn discard_image(&self, name: &str) -> Result<()> {
        let base = snap_spec(&self.config.image_pool, name, IMAGE_BASE_SNAPSHOT);
        let _ = self.rbd(&["snap", "unprotect", &base]).await;
        let _ = self.rbd(&["snap", "rm", &base]).await;
        self.rbd(&["rm", &spec(&self.config.image_pool, name)])
            .await
            .map(|_| ())
    }

    /// Publish `file` as `image`, verifying it against the digest in its name.
    ///
    /// Idempotent: an image already present and clonable is left alone, so this
    /// is safe to run from a loop, a retry or an operator who is not sure.
    /// Put an image into the cluster from this machine's own copy.
    ///
    /// Refuses with the sentence the caller needs when there is nothing to
    /// import from: which image, where it was looked for, and what has to
    /// happen instead. "No protected snapshot" was true and useless — it named
    /// a Ceph concept and no action.
    async fn bring_in(&self, image: &str, stored: Option<&str>, format: ImageFormat) -> Result<()> {
        let Some(dir) = &self.config.images else {
            return Err(HostError::failed(format!(
                "{image} is not in pool {}, and this pool agent was not told where images live \
                 on this machine, so it cannot bring it in. Import it with \
                 `velstra-cloud-poolagent --import-image`.",
                self.config.image_pool
            )));
        };
        // Under the digest, which is how every node files an image: the name
        // is for people and there can be several, and the bytes have exactly
        // one identity. Handed in rather than parsed out of the name, because
        // an image named `debian-13-85a969b7` carries eight hex digits and the
        // file carries sixty-four.
        let Some(stored) = stored else {
            return Err(HostError::failed(format!(
                "{image} carries no digest this pool could read, so there is nothing to verify \
                 an import against"
            )));
        };
        let file = dir.join(stored);
        if !file.exists() {
            return Err(HostError::failed(format!(
                "{image} is not in pool {} as an image that was checked, and this machine has no copy of it at {} to import. \
                 The node agent fetches an image when a guest needs it; a volume made from one \
                 the cluster has never seen has to wait for that, or for an operator to import \
                 it.",
                self.config.image_pool,
                file.display()
            )));
        }
        // The digest that was handed in, not one parsed back out of the name.
        // `stored` is `<algorithm>-<hex>`, derived from the image's **spec** by
        // whoever knows the object; the name is for people.
        self.import_image(image, stored, &file, format).await?;
        Ok(())
    }

    /// Publish `file` into the image pool as `image`, verified against
    /// `digest`.
    ///
    /// `digest` is `<algorithm>-<hex>` — what a node files the bytes under, and
    /// what the image's `spec.digest` says. **Not** read out of `image`, which
    /// is a resource name: that is what `hostfs::digest_of`'s own doc comment
    /// says not to do, and doing it here excluded almost every image in a cell
    /// from ever reaching a Ceph pool. An image the API minted is called
    /// `debian-13-cbf3e1f5`; a capture is `<label>-sha256-<hex>`; only an
    /// image-source publish is named after its digest. Everything else was
    /// refused with "does not carry a digest in its name" — accurate,
    /// unactionable, and about a name the tenant never chose.
    pub async fn import_image(
        &self,
        image: &str,
        digest: &str,
        file: &Path,
        format: ImageFormat,
    ) -> Result<bool> {
        let image_file = Disk { path: file, format };
        let expected = crate::hostfs::digest_of(digest).ok_or_else(|| {
            HostError::failed(format!(
                "{image} carries no digest this pool can read ({digest:?}), so there is nothing \
                 to verify the bytes against. An image's identity is its digest — that is what \
                 makes it safe to clone from years later."
            ))
        })?;

        if self.image_present(image).await? {
            return Ok(false);
        }

        // First, and before a byte is written into the cluster. An image
        // published under a name it does not match is inherited by every volume
        // cloned from it, and this is the only place the mismatch is visible.
        // With the function the image commits to, not a fixed one.
        let actual = crate::hostfs::hash_file(file, expected.algorithm)
            .await
            .map_err(|e| HostError::failed(format!("hashing {}: {e}", file.display())))?;
        if actual != expected.hex {
            tracing::warn!(
                image,
                actual,
                "the bytes to import are not what the image says"
            );
            return Err(HostError::failed(format!(
                "{} is not what {image} commits to, which is {expected}. \
                 Refused: publishing it would put the wrong bytes behind a name every future \
                 volume trusts.",
                file.display()
            )));
        }

        let final_name = rbd_name(image);
        let staging = format!("{final_name}{IMPORTING}");
        let staged = spec(&self.config.image_pool, &staging);

        // A staging image from a previous attempt is exactly as unfinished as
        // this one is about to be, and removing it is safe for that reason.
        // With its snapshot, if it got that far.
        let _ = self.discard_image(&staging).await;

        check_image(image_file).await?;
        self.import(image_file, file, &staged).await?;
        self.rbd(&[
            "snap",
            "create",
            &snap_spec(&self.config.image_pool, &staging, IMAGE_BASE_SNAPSHOT),
        ])
        .await?;
        self.rbd(&[
            "snap",
            "protect",
            &snap_spec(&self.config.image_pool, &staging, IMAGE_BASE_SNAPSHOT),
        ])
        .await?;
        self.rbd(&["image-meta", "set", &staged, CHECKED, "1"])
            .await?;
        if self.is_in(&self.config.image_pool, &final_name).await? {
            self.set_aside(&final_name).await?;
        }
        // The name appears finished or not at all.
        self.rbd(&["mv", &staged, &spec(&self.config.image_pool, &final_name)])
            .await?;
        Ok(true)
    }

    /// Remove an image from the cluster.
    ///
    /// Refuses while any volume is still a clone of it, and does not offer to
    /// flatten them: flattening is a full copy per volume, so a delete that
    /// quietly did it would turn one operator's tidy-up into hours of cluster
    /// traffic and a storage bill nobody agreed to. The refusal names the
    /// children, which is what an operator needs to decide.
    pub async fn remove_image(&self, image: &str) -> Result<()> {
        let name = rbd_name(image);
        let children = self
            .rbd(&[
                "children",
                &snap_spec(&self.config.image_pool, &name, IMAGE_BASE_SNAPSHOT),
            ])
            .await
            .unwrap_or_default();
        let children = String::from_utf8_lossy(&children);
        let still: Vec<&str> = children
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if !still.is_empty() {
            return Err(HostError::failed(format!(
                "{image} is still the parent of {} volume(s) — {}{}. Removing it would make \
                 them unreadable. Flatten them first if that is really what you want; it copies \
                 every volume in full.",
                still.len(),
                still
                    .iter()
                    .take(3)
                    .map(|c| from_rbd_name(c))
                    .collect::<Vec<_>>()
                    .join(", "),
                if still.len() > 3 { ", …" } else { "" }
            )));
        }
        self.discard_image(&name).await
    }
}

impl CephPool {
    /// `rbd import` a file, as the raw disk an RBD image is.
    ///
    /// A qcow2 is converted first, into a file named after `beside` that is gone
    /// again whatever happens.
    async fn import(&self, from: Disk<'_>, beside: &Path, target: &str) -> Result<()> {
        let scratch = match from.format {
            ImageFormat::Raw => None,
            ImageFormat::Qcow2 => Some(Scratch::create(beside)?),
        };
        if let Some(raw) = &scratch {
            convert("qemu-img", from, Disk::raw(&raw.path)).await?;
        }
        let input = scratch.as_ref().map_or(from.path, |raw| raw.path.as_path());
        self.rbd(&["import", &input.to_string_lossy(), target])
            .await
            .map(|_| ())
    }

    /// `rbd export` one image or snapshot out to `path`.
    async fn export_to(&self, from: &str, path: &str) -> Result<u64> {
        // `rbd export` writes the image out as a flat file. It returns when the
        // file is written, which is what `Storage::copy_out` requires — and it
        // is written to a `.partial` first, because the name a restore will
        // read months from now must never have been on a half-written file.
        let partial = format!("{path}.partial");
        let _ = std::fs::remove_file(&partial);
        if let Some(parent) = std::path::Path::new(path).parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent).map_err(|e| {
                HostError::failed(format!("{} is not usable: {e}", parent.display()))
            })?;
        }
        if let Err(e) = self.rbd(&["export", from, &partial]).await {
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
        std::fs::rename(&partial, path).map_err(|e| {
            HostError::failed(format!(
                "{path} was exported and could not be moved into place: {e}"
            ))
        })?;
        std::fs::metadata(path)
            .map(|m| m.len())
            .map_err(|e| HostError::failed(format!("{path} was written and cannot be read: {e}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> CephPool {
        let mut config = CephConfig::new("velstra-volumes", "velstra-images");
        config.user = "client.velstra".into();
        CephPool::new(config)
    }

    /// Every resource name is somebody's to choose, also one that looks like
    /// what this pool calls an unfinished one.
    #[test]
    fn what_is_unfinished_has_a_name_no_volume_can_have() {
        let named = |image: &str| {
            let json = format!(r#"[{{"image":"{image}","size":1073741824}}]"#);
            parse_volumes(&json).unwrap().into_keys().next()
        };
        for id in ["x", "x.importing", "x.replaced-1"] {
            let volume = format!("projects/p1/volumes/{id}");
            assert_eq!(named(&rbd_name(&volume)), Some(volume.clone()));
            for suffix in [IMPORTING, REPLACED] {
                assert_eq!(named(&format!("{}{suffix}", rbd_name(&volume))), None);
            }
        }
    }

    #[test]
    fn only_a_scratch_file_nobody_fills_is_a_leftover() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("sha256-abc");
        std::fs::write(&image, b"an image").unwrap();
        let held = Scratch::create(&image).unwrap();
        let left = dir.path().join("restore-v.x.ceph-import-1-0.raw");
        std::fs::write(&left, b"half a disk").unwrap();
        assert_eq!(remove_leftovers(dir.path()).unwrap(), [left]);
        assert!(held.path.exists() && image.exists());
        let path = held.path.clone();
        drop(held);
        assert!(!path.exists());
    }

    /// A volume from an image the cluster has never been given used to fail
    /// with a sentence about a protected snapshot — true, and naming a Ceph
    /// concept rather than an action. Now the pool brings the image in from
    /// this machine's own copy, and says what to do when there is none.
    #[tokio::test]
    async fn an_image_the_cluster_lacks_is_named_along_with_where_it_was_looked_for() {
        let dir = std::env::temp_dir().join(format!("velstra-ceph-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a directory to look in");
        let mut config = CephConfig::new("v", "i");
        config.rbd = "/nonexistent/rbd".into();
        config.images = Some(dir.clone());
        let pool = CephPool::new(config);
        let hex = "b".repeat(64);
        let err = pool
            .bring_in(
                &format!("projects/p1/images/sha256-{hex}"),
                Some(&format!("sha256-{hex}")),
                ImageFormat::Raw,
            )
            .await
            .unwrap_err();
        let text = format!("{err}");
        assert!(text.contains(&format!("sha256-{hex}")), "{text}");
        assert!(text.contains("no copy of it at"), "{text}");
        // The action, not the mechanism: what has to happen for this to work.
        assert!(text.contains("node agent fetches an image"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// And a pool that was never told where images live says that, rather than
    /// looking in a directory it invented.
    #[tokio::test]
    async fn a_pool_with_no_image_directory_says_so() {
        let pool = CephPool::new(CephConfig::new("v", "i"));
        let err = pool
            .bring_in(
                &format!("images/sha256-{}", "c".repeat(64)),
                Some("sha256-c"),
                ImageFormat::Raw,
            )
            .await
            .unwrap_err();
        assert!(
            format!("{err}").contains("was not told where images live"),
            "{err}"
        );
    }

    /// An image with no readable digest cannot be published at all — and the
    /// digest is the one it *carries*, never the one in its name.
    ///
    /// The digest is the promise about the bytes. Without one there is nothing
    /// to verify against, and an image that cannot be verified is one every
    /// volume cloned from it inherits on trust.
    ///
    /// Reading it out of the resource name excluded almost every image there
    /// is: an image the API minted is called `debian-13-cbf3e1f5`, a capture is
    /// `<label>-sha256-<hex>`, and only an image-source publish is named after
    /// its digest. All of them were refused for a name the tenant never chose.
    #[tokio::test]
    async fn an_image_is_verified_against_the_digest_it_carries_not_its_name() {
        // `rbd` deliberately points at something that is not there: if this
        // reached the cluster at all, the error would be about the command
        // rather than about the digest, and that is the failure being ruled out.
        let mut config = CephConfig::new("v", "i");
        config.rbd = "/nonexistent/rbd".into();
        let pool = CephPool::new(config);

        // A readable name and a real digest beside it: this must get past the
        // check and fail on the cluster, not on the name.
        let err = pool
            .import_image(
                "projects/p1/images/debian-13-cbf3e1f5",
                &format!("sha256-{}", "a".repeat(64)),
                std::path::Path::new("/dev/null"),
                ImageFormat::Raw,
            )
            .await
            .unwrap_err();
        let text = format!("{err}");
        assert!(
            !text.contains("carries no digest"),
            "an image with a perfectly good digest was refused for its name: {text}"
        );

        // And nothing readable at all is still refused before a byte is
        // written.
        let err = pool
            .import_image(
                "projects/p1/images/ubuntu-24.04",
                "ubuntu-24.04",
                std::path::Path::new("/dev/null"),
                ImageFormat::Raw,
            )
            .await
            .unwrap_err();
        let text = format!("{err}");
        assert!(text.contains("carries no digest"), "{text}");
        assert!(
            !text.contains("rbd"),
            "it reached the cluster first: {text}"
        );
    }

    #[test]
    fn the_digest_in_a_name_is_what_an_import_verifies_against() {
        // Both spellings, because `sha256:` is what the model writes and
        // `sha256-` is what survives a resource name — and an import that
        // understood only one would refuse half the images in the cell.
        use velstra_cloud_model::images::{Algorithm, Digest};
        let hex = "a".repeat(64);
        for spelling in [
            format!("projects/p1/images/sha256:{hex}"),
            format!("projects/p1/images/sha256-{hex}"),
        ] {
            assert_eq!(
                crate::hostfs::digest_of(&spelling),
                Digest::from_hex(Algorithm::Sha256, &hex)
            );
        }
        // And a sha512, which is what Debian's images commit to. It has to come
        // back saying so: hashed as a sha256 it would never match, and the
        // import would blame the mirror.
        let long = "b".repeat(128);
        assert_eq!(
            crate::hostfs::digest_of(&format!("projects/p1/images/sha512-{long}"))
                .map(|d| d.algorithm),
            Some(Algorithm::Sha512)
        );
        // Not a digest: too short, not hex, or the wrong length for what it
        // claims to be.
        assert_eq!(
            crate::hostfs::digest_of("projects/p1/images/sha256-abc"),
            None
        );
        assert_eq!(
            crate::hostfs::digest_of(&format!("projects/p1/images/sha256-{}", "z".repeat(64))),
            None
        );
        assert_eq!(
            crate::hostfs::digest_of(&format!("projects/p1/images/sha512-{hex}")),
            None,
            "a sha512 tag over 64 hex digits is a name that contradicts itself"
        );
    }

    #[test]
    fn a_resource_name_survives_the_trip_through_rbd_and_back() {
        let name = "projects/p1/volumes/v1";
        assert_eq!(rbd_name(name), "projects~p1~volumes~v1");
        assert_eq!(from_rbd_name(&rbd_name(name)), name);
    }

    #[test]
    fn every_call_carries_the_client_it_should_run_as() {
        // A forgotten `--id` runs as `client.admin` if a keyring happens to be
        // there, which either fails confusingly or succeeds where it should not.
        let argv = pool().argv(&["ls", "velstra-volumes"]);
        assert_eq!(argv, ["--id", "velstra", "ls", "velstra-volumes"]);

        // `ceph auth` prints `client.velstra` and `rbd --id` wants `velstra`.
        // Accepting the spelling an operator copies is not laxity.
        assert_eq!(strip_client("client.velstra"), "velstra");
        assert_eq!(strip_client("velstra"), "velstra");
    }

    #[test]
    fn a_configured_conf_file_reaches_every_call() {
        let mut config = CephConfig::new("v", "i");
        config.conf = Some("/etc/ceph/other.conf".into());
        let argv = CephPool::new(config).argv(&["ls"]);
        assert_eq!(
            argv,
            ["--id", "admin", "--conf", "/etc/ceph/other.conf", "ls"]
        );
    }

    #[test]
    fn a_snapshot_is_located_by_its_name_and_nothing_else() {
        // The volume is the RBD image and the leaf is the RBD snapshot, which is
        // RBD's own model — so nothing has to be stored to find one again.
        assert_eq!(
            snapshot_location("projects/p1/volumes/v1/snapshots/nightly"),
            Some(("projects/p1/volumes/v1".into(), "nightly".into()))
        );
        // A name that is not a snapshot of a volume is refused, exactly as
        // `storage::source_volume` refuses it.
        assert_eq!(snapshot_location("projects/p1/snapshots/orphan"), None);
        assert_eq!(snapshot_location("nonsense"), None);
    }

    #[test]
    fn a_listing_becomes_volumes_and_skips_what_is_not_ours() {
        // A real pool holds things this platform did not create — another
        // tenant's, an operator's scratch image, a Cinder volume from a cluster
        // this one shares. Claiming one would have the model reconcile something
        // nobody asked for.
        let json = r#"[
            {"image":"projects~p1~volumes~v1","size":10737418240},
            {"image":"projects~p1~volumes~v2","size":1073741825},
            {"image":"somebody-elses-disk","size":1073741824},
            {"image":"projects~p1~instances~i1","size":1073741824}
        ]"#;
        let volumes = parse_volumes(json).unwrap();
        assert_eq!(volumes.len(), 2, "{volumes:?}");
        assert_eq!(volumes["projects/p1/volumes/v1"], 10);
        // Rounded **up**: one byte over 1 GiB is 2, because this number is
        // compared against what was asked for and rounding down would have the
        // model grow the volume on every pass, for ever.
        assert_eq!(volumes["projects/p1/volumes/v2"], 2);
    }

    #[test]
    fn historical_snapshot_sizes_do_not_replace_the_resized_volume() {
        // Real long listings contain the head and every snapshot, each with
        // the same image name. Listing order must not determine current size.
        let head = r#"{"image":"projects~p1~volumes~data","size":2147483648,"format":2}"#;
        let snapshot = r#"{"image":"projects~p1~volumes~data","snapshot":"before-growth","snapshot_id":3,"size":1073741824,"format":2,"protected":"false"}"#;
        for json in [
            format!("[{head},{snapshot}]"),
            format!("[{snapshot},{head}]"),
        ] {
            let volumes = parse_volumes(&json).unwrap();
            assert_eq!(volumes.len(), 1);
            assert_eq!(volumes["projects/p1/volumes/data"], 2);
        }
        assert!(parse_volumes(&format!("[{snapshot}]")).unwrap().is_empty());
    }

    #[test]
    fn snapshots_are_named_under_the_volume_they_belong_to() {
        let json = r#"[{"name":"nightly","size":10737418240},{"name":"before-upgrade","size":10737418240}]"#;
        let snaps = parse_snapshots("projects/p1/volumes/v1", json).unwrap();
        assert_eq!(snaps.len(), 2);
        let one = &snaps["projects/p1/volumes/v1/snapshots/nightly"];
        assert_eq!(one.volume, "projects/p1/volumes/v1");
        assert_eq!(one.gib, 10);
    }

    #[test]
    fn capacity_is_what_the_pool_can_hold_not_what_the_cluster_has_raw() {
        // `max_avail` is post-replication. A three-way replicated pool over 30
        // TiB of raw disk holds 10 TiB, and reporting the raw number would have
        // the scheduler place three times what fits.
        let json = r#"{"pools":[
            {"name":"velstra-volumes","stats":{"stored":107374182400,"max_avail":1073741824000}},
            {"name":"other","stats":{"stored":1,"max_avail":1}}
        ]}"#;
        // 100 GiB stored + 1000 GiB still writable.
        assert_eq!(parse_capacity("velstra-volumes", json).unwrap(), 1100);

        // A pool that is not there is an error that names how to find out what
        // is, rather than a zero the scheduler would read as "full".
        let err = parse_capacity("velstra-missing", json).unwrap_err();
        assert!(format!("{err}").contains("osd pool ls"), "{err}");
    }

    #[test]
    fn output_that_is_not_json_is_an_error_rather_than_an_empty_pool() {
        // What a permission failure, a wrong `--id` or an rbd that wrote a
        // warning to stdout looks like. Reading it as "no volumes" would have
        // the agent report an empty pool and the model provision everything in
        // it a second time.
        for junk in ["", "not json", "rbd: error opening pool"] {
            assert!(parse_volumes(junk).is_err(), "{junk:?}");
            assert!(parse_snapshots("projects/p1/volumes/v1", junk).is_err());
            assert!(parse_capacity("p", junk).is_err());
        }
    }

    #[test]
    fn a_clone_names_the_image_pool_for_its_parent_and_the_volume_pool_for_itself() {
        // The two pools are the design, so this pins that a clone crosses them
        // in the right direction. Getting it backwards makes a volume in the
        // image pool, which no quota or replication policy expects.
        assert_eq!(
            snap_spec(
                "velstra-images",
                "projects~p1~images~sha256-abc",
                IMAGE_BASE_SNAPSHOT
            ),
            "velstra-images/projects~p1~images~sha256-abc@base"
        );
        assert_eq!(
            spec("velstra-volumes", "projects~p1~volumes~v1"),
            "velstra-volumes/projects~p1~volumes~v1"
        );
    }
}
