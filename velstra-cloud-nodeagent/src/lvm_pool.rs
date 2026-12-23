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
//! ## Names
//!
//! See [`names`].

mod names;

use std::path::{Path, PathBuf};

use names::{Listing, Lv};
pub use names::{lv_name, snap_lv_name};
use velstra_cloud_model::resources::ImageFormat;

use crate::{
    disk_image::{Disk, check_image, convert, stop_conversion_to},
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
    /// Frees the extents of a volume being destroyed. Best effort — see
    /// [`LvmPool::remove`].
    pub blkdiscard: String,
    /// For writing an image into a fresh volume, and reading one out.
    pub qemu_img: String,
    /// Where verified image files live on this machine, under the same naming
    /// (`sha256-<hex>`) the node agent uses. `None` — the default — is a pool
    /// that cannot make a volume from an image and says so.
    pub images: Option<std::path::PathBuf>,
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
}

/// What a new volume starts as: `None` for a blank one.
type Content = Option<(PathBuf, ImageFormat)>;

impl LvmPool {
    pub fn new(config: LvmConfig) -> Self {
        Self { config }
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

    /// Create one logical volume of `gib`, thin if this pool has a thin pool.
    ///
    /// `--zero y --wipesignatures y` on both shapes, and they are not
    /// belt-and-braces: a volume group is reused, so the extents a new logical
    /// volume is cut from are whatever the last volume left there. `lvcreate`
    /// zeroes only the first 4 KiB by default, and the volume is handed to
    /// QEMU as a raw device — so without this a tenant reads the previous
    /// tenant's blocks straight out of their own guest. A thin volume reads as
    /// zeroes for unwritten blocks, but a thin pool's chunks are also reused,
    /// and `--zero y` is what makes that guarantee hold on reuse rather than
    /// only on a fresh pool.
    async fn create_lv(&self, lv: &str, gib: u64) -> Result<()> {
        let mut args: Vec<String> = vec![
            "--yes".into(),
            "--zero".into(),
            "y".into(),
            "--wipesignatures".into(),
            "y".into(),
            "--name".into(),
            lv.to_string(),
        ];
        args.extend(["--addtag".into(), UNFINISHED.into()]);
        match &self.config.thin_pool {
            Some(thin) => {
                args.extend([
                    "--virtualsize".into(),
                    format!("{gib}G"),
                    "--thinpool".into(),
                    format!("{}/{thin}", self.config.group),
                ]);
            }
            None => {
                args.extend([
                    "--size".into(),
                    format!("{gib}G"),
                    self.config.group.clone(),
                ]);
            }
        }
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

    /// The logical volume of a volume somebody wants to do something with.
    async fn found(&self, volume: &str) -> Result<Lv> {
        self.list()
            .await?
            .volume(volume)?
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

    /// Find what a new volume starts as.
    async fn content(&self, source: Origin<'_>) -> Result<Content> {
        let (path, format) = match source {
            Origin::Blank => {
                return Ok(None);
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
        Ok(Some((path, format)))
    }

    /// Copy the content into a volume, and let it count.
    async fn fill(&self, volume: &str, content: &Content) -> Result<()> {
        let device = self.device(&lv_name(volume));
        if let Some((path, format)) = content {
            let from = Disk {
                path,
                format: *format,
            };
            convert(&self.config.qemu_img, from, Disk::raw(Path::new(&device))).await?;
        }
        let args = ["--deltag".to_string(), UNFINISHED.into(), device];
        self.run(&self.config.lvchange, &args).await.map(|_| ())
    }

    /// Take a logical volume out of the group.
    async fn remove(&self, lv: &str) -> Result<()> {
        let device = self.device(lv);
        // Discard the extents before handing them back to the group. The
        // create path zeroes what it hands out, so this is the second half of
        // the same promise rather than the whole of it — but a discard on an
        // SSD or a thin pool actually frees the space, and on a group whose
        // next volume is created by something other than this agent it is the
        // only thing standing between two tenants.
        //
        // Best effort by design: `blkdiscard` is absent on some images and
        // refused by some devices, and a destroy that failed for want of it
        // would leak the volume for ever, which is worse. What it cannot do is
        // make the create path's zeroing optional.
        if let Err(e) = self
            .run(&self.config.blkdiscard, &["--force".into(), device.clone()])
            .await
        {
            tracing::debug!(error = %e, device = %device, "discard before remove did not run");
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

    /// End what is still written to a volume nobody has yet, and remove it.
    async fn abandon(&self, lv: &str) -> Result<()> {
        stop_conversion_to(Path::new(&self.device(lv))).await?;
        self.remove(lv).await
    }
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
        // One that an earlier life of this agent did not finish is in the way.
        self.clear_unfinished(volume).await?;
        if self.list().await?.volume(volume)?.is_some() {
            return Err(HostError::failed(format!(
                "{volume} is in this pool already"
            )));
        }
        self.create_lv(&lv, gib).await?;
        // Copying **is** part of creating it, never a step afterwards: a volume
        // that exists blank for one pass is one a guest can be started from,
        // and that guest finds an empty disk. There is no atomic "create from"
        // for a logical volume, so it is marked until it is full.
        let made = self.fill(volume, &content).await;
        if made.is_err()
            && let Err(e) = self.abandon(&lv).await
        {
            tracing::warn!(volume, error = %e, "an unfinished volume stays until the next attempt");
        }
        made
    }

    async fn clear_unfinished(&self, volume: &str) -> Result<()> {
        match self.list().await?.volume(volume)? {
            Some(lv) if lv.is_unfinished => self.abandon(&lv.name).await,
            _ => Ok(()),
        }
    }

    async fn grow(&self, volume: &str, to_gib: u64) -> Result<()> {
        let lv = self.found(volume).await?;
        let args = [
            "--size".to_string(),
            format!("{to_gib}G"),
            self.device(&lv.name),
        ];
        self.run(&self.config.lvextend, &args).await.map(|_| ())
    }

    async fn destroy(&self, volume: &str) -> Result<()> {
        let listing = self.list().await?;
        let Some(lv) = listing.volume(volume)? else {
            return Ok(());
        };
        // `lvremove` takes the snapshots of a thick volume along.
        if self.config.thin_pool.is_none() && listing.has_snapshots(&lv.name) {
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
        if self.config.thin_pool.is_none() {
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
}
