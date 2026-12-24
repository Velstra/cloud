//! Volumes as LVM logical volumes.
//!
//! The third backend, beside a directory of qcow2 files and Ceph RBD. It is the
//! one most single-machine estates already have: a volume group over the disks
//! that are in the box, which gives a guest a block device with no filesystem
//! and no image format between it and the disk.
//!
//! ## What a volume is here
//!
//! One logical volume per resource, in one volume group. The guest is handed the
//! device node — `/dev/<vg>/<lv>` — so there is no qcow2 layer, no host page
//! cache doubling, and no file to grow: a `lvextend` is the whole of a resize.
//!
//! ## Thin pools, and why they are asked for rather than assumed
//!
//! A **snapshot** of a thick logical volume needs its own space reserved up
//! front, and one that fills up is dropped by the kernel — a snapshot that
//! silently stops being one. A thin pool has neither problem, and its snapshots
//! cost nothing until something is written.
//!
//! So `--lvm-thin-pool` is a real question with a real consequence, and this
//! backend says which it is running rather than guessing: without one, snapshots
//! are made with an explicit size and a full one is a failure somebody sees;
//! with one, they are made thin.
//!
//! ## What is in one before anybody wrote to it
//!
//! Zeroes. The space of a new volume is cleared before it is used, where no copy
//! is going to be written: in full for a blank volume, and behind the content for
//! one made from an image, a snapshot or a backup. A volume is [`UNFINISHED`]
//! until then, and no guest gets one that is.
//!
//! A volume that grows gets new extents as well. They are cleared as a logical
//! volume of their own and only then added, so that no guest, running or not,
//! sees the larger size before the space is empty.
//!
//! A thin pool does this itself, block by block when one is first written to, as
//! long as its zeroing is on. That is looked at before a volume is made or grown.
//!
//! The other backends have nothing to clear. A directory pool, on a local
//! filesystem or NFS, holds qcow2 files, and a cluster that was never written
//! reads as zeroes. So does an object that a Ceph image does not have yet.
//!
//! ## Names
//!
//! See [`names`].

mod clearing;
mod names;

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use clearing::{Clearing, State};
use names::{Listing, Lv, growth_lv_name};
pub use names::{lv_name, snap_lv_name, volume_of};
use velstra_cloud_model::resources::ImageFormat;

use crate::{
    disk_image::{Disk, check_image, clear, convert, size_of, stop_conversion_to},
    file_calls::on_file,
    host::{HostError, Result},
    pool::{Origin, PoolState, Storage},
};

/// How to reach LVM, and what to make volumes in.
#[derive(Clone, Debug)]
pub struct LvmConfig {
    /// The volume group everything is made in. One group per pool: a pool is a
    /// place bytes go, and two groups would be two places.
    pub group: String,
    /// A thin pool inside the group, if there is one. See the module note — the
    /// difference is what a snapshot costs and how it fails.
    pub thin_pool: Option<String>,
    /// Where the tools are, for a machine that keeps them somewhere unusual.
    pub lvs: String,
    pub vgs: String,
    pub lvcreate: String,
    pub lvremove: String,
    pub lvextend: String,
    /// For taking [`UNFINISHED`] off a volume.
    pub lvchange: String,
    /// Clears the space of a new volume, and tells the device when a volume's
    /// space is not needed any more.
    pub blkdiscard: String,
    /// For writing an image into a fresh volume, and reading one out.
    pub qemu_img: String,
    /// Where verified image files live on this machine, under the same naming
    /// (`sha256-<hex>`) the node agent uses. `None` — the default — is a pool
    /// that cannot make a volume from an image and says so.
    pub images: Option<std::path::PathBuf>,
    /// How long to wait for the space of a volume to be cleared before going on
    /// with other volumes. A small one, or one on a fast disk, is there at once.
    pub patience: Duration,
}

impl LvmConfig {
    pub fn new(group: &str) -> Self {
        Self {
            group: group.to_string(),
            thin_pool: None,
            lvs: "lvs".into(),
            vgs: "vgs".into(),
            lvcreate: "lvcreate".into(),
            lvremove: "lvremove".into(),
            lvextend: "lvextend".into(),
            lvchange: "lvchange".into(),
            blkdiscard: "blkdiscard".into(),
            qemu_img: "qemu-img".into(),
            images: None,
            patience: Duration::from_secs(5),
        }
    }
}

/// On a volume from the moment it is made until its content is all there.
///
/// A logical volume exists before anything is copied into it, and an agent that
/// ends in between leaves one that looks like any other. The tag is set by
/// `lvcreate` itself, so there is no moment without it.
const UNFINISHED: &str = "velstra.unfinished";

pub struct LvmPool {
    config: LvmConfig,
    clearing: Clearing,
    has_warned_of_discard: AtomicBool,
}

/// What a new volume starts as, found and measured.
struct Content {
    /// `None` for a blank one.
    disk: Option<(PathBuf, ImageFormat)>,
    /// How much of the volume copying it writes, from the start.
    bytes: u64,
}

impl LvmPool {
    pub fn new(config: LvmConfig) -> Self {
        Self {
            config,
            clearing: Clearing::default(),
            has_warned_of_discard: AtomicBool::new(false),
        }
    }

    /// `/dev/<vg>/<lv>`, which is what a guest is handed.
    fn device(&self, lv: &str) -> String {
        format!("/dev/{}/{lv}", self.config.group)
    }

    async fn run(&self, tool: &str, args: &[String]) -> Result<Vec<u8>> {
        let output = tokio::process::Command::new(tool)
            .args(args)
            .output()
            .await
            .map_err(|e| {
                HostError::failed(format!(
                    "running `{tool} {}`: {e}. Is lvm2 installed on this machine?",
                    args.join(" ")
                ))
            })?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(HostError::failed(format!(
            "`{tool} {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// Create one logical volume, in a thin pool if one is named. It is
    /// [`UNFINISHED`] from its first moment.
    ///
    /// What `lvcreate` does here by itself is only about the first 4 KiB, so
    /// that nothing takes an earlier filesystem for this volume's.
    async fn create_lv(&self, lv: &str, bytes: u64, thin_pool: Option<&str>) -> Result<()> {
        let mut args: Vec<String> = ["--yes", "--wipesignatures", "y", "--name", lv]
            .map(String::from)
            .to_vec();
        args.extend(["--addtag".into(), UNFINISHED.into()]);
        args.extend(match thin_pool {
            Some(thin) => [
                "--virtualsize".into(),
                format!("{bytes}b"),
                "--thinpool".into(),
                format!("{}/{thin}", self.config.group),
            ]
            .to_vec(),
            None => [
                "--zero".into(),
                "y".into(),
                "--size".into(),
                format!("{bytes}b"),
                self.config.group.clone(),
            ]
            .to_vec(),
        });
        self.run(&self.config.lvcreate, &args).await.map(|_| ())
    }

    /// One report of `lvs` about `what`, without anything meant for people.
    async fn report(&self, options: &[&str], what: &str) -> Result<String> {
        let machine = [
            "--noheadings",
            "--units",
            "b",
            "--nosuffix",
            "--separator",
            names::SEPARATOR,
        ];
        let args: Vec<String> = machine
            .iter()
            .chain(options)
            .chain([&what])
            .map(|arg| arg.to_string())
            .collect();
        let out = self.run(&self.config.lvs, &args).await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    async fn list(&self) -> Result<Listing> {
        Listing::parse(
            &self
                .report(&["-o", names::COLUMNS], &self.config.group)
                .await?,
        )
    }

    /// Why no volume is made while one that 0.1.0 made has its name. What to do
    /// is for whoever runs the pool, and in its log.
    fn is_in_the_way(&self, volume: &str, earlier: &str) -> HostError {
        let group = &self.config.group;
        tracing::error!(%volume,
            "{group}/{earlier} is from 0.1.0 and may hold the data of this volume. To use it: \
             `lvrename {group} {earlier} {}`. If nobody needs it: `lvremove {group}/{earlier}`",
            lv_name(volume)
        );
        HostError::failed(format!(
            "the pool has a disk of 0.1.0 that may hold the data of {volume}, so no empty one is \
             made next to it. The log of the pool agent tells the operator what to do"
        ))
    }

    /// The logical volume of a volume somebody wants to do something with.
    async fn found(&self, volume: &str) -> Result<Lv> {
        self.list()
            .await?
            .volume(volume)
            .filter(|lv| !lv.is_unfinished)
            .cloned()
            .ok_or_else(|| HostError::failed(format!("{volume} is not in this pool")))
    }

    async fn found_snapshot(&self, snapshot: &str) -> Result<Lv> {
        self.list()
            .await?
            .snapshot(snapshot)
            .cloned()
            .ok_or_else(|| HostError::failed(format!("{snapshot} is not in this pool")))
    }

    /// Hold a thin pool to clearing its blocks before it hands them out.
    ///
    /// Turned on and not refused, because it can be while the pool is in use,
    /// and it is what a thin pool does unless somebody asked for the opposite.
    async fn ensure_thin_blocks_are_cleared(&self, thin: &str) -> Result<()> {
        let pool = format!("{}/{thin}", self.config.group);
        let is_on = async || {
            let said = self.report(&["--binary", "-o", "zero"], &pool).await?;
            Ok::<_, HostError>(said.trim() == "1")
        };
        if is_on().await? {
            return Ok(());
        }
        tracing::warn!(
            pool,
            "this thin pool hands out blocks as they are, and volumes have to begin empty: its \
             zeroing is turned on"
        );
        let args = ["--zero".to_string(), "y".into(), pool.clone()];
        self.run(&self.config.lvchange, &args).await?;
        if is_on().await? {
            return Ok(());
        }
        Err(HostError::failed(format!(
            "the thin pool {pool} does not clear its blocks before it hands them out, and \
             `lvchange --zero y {pool}` did not change that, so no volume is made in it"
        )))
    }

    /// Find what a new volume starts as.
    async fn content(&self, source: Origin<'_>) -> Result<Content> {
        let (path, format) = match source {
            Origin::Blank => {
                return Ok(Content {
                    disk: None,
                    bytes: 0,
                });
            }
            // An image is a *name*. It is resolved to the file the node wrote,
            // under the image's digest.
            Origin::Image {
                name,
                stored,
                digest,
                source,
                format,
            } => {
                let Some(dir) = &self.config.images else {
                    return Err(HostError::failed(format!(
                        "this LVM pool was not told where images live on this machine, so it \
                         cannot make a volume from {name}"
                    )));
                };
                let path = crate::pool::image_on_disk(dir, name, stored, digest, source).await?;
                let image = Disk {
                    path: &path,
                    format,
                };
                check_image(image).await?;
                (path, format)
            }
            Origin::File(from) => (from.path.to_path_buf(), from.format),
            Origin::Snapshot(snapshot) => {
                let lv = self.found_snapshot(snapshot).await?;
                (PathBuf::from(self.device(&lv.name)), ImageFormat::Raw)
            }
        };
        let bytes = size_of(Disk {
            path: &path,
            format,
        })
        .await?;
        Ok(Content {
            disk: Some((path, format)),
            bytes,
        })
    }

    /// Clear a logical volume from byte `from` on, for `volume`.
    fn begin_clearing(&self, volume: &str, lv: &str, from: u64) {
        let (blkdiscard, device) = (self.config.blkdiscard.clone(), self.device(lv));
        self.clearing.begin(volume, from, |reached| async move {
            clear(&blkdiscard, Path::new(&device), from, reached).await
        });
    }

    /// Copy the content into a volume whose space is clear, and let it count.
    async fn fill(&self, volume: &str, content: &Content) -> Result<()> {
        let device = self.device(&lv_name(volume));
        if let Some((path, format)) = &content.disk {
            let from = Disk {
                path,
                format: *format,
            };
            convert(&self.config.qemu_img, from, Disk::raw(Path::new(&device))).await?;
        }
        let args = ["--deltag".to_string(), UNFINISHED.into(), device];
        self.run(&self.config.lvchange, &args).await.map(|_| ())
    }

    /// Whether the space of a volume may be used, once its clearing has ended.
    /// `false` while that goes on.
    async fn is_clear(&self, volume: &str, content: &Content) -> Result<bool> {
        match self.clearing.state(volume, self.config.patience).await {
            State::Running => Ok(false),
            // A thin pool does it by itself.
            State::Nothing if self.config.thin_pool.is_some() => Ok(true),
            State::Nothing => Err(HostError::failed("its space was not cleared")),
            State::Ended(Ok(from)) if from == content.bytes => Ok(true),
            State::Ended(Ok(_)) => Err(HostError::failed(
                "what this volume is made from has changed its size meanwhile, so the volume is \
                 begun again",
            )),
            State::Ended(Err(why)) => Err(why),
        }
    }

    /// Take a logical volume out of the group.
    async fn remove(&self, lv: &str) -> Result<()> {
        let device = self.device(lv);
        // So that an SSD or a thin pool has the space back. Nobody relies on it:
        // a device may ignore it, and the next volume is cleared either way. A
        // removal that failed for want of it would keep the volume for ever.
        let args = ["--force".to_string(), device.clone()];
        if let Err(e) = self.run(&self.config.blkdiscard, &args).await
            && !self.has_warned_of_discard.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                group = %self.config.group,
                error = %e,
                "the device was not told that a removed volume's space is free; this is said once"
            );
        }
        match self
            .run(&self.config.lvremove, &["--yes".into(), device])
            .await
        {
            Ok(_) => Ok(()),
            // Already gone is the answer, not a failure: a removal that ran and
            // whose reply was lost must be safe to ask again, or a delete can
            // never finish.
            Err(e) if e.to_string().contains("Failed to find") => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// End what is still written to a logical volume nobody has yet, and remove
    /// it.
    async fn abandon(&self, volume: &str, lv: &str) -> Result<()> {
        self.clearing.stop(volume).await;
        stop_conversion_to(Path::new(&self.device(lv))).await?;
        self.remove(lv).await
    }

    /// The same for the space a volume was about to get.
    async fn abandon_growth(&self, volume: &str) -> Result<()> {
        let growth = growth_lv_name(volume);
        if self.list().await?.named(&growth).is_none() {
            return Ok(());
        }
        self.abandon(volume, &growth).await
    }

    /// Give a volume the extents that were cleared for it.
    ///
    /// By their place on the disk, and no others: what `lvextend` would choose
    /// by itself is any free extent.
    async fn add_cleared(&self, volume: &str) -> Result<()> {
        let growth = growth_lv_name(volume);
        let of_growth = format!("{}/{growth}", self.config.group);
        let options = ["--segments", "-o", "seg_size_pe,seg_pe_ranges"];
        let (extents, places) = parse_segments(&self.report(&options, &of_growth).await?)?;
        let lv = self.found(volume).await?;
        // The space stays in use, so nobody is told that it is free: what a disk
        // answers for space it was told that about is up to the disk.
        let keep = "devices/issue_discards=0";
        let args = ["--yes", "--config", keep, &self.device(&growth)].map(String::from);
        self.run(&self.config.lvremove, &args).await?;
        let mut args = vec![
            "--extents".to_string(),
            format!("+{extents}"),
            self.device(&lv.name),
        ];
        args.extend(places);
        self.run(&self.config.lvextend, &args).await.map(|_| ())
    }
}

/// How many extents a logical volume has, and where they are.
fn parse_segments(text: &str) -> Result<(u64, Vec<String>)> {
    let mut extents = 0;
    let mut places = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let (size, ranges) = line
            .split_once(names::SEPARATOR)
            .and_then(|(size, ranges)| Some((size.parse::<u64>().ok()?, ranges)))
            .ok_or_else(|| {
                HostError::failed(format!(
                    "lvs said nothing readable of its extents: {line:?}"
                ))
            })?;
        extents += size;
        places.extend(ranges.split_whitespace().map(str::to_string));
    }
    if extents == 0 || places.is_empty() {
        return Err(HostError::failed("lvs named no extents"));
    }
    Ok((extents, places))
}

/// What a shared volume group can hold for this pool: its free extents, plus
/// the extents this pool already occupies in it.
///
/// The second half is what makes it a number a scheduler can subtract an
/// allocation from and be right — `capacity - what velstra allocated` comes
/// back to the free space, whatever else is in the group. On a group full of
/// the operating system's own logical volumes, the free half is zero and this
/// pool's half is zero, so capacity is zero and nothing is placed there.
fn usable_capacity_gib(free_bytes: u64, taken_bytes: u64) -> u64 {
    (free_bytes + taken_bytes) >> 30
}

impl LvmPool {
    /// One numeric field of `vgs`, in bytes. A group that cannot be measured is
    /// an error and not a zero: a pool reporting no room is a pool nothing is
    /// placed on, which is a very confident thing to say out of not knowing.
    async fn vg_number(&self, field: &str) -> Result<u64> {
        let out = self
            .run(
                &self.config.vgs,
                &[
                    "--noheadings".into(),
                    "--units".into(),
                    "b".into(),
                    "--nosuffix".into(),
                    "-o".into(),
                    field.into(),
                    self.config.group.clone(),
                ],
            )
            .await?;
        String::from_utf8_lossy(&out)
            .split_whitespace()
            .next()
            .and_then(|s| s.split('.').next())
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| {
                HostError::failed(format!(
                    "vgs said nothing readable about {} of {}",
                    field, self.config.group
                ))
            })
    }
}

#[async_trait::async_trait]
impl Storage for LvmPool {
    async fn at(&self, volume: &str) -> Option<String> {
        let lv = self.found(volume).await.ok()?;
        Some(self.device(&lv.name))
    }

    async fn observe(&self) -> Result<PoolState> {
        let listing = self.list().await?;

        // What this pool can hold for the cell — **not** the group's total size.
        //
        // A volume group can be shared with things that are not this pool's: the
        // machine's own root, home and swap, most obviously, which is exactly
        // what a first install onto an existing box looks like. Reporting the
        // group's *total* size as capacity told the scheduler a 475 GiB group
        // was 475 GiB free when every extent was the operating system's, and
        // every volume creation then failed with `insufficient free space`
        // after the scheduler had already promised the room.
        //
        // So capacity is the free extents plus what this pool already occupies
        // here — the space it could hold, which is the only number a scheduler
        // can subtract an allocation from and be right. On a group full of
        // somebody else's logical volumes that is zero, and the pool says so.
        let free_bytes = self.vg_number("vg_free").await?;
        let capacity_gib = usable_capacity_gib(free_bytes, listing.bytes_taken());

        Ok(PoolState {
            volumes: listing.volumes(),
            capacity_gib,
            backend: "lvm".into(),
            snapshots: listing.snapshots(),
            preparing: self.clearing.reached(),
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
            // The same refusal the directory pool makes, for the same reason:
            // there is no KMS here to turn that name into key material, and a
            // volume made in plaintext and reported Ready would be the platform
            // quietly declining to encrypt something somebody asked it to.
            //
            // LVM *can* do this — `cryptsetup` over the LV — and when there is a
            // KMS this is where it goes.
            return Err(HostError::failed(format!(
                "this volume asks to be encrypted with {key}, which names an entry in the \
                 project's KMS — and there is no KMS for this pool to ask. It is refused rather \
                 than made in plaintext and reported ready."
            )));
        }

        // Looked at first, so that nothing is made for a source that is not
        // there or is refused.
        let content = self.content(source).await?;
        let lv = lv_name(volume);
        if !self.clearing.has(volume) {
            // One that an earlier life of this agent did not finish is in the
            // way.
            self.clear_unfinished(volume).await?;
            let there = self.list().await?;
            if there.volume(volume).is_some() {
                return Err(HostError::failed(format!(
                    "{volume} is in this pool already"
                )));
            }
            if let Some(earlier) = there.earlier(volume) {
                return Err(self.is_in_the_way(volume, &earlier.name));
            }
            let thin_pool = self.config.thin_pool.as_deref();
            if let Some(thin) = thin_pool {
                self.ensure_thin_blocks_are_cleared(thin).await?;
            }
            self.create_lv(&lv, gib << 30, thin_pool).await?;
            if thin_pool.is_none() {
                self.begin_clearing(volume, &lv, content.bytes);
            }
        }
        // Copying **is** part of creating it, never a step afterwards: a volume
        // that exists blank for one pass is one a guest can be started from,
        // and that guest finds an empty disk. There is no atomic "create from"
        // for a logical volume, so it is marked until it is full.
        let made = match self.is_clear(volume, &content).await {
            Ok(false) => return Ok(()),
            Ok(true) => self.fill(volume, &content).await,
            Err(why) => Err(why),
        };
        if made.is_err()
            && let Err(e) = self.abandon(volume, &lv).await
        {
            tracing::warn!(volume, error = %e, "an unfinished volume stays until the next attempt");
        }
        made
    }

    async fn clear_unfinished(&self, volume: &str) -> Result<()> {
        self.abandon_growth(volume).await?;
        match self.list().await?.volume(volume) {
            Some(lv) if lv.is_unfinished => self.abandon(volume, &lv.name).await,
            _ => Ok(()),
        }
    }

    async fn grow(&self, volume: &str, to_gib: u64) -> Result<()> {
        let lv = self.found(volume).await?;
        let wanted = to_gib << 30;
        // By what it is, which is not what this pool makes by now if somebody has
        // given it a thin pool since.
        if let Some(thin) = &lv.thin_pool {
            self.ensure_thin_blocks_are_cleared(thin).await?;
            let args = [
                "--size".to_string(),
                format!("{wanted}b"),
                self.device(&lv.name),
            ];
            return self.run(&self.config.lvextend, &args).await.map(|_| ());
        }
        // LVM would say so as well, after the space was cleared for nothing.
        if self.list().await?.has_snapshots(&lv.name) {
            return Err(HostError::failed(format!(
                "{volume} cannot grow while there are snapshots of it, because LVM keeps them at \
                 its size; delete them first, or keep volumes in a thin pool"
            )));
        }
        let growth = growth_lv_name(volume);
        if !self.clearing.has(volume) {
            self.abandon_growth(volume).await?;
            let Some(more) = wanted.checked_sub(lv.bytes).filter(|more| *more > 0) else {
                return Ok(());
            };
            self.create_lv(&growth, more, None).await?;
            self.begin_clearing(volume, &growth, 0);
        }
        let added = match self.clearing.state(volume, self.config.patience).await {
            State::Running => return Ok(()),
            State::Ended(Ok(_)) => self.add_cleared(volume).await,
            State::Ended(Err(why)) => Err(why),
            State::Nothing => Err(HostError::failed("the space to add was not cleared")),
        };
        if added.is_err()
            && let Err(e) = self.abandon_growth(volume).await
        {
            tracing::warn!(volume, error = %e, "the space to add stays until the next attempt");
        }
        added
    }

    async fn destroy(&self, volume: &str) -> Result<()> {
        self.abandon_growth(volume).await?;
        let listing = self.list().await?;
        let Some(lv) = listing.volume(volume) else {
            return Ok(());
        };
        // `lvremove` takes the snapshots of a thick volume along.
        if lv.thin_pool.is_none() && listing.has_snapshots(&lv.name) {
            return Err(HostError::failed(format!(
                "there are still snapshots of {volume}, and they would go with it"
            )));
        }
        self.remove(&lv.name).await
    }

    async fn take_snapshot(&self, snapshot: &str, volume: &str) -> Result<()> {
        let source = self.found(volume).await?;
        let mut args: Vec<String> = vec![
            "--yes".into(),
            "--snapshot".into(),
            "--name".into(),
            snap_lv_name(snapshot),
        ];
        // A thick snapshot needs its own space up front, and one that fills is
        // dropped by the kernel — so it is asked for at the size of its source
        // rather than at some fraction somebody guessed. What was in that space
        // before is never read: a snapshot shows its source until a block of its
        // own is written. A thin snapshot needs no size at all and costs nothing
        // until something is written.
        if source.thin_pool.is_none() {
            args.extend(["--size".into(), format!("{}b", source.bytes)]);
        }
        args.push(self.device(&source.name));
        self.run(&self.config.lvcreate, &args).await.map(|_| ())
    }

    async fn destroy_snapshot(&self, snapshot: &str) -> Result<()> {
        let Some(lv) = self.list().await?.snapshot(snapshot).cloned() else {
            return Ok(());
        };
        let args = ["--yes".to_string(), self.device(&lv.name)];
        match self.run(&self.config.lvremove, &args).await {
            Ok(_) => Ok(()),
            Err(e) if e.to_string().contains("Failed to find") => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn copy_out(&self, volume: &str, path: &str) -> Result<u64> {
        let lv = self.found(volume).await?;
        self.copy_device_out(self.device(&lv.name), path).await
    }

    /// From the snapshot's own device. A backup copies a moment, not a device
    /// a guest is still writing to.
    async fn copy_out_snapshot(&self, snapshot: &str, path: &str) -> Result<u64> {
        let lv = self.found_snapshot(snapshot).await?;
        self.copy_device_out(self.device(&lv.name), path).await
    }
}

impl LvmPool {
    /// Convert one device in this group out to `path` as qcow2.
    async fn copy_device_out(&self, from: String, path: &str) -> Result<u64> {
        let to = Path::new(path);
        // Under another name first: what a restore reads months from now must
        // never have been half a file under this one.
        let partial = PathBuf::from(format!("{path}.partial"));
        stop_conversion_to(&partial).await?;
        on_file(&partial, |partial| {
            let _ = std::fs::remove_file(partial);
            Ok(())
        })
        .await?;
        on_file(to, |to| {
            if let Some(parent) = to.parent()
                && !parent.exists()
            {
                std::fs::create_dir_all(parent).map_err(|e| {
                    HostError::failed(format!("{} is not usable: {e}", parent.display()))
                })?;
            }
            Ok(())
        })
        .await?;
        // Out as qcow2, not raw: a backup of a 500 GiB volume holding 4 GiB of
        // data should cost 4 GiB on the target, and a raw copy of a block device
        // costs all of it.
        convert(
            &self.config.qemu_img,
            Disk::raw(Path::new(&from)),
            Disk::qcow2(&partial),
        )
        .await?;
        on_file(to, move |to| {
            std::fs::rename(&partial, to)
                .and_then(|()| std::fs::metadata(to))
                .map(|m| m.len())
                .map_err(|e| HostError::failed(format!("reading back {}: {e}", to.display())))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_is_free_space_plus_what_this_pool_already_holds() {
        // A 475 GiB group with the machine's own root, home and swap filling it
        // and one 10 GiB velstra volume: free extents are 0, so what this pool
        // can hold is exactly the 10 GiB it already has. Reporting 475 was the
        // bug — the scheduler promised room every extent of which was the OS's.
        const GIB: u64 = 1 << 30;
        assert_eq!(usable_capacity_gib(0, 10 * GIB), 10);
        // A dedicated group with room to spare: free plus mine.
        assert_eq!(usable_capacity_gib(100 * GIB, 27 * GIB), 127);
        // A group full of foreign volumes and none of ours holds nothing for us.
        assert_eq!(usable_capacity_gib(0, 0), 0);
    }

    #[test]
    fn extents_are_named_by_their_place() {
        let (extents, places) =
            parse_segments("  128|/dev/sda1:256-383\n  2|/dev/sda1:0-0 /dev/sdb:7-7\n").unwrap();
        assert_eq!(extents, 130);
        assert_eq!(
            places,
            ["/dev/sda1:256-383", "/dev/sda1:0-0", "/dev/sdb:7-7"]
        );
        for unreadable in ["", "x|/dev/sda1:0-1", "128", "128|"] {
            parse_segments(unreadable).unwrap_err();
        }
    }
}
