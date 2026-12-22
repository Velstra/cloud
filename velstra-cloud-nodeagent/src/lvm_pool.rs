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
//! LVM's name charset is `[a-zA-Z0-9+_.-]`, which excludes both `/` and the `~`
//! that [`crate::hostfs::slug`] uses everywhere else — so this backend has its
//! own spelling, with `/` becoming `-`. That is not reversible on its own
//! (`a-b` could have been `a/b` or `a-b`), so the mapping is *checked* rather
//! than inverted: a listing is matched against the volumes the pool was asked
//! about, and an LV this cell did not make is left alone rather than guessed at.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use velstra_cloud_model::meta::ResourceName;

use crate::{
    disk_image::{Disk, convert, convert_image, stop_conversion_to},
    file_calls::on_file,
    host::{HostError, Result},
    pool::{Origin, PoolState, SnapshotInPool, Storage},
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
    /// [`LvmPool::destroy`].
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

/// What `lvs` said about the volumes under one prefix, with their size in GiB.
#[derive(Debug, Default, PartialEq, Eq)]
struct Listing {
    finished: BTreeMap<String, u64>,
    unfinished: BTreeMap<String, u64>,
}

/// Read `lvs -o lv_name,lv_size,lv_tags`. The last is absent on most rows.
fn parse_listing(text: &str, prefix: &str) -> Listing {
    let mut listing = Listing::default();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(name), Some(size)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix(prefix) else {
            continue;
        };
        let bytes: u64 = size.split('.').next().unwrap_or(size).parse().unwrap_or(0);
        // Rounded up: a volume asked for as 10 GiB may sit in an extent
        // slightly larger, and reporting 9 would read as a pool that shrank
        // what somebody asked for.
        let gib = bytes.div_ceil(1 << 30);
        let is_unfinished = parts
            .next()
            .is_some_and(|tags| tags.split(',').any(|tag| tag == UNFINISHED));
        let into = if is_unfinished {
            &mut listing.unfinished
        } else {
            &mut listing.finished
        };
        into.insert(rest.replace('-', "/"), gib);
    }
    listing
}

/// A resource name as a logical volume name.
///
/// `/` becomes `-`, because LVM's charset has no `/` and no `~`. Prefixed, so
/// this cell's volumes are distinguishable from whatever else the operator keeps
/// in the same group — and so a listing can be filtered without guessing.
pub fn lv_name(resource: &str) -> String {
    format!("velstra-{}", resource.replace('/', "-"))
}

/// A snapshot's logical volume name. The same rule, under its own prefix, so a
/// listing can tell the two apart without parsing resource names back out.
pub fn snap_lv_name(resource: &str) -> String {
    format!("velstrasnap-{}", resource.replace('/', "-"))
}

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
    async fn create_lv(&self, lv: &str, gib: u64, tags: &[&str]) -> Result<()> {
        let mut args: Vec<String> = vec![
            "--yes".into(),
            "--zero".into(),
            "y".into(),
            "--wipesignatures".into(),
            "y".into(),
            "--name".into(),
            lv.to_string(),
        ];
        for tag in tags {
            args.extend(["--addtag".into(), tag.to_string()]);
        }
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

    /// `lvs`, as name/size pairs, for whatever prefix is asked for.
    ///
    /// `--units b --nosuffix` so the number is bytes and not a localised
    /// `4.00g`, which is what a report meant for people looks like and what a
    /// parser should never be handed.
    async fn list(&self, prefix: &str) -> Result<Listing> {
        let out = self
            .run(
                &self.config.lvs,
                &[
                    "--noheadings".into(),
                    "--units".into(),
                    "b".into(),
                    "--nosuffix".into(),
                    "-o".into(),
                    "lv_name,lv_size,lv_tags".into(),
                    self.config.group.clone(),
                ],
            )
            .await?;
        Ok(parse_listing(&String::from_utf8_lossy(&out), prefix))
    }

    /// Make a volume and fill it, so that it counts only once it is full.
    async fn create_filled(
        &self,
        volume: &str,
        gib: u64,
        fill: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        let lv = lv_name(volume);
        self.create_lv(&lv, gib, &[UNFINISHED]).await?;
        let filled = match fill.await {
            Ok(()) => self
                .run(
                    &self.config.lvchange,
                    &["--deltag".into(), UNFINISHED.into(), self.device(&lv)],
                )
                .await
                .map(|_| ()),
            Err(e) => Err(e),
        };
        if filled.is_err()
            && let Err(e) = self.destroy(volume).await
        {
            tracing::warn!(volume, error = %e, "an unfinished volume stays until the next attempt");
        }
        filled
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
fn usable_capacity_gib(
    free_bytes: u64,
    volume_gibs: impl Iterator<Item = u64>,
    snapshot_gibs: impl Iterator<Item = u64>,
) -> u64 {
    let mine_bytes: u64 = volume_gibs.chain(snapshot_gibs).map(|gib| gib << 30).sum();
    (free_bytes + mine_bytes) / (1 << 30)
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
    fn at(&self, volume: &str) -> Option<String> {
        Some(self.device(&lv_name(volume)))
    }

    async fn observe(&self) -> Result<PoolState> {
        let Listing {
            finished: volumes,
            unfinished,
        } = self.list("velstra-").await?;
        let raw_snapshots = self.list("velstrasnap-").await?.finished;

        let mut snapshots = BTreeMap::new();
        for (name, gib) in raw_snapshots {
            // The source is in a snapshot's identity rather than in a field, so
            // it is read back out of the name — the same rule the object model
            // applies. A volume that is not a snapshot of a volume is not
            // attributed to one.
            let Some(volume) = ResourceName::parse(&name)
                .ok()
                .and_then(|n| n.parent())
                .filter(|parent| parent.collection() == "volumes")
            else {
                continue;
            };
            snapshots.insert(
                name,
                SnapshotInPool {
                    volume: volume.to_string(),
                    gib,
                },
            );
        }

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
        let capacity_gib = usable_capacity_gib(
            free_bytes,
            // An unfinished one takes its room too, and will be this pool's.
            volumes.values().chain(unfinished.values()).copied(),
            snapshots.values().map(|s| s.gib),
        );

        Ok(PoolState {
            volumes,
            capacity_gib,
            backend: "lvm".into(),
            snapshots,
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

        // One that an earlier life of this agent did not finish is in the way.
        self.clear_unfinished(volume).await?;
        let device = self.device(&lv_name(volume));
        let onto = Disk::raw(Path::new(&device));

        // Cloning **is** creating it, never a step afterwards: a volume that
        // exists blank for one pass is one a guest can be started from, and
        // that guest finds an empty disk. There is no atomic "create from" for
        // a logical volume, so it is marked until it is full.
        match source {
            Origin::Blank => self.create_lv(&lv_name(volume), gib, &[]).await,
            // An image is a *name*, and this used to treat it as a path —
            // opening `projects/p1/images/…` as a file, which is nothing on
            // any machine. It is resolved to the file the node wrote, under
            // the image's digest.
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
                let from = crate::pool::image_on_disk(dir, name, stored, digest, source).await?;
                let image = Disk {
                    path: &from,
                    format,
                };
                let fill = convert_image(&self.config.qemu_img, image, onto);
                self.create_filled(volume, gib, fill).await
            }
            Origin::File(from) => {
                let fill = convert(&self.config.qemu_img, from, onto);
                self.create_filled(volume, gib, fill).await
            }
            Origin::Snapshot(snapshot) => {
                let from = PathBuf::from(self.device(&snap_lv_name(snapshot)));
                let fill = convert(&self.config.qemu_img, Disk::raw(&from), onto);
                self.create_filled(volume, gib, fill).await
            }
        }
    }

    async fn clear_unfinished(&self, volume: &str) -> Result<()> {
        // By the name it has in the group, because that is what is there: two
        // names that differ in a `-` and a `/` are one volume.
        let listed = lv_name(volume)["velstra-".len()..].replace('-', "/");
        if !self
            .list("velstra-")
            .await?
            .unfinished
            .contains_key(&listed)
        {
            return Ok(());
        }
        stop_conversion_to(Path::new(&self.device(&lv_name(volume)))).await?;
        self.destroy(volume).await
    }

    async fn grow(&self, volume: &str, to_gib: u64) -> Result<()> {
        self.run(
            &self.config.lvextend,
            &[
                "--size".into(),
                format!("{to_gib}G"),
                self.device(&lv_name(volume)),
            ],
        )
        .await
        .map(|_| ())
    }

    async fn destroy(&self, volume: &str) -> Result<()> {
        let device = self.device(&lv_name(volume));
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
            // Already gone is the answer, not a failure: a destroy that ran and
            // whose reply was lost must be safe to ask again, or a delete can
            // never finish.
            Err(e) if e.to_string().contains("Failed to find") => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn take_snapshot(&self, snapshot: &str, volume: &str) -> Result<()> {
        let mut args: Vec<String> = vec![
            "--yes".into(),
            "--snapshot".into(),
            "--name".into(),
            snap_lv_name(snapshot),
        ];
        // A thick snapshot needs its own space up front, and one that fills is
        // dropped by the kernel — so it is asked for at the size of its source
        // rather than at some fraction somebody guessed. A thin snapshot needs
        // no size at all and costs nothing until something is written.
        if self.config.thin_pool.is_none() {
            let sizes = self.list("velstra-").await?.finished;
            let gib = sizes.get(volume).copied().unwrap_or(1);
            args.extend(["--size".into(), format!("{gib}G")]);
        }
        args.push(self.device(&lv_name(volume)));
        self.run(&self.config.lvcreate, &args).await.map(|_| ())
    }

    async fn destroy_snapshot(&self, snapshot: &str) -> Result<()> {
        let device = self.device(&snap_lv_name(snapshot));
        match self
            .run(&self.config.lvremove, &["--yes".into(), device])
            .await
        {
            Ok(_) => Ok(()),
            Err(e) if e.to_string().contains("Failed to find") => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn copy_out(&self, volume: &str, path: &str) -> Result<u64> {
        self.copy_device_out(self.device(&lv_name(volume)), path)
            .await
    }

    /// From the snapshot's own device. A backup copies a moment, not a device
    /// a guest is still writing to.
    async fn copy_out_snapshot(&self, snapshot: &str, path: &str) -> Result<u64> {
        self.copy_device_out(self.device(&snap_lv_name(snapshot)), path)
            .await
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
    fn a_resource_name_becomes_a_name_lvm_will_take() {
        // LVM's charset is `[a-zA-Z0-9+_.-]`: no `/`, and — unlike every other
        // spelling in this codebase — no `~` either.
        let lv = lv_name("projects/p1/volumes/data");
        assert_eq!(lv, "velstra-projects-p1-volumes-data");
        assert!(
            lv.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+_.-".contains(c)),
            "{lv} holds something lvm will refuse"
        );
    }

    #[test]
    fn a_snapshot_is_told_apart_from_a_volume_by_its_prefix() {
        // Not by parsing: `velstra-projects-p1-volumes-data-nightly` could be a
        // volume called `…/data-nightly`. The prefix is what makes a listing
        // readable without guessing, which is why there are two.
        assert!(lv_name("projects/p1/volumes/data").starts_with("velstra-"));
        assert!(
            snap_lv_name("projects/p1/volumes/data/snapshots/nightly").starts_with("velstrasnap-")
        );
        assert!(!snap_lv_name("x").starts_with("velstra-"));
    }

    #[test]
    fn a_volume_that_is_not_full_yet_is_told_apart() {
        let listing = parse_listing(
            "  velstra-projects-p1-volumes-a 10737418240\n  \
             velstra-projects-p1-volumes-b 10737418241 velstra.unfinished\n  \
             velstra-projects-p1-volumes-c 1073741824 other,velstra.unfinished\n  \
             velstra-projects-p1-volumes-d 1073741824 velstra.unfinished-not\n  \
             root 1073741824\n",
            "velstra-",
        );
        let names = |of: &BTreeMap<String, u64>| of.keys().cloned().collect::<Vec<_>>();
        assert_eq!(
            names(&listing.finished),
            ["projects/p1/volumes/a", "projects/p1/volumes/d"]
        );
        assert_eq!(
            names(&listing.unfinished),
            ["projects/p1/volumes/b", "projects/p1/volumes/c"]
        );
        assert_eq!(listing.unfinished["projects/p1/volumes/b"], 11);
    }

    #[test]
    fn capacity_is_free_space_plus_what_this_pool_already_holds() {
        // A 475 GiB group with the machine's own root, home and swap filling it
        // and one 10 GiB velstra volume: free extents are 0, so what this pool
        // can hold is exactly the 10 GiB it already has. Reporting 475 was the
        // bug — the scheduler promised room every extent of which was the OS's.
        let cap = usable_capacity_gib(0, [10].into_iter(), std::iter::empty());
        assert_eq!(cap, 10);

        // A dedicated group with room to spare: free plus mine.
        let free = 100u64 << 30;
        assert_eq!(
            usable_capacity_gib(free, [20, 5].into_iter(), [2].into_iter()),
            127
        );

        // A group full of foreign volumes and none of ours holds nothing for us.
        assert_eq!(
            usable_capacity_gib(0, std::iter::empty(), std::iter::empty()),
            0
        );
    }
}
