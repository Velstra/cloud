//! A pool that is a directory of qcow2 files.
//!
//! The first real [`Storage`]. Until this existed the only one was
//! [`crate::pool::FakePool`], so nothing anywhere provisioned a byte: a Volume
//! could be created through the API, claimed, and reported `provisioned` by a
//! backend that had put it in a `BTreeMap`.
//!
//! ## Why a directory and not LVM, ZFS or Ceph
//!
//! Because it is the one backend that needs nothing from the machine. LVM wants
//! a volume group and `CAP_SYS_ADMIN`, ZFS wants a pool and a kernel module,
//! Ceph wants a cluster — each is a better production answer and none of them
//! can be exercised on a laptop, which is how a backend goes a year without
//! anybody running it. This one needs a writable directory and `qemu-img`, and
//! it is a perfectly reasonable production choice on a node with a good local
//! filesystem underneath it.
//!
//! Everything here is done by `qemu-img` rather than by reimplementing qcow2.
//!
//! ## Nothing is ever reported half-written
//!
//! Every file is built under a `.partial` name and **renamed into place** when
//! `qemu-img` says it is finished. A rename within one directory is atomic, so
//! `observe` sees a file that is either complete or not there. This is not
//! ceremony: an agent killed during a copy would otherwise leave a truncated
//! file that reads as a finished volume — and for a *snapshot* it would be
//! permanent, because [`velstra_cloud_model::storage::reconcile_snapshot`]
//! deliberately never takes one twice.
//!
//! ## What it refuses
//!
//! A volume asking for encryption. `VolumeSpec::encryption_key` names an entry
//! in the project's KMS, there is no KMS in this codebase yet, and nothing here
//! can turn that name into key material. Making the volume in plaintext and
//! reporting it `Ready` would be the platform quietly declining to encrypt
//! something somebody asked it to encrypt, which is the one outcome worth
//! failing loudly to avoid.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

use velstra_cloud_model::meta::ResourceName;

use crate::{
    disk_image::{Disk, convert, convert_image, stop_conversion_to},
    file_calls::{ANSWERS_WITHIN, on_file},
    host::{HostError, Result},
    hostfs::{slug, unslug},
    pool::{Origin, PoolState, SnapshotInPool, Storage},
};

const GIB: u64 = 1024 * 1024 * 1024;

pub struct DirectoryPool {
    /// Volumes live here as `<slug>.qcow2`; copies live in `snapshots/`
    /// underneath it. The whole directory belongs to the platform.
    dir: PathBuf,
    /// Where an image named by a volume's `source_image` is found, under the
    /// same slugging the node agent uses for the images it publishes. A pool and
    /// a node on one machine can therefore share one directory.
    images: PathBuf,
    /// Only ever `qemu-img`, except in the tests that ask what happens when it
    /// cannot be run.
    qemu_img: String,
    /// For the calls that read or write a header. A copy has limits of its own.
    patience: Duration,
}

impl DirectoryPool {
    pub fn new(dir: impl Into<PathBuf>, images: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            images: images.into(),
            qemu_img: "qemu-img".to_string(),
            patience: ANSWERS_WITHIN,
        }
    }

    fn snapshot_dir(&self) -> PathBuf {
        self.dir.join("snapshots")
    }

    fn volume_path(&self, volume: &str) -> PathBuf {
        self.dir.join(format!("{}.qcow2", slug(volume)))
    }

    fn snapshot_path(&self, snapshot: &str) -> PathBuf {
        self.snapshot_dir()
            .join(format!("{}.qcow2", slug(snapshot)))
    }

    /// Copy one file in this pool out to `path`, as qcow2.
    async fn copy_file_out(&self, from: &std::path::Path, what: &str, path: &str) -> Result<u64> {
        if !from.exists() {
            return Err(HostError::failed(format!(
                "{what} is not in this pool, so there is nothing to copy out"
            )));
        }
        let to = std::path::Path::new(path);
        if let Some(parent) = to.parent() {
            // The target's own directory has to be there already — an agent
            // that created one could create it on the wrong machine, on a root
            // filesystem, exactly when a mount failed to come up. What is made
            // here is only the layer *inside* it that groups one cell's copies.
            if !parent.exists() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    HostError::failed(format!("{} is not usable: {e}", parent.display()))
                })?;
            }
        }
        // The same rename dance as a snapshot, for a stronger reason: this file
        // is what a restore reads, months later, from a machine that has
        // forgotten everything about today. A half-written one that carried the
        // final name would be a backup somebody trusts and cannot use.
        self.copy_as_qcow2(Disk::qcow2(from), to).await?;
        let written = std::fs::metadata(to).map(|m| m.len()).map_err(|e| {
            HostError::failed(format!(
                "{} was written and cannot be read: {e}",
                to.display()
            ))
        })?;
        Ok(written)
    }

    async fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
        let running = tokio::process::Command::new(&self.qemu_img)
            .args(args)
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(self.patience, running)
            .await
            .map_err(|_| {
                HostError::failed(format!(
                    "`qemu-img {}` did not finish within {} s; the storage may be hanging",
                    args.join(" "),
                    self.patience.as_secs()
                ))
            })?
            .map_err(|e| {
                HostError::failed(format!("running `qemu-img {}`: {e}", args.join(" ")))
            })?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(HostError::failed(format!(
            "`qemu-img {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    /// The size a guest sees, in GiB, rounded **up**.
    ///
    /// Up rather than down because the number is compared with what somebody
    /// asked for: a 100 GiB volume that read back as 99 would be grown on every
    /// pass, for ever.
    /// How big a volume is, as declared rather than as occupied.
    ///
    /// `-U` — "force share", QEMU's own name for it — and the whole pool depends
    /// on it. `qemu-img info` takes a **write** lock by default, so a volume a
    /// guest has open answers
    ///
    /// ```text
    /// Failed to get shared "write" lock
    /// Is another process using the image […]?
    /// ```
    ///
    /// and `observe` returned `Err` for the pool as a whole: "could not read this
    /// pool; doing nothing this pass", every thirty seconds, for ever. **One
    /// attached disk stopped every volume in the pool from being provisioned**,
    /// which made attaching a disk a way to take storage down for everybody in
    /// the cell.
    ///
    /// Found on a live cell within minutes of the first attach that worked. It
    /// could not have appeared before that: nothing had ever held a volume open.
    ///
    /// Reading is all this does, so sharing is not a compromise — it is what the
    /// operation actually is.
    async fn virtual_bytes(&self, file: &Path) -> Result<u64> {
        let out = self
            .run(&[
                "info",
                "-U",
                "-f",
                "qcow2",
                "--output=json",
                &file.to_string_lossy(),
            ])
            .await?;
        let info: serde_json::Value = serde_json::from_slice(&out).map_err(|e| {
            HostError::failed(format!("{}: unreadable qemu-img info: {e}", file.display()))
        })?;
        info.get("virtual-size")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                HostError::failed(format!("{}: qemu-img info said no size", file.display()))
            })
    }

    /// The same as the pool reports it, rounded up: for what it takes, and never
    /// for whether it is large enough.
    async fn virtual_gib(&self, file: &Path) -> Result<u64> {
        Ok(self.virtual_bytes(file).await?.div_ceil(GIB))
    }

    /// The qcow2 files in one directory, as resource name to path.
    ///
    /// A `.partial` is skipped by construction: it does not end in `.qcow2`.
    fn files_in(dir: &Path) -> Vec<(String, PathBuf)> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|e| {
                let path = e.path();
                let name = path.file_name()?.to_str()?;
                let stem = name.strip_suffix(".qcow2")?;
                Some((unslug(stem), path))
            })
            .collect()
    }

    /// How large the filesystem under this pool is.
    ///
    /// The bytes **available** on the filesystem behind this pool — not its
    /// total size.
    ///
    /// A pool's directory very often shares a filesystem with the operating
    /// system, and reporting the filesystem's total told the scheduler a disk
    /// was empty that the OS had half-filled. `df`'s fourth column already
    /// accounts for everything else on the filesystem, so it is the honest
    /// starting point; `observe` adds back what this pool itself holds, so that
    /// `capacity - allocated` comes back to exactly this free space.
    ///
    /// Asked of the machine, because a pool's room is not something an
    /// operator's configuration file knows. A failure here is an error rather
    /// than a zero: a pool reporting no room is a pool the scheduler will not
    /// place anything on, which is a very confident statement to make out of not
    /// knowing.
    async fn available_gib(&self) -> Result<u64> {
        let out = tokio::process::Command::new("df")
            .args(["-B1", "-P", &self.dir.to_string_lossy()])
            .output()
            .await
            .map_err(|e| {
                HostError::failed(format!("asking df about {}: {e}", self.dir.display()))
            })?;
        if !out.status.success() {
            return Err(HostError::failed(format!(
                "df could not measure {}: {}",
                self.dir.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        // `Filesystem 1-blocks Used Available Capacity Mounted` — the fourth
        // field is what is free, and a long device name can wrap the header
        // onto two lines, so the data row is found by its mount point rather
        // than by counting lines.
        let blocks = text
            .lines()
            .find_map(|line| {
                let cols: Vec<&str> = line.split_whitespace().collect();
                (cols.len() >= 4 && cols[0] != "Filesystem")
                    .then(|| cols[3].parse::<u64>().ok())
                    .flatten()
            })
            .ok_or_else(|| {
                HostError::failed(format!(
                    "df said something unreadable about {}: {text}",
                    self.dir.display()
                ))
            })?;
        Ok(blocks / GIB)
    }

    /// Build a file under a `.partial` name and move it into place only once
    /// `build` has finished with it. See the module doc.
    async fn atomically<F>(&self, final_path: &Path, build: impl FnOnce(PathBuf) -> F) -> Result<()>
    where
        F: Future<Output = Result<()>>,
    {
        let partial = final_path.with_extension("partial");
        // A partial from a previous life of this agent. Removing it is safe
        // precisely because it was never a complete anything.
        stop_conversion_to(&partial).await?;
        let _ = std::fs::remove_file(&partial);
        if let Err(e) = build(partial.clone()).await {
            let _ = std::fs::remove_file(&partial);
            return Err(e);
        }
        std::fs::rename(&partial, final_path).map_err(|e| {
            // Publication can fail even after conversion succeeded. The
            // unreferenced copy must not consume capacity until another retry.
            let _ = std::fs::remove_file(&partial);
            HostError::failed(format!(
                "{} was built and could not be moved into place: {e}",
                final_path.display()
            ))
        })
    }

    /// Copy a disk to `to`, as the qcow2 everything in this pool is.
    async fn copy_as_qcow2(&self, from: Disk<'_>, to: &Path) -> Result<()> {
        self.atomically(to, |partial| async move {
            convert(&self.qemu_img, from, Disk::qcow2(&partial)).await
        })
        .await
    }

    /// A volume made from a disk. It has its size before it has its name: what
    /// the pool reports is whole GiB, so one that is too small by less than that
    /// would not be grown later.
    async fn restore(&self, from: Disk<'_>, to: &Path, gib: u64) -> Result<()> {
        self.atomically(to, |partial| async move {
            convert(&self.qemu_img, from, Disk::qcow2(&partial)).await?;
            self.grow_file(&partial, gib).await
        })
        .await
    }

    async fn grow_file(&self, path: &Path, to_gib: u64) -> Result<()> {
        // Never smaller, and checked here as well as in the model: `qemu-img
        // resize` will happily shrink a qcow2 with `--shrink`, and without it it
        // refuses — but a backend that relied on the caller for that would be
        // one `--shrink` away from destroying a filesystem.
        let now = self.virtual_bytes(path).await?;
        if to_gib.saturating_mul(GIB) <= now {
            return Ok(());
        }
        self.run(&[
            "resize",
            "-f",
            "qcow2",
            &path.to_string_lossy(),
            &format!("{to_gib}G"),
        ])
        .await
        .map(|_| ())
    }
}

#[async_trait::async_trait]
impl Storage for DirectoryPool {
    fn directory_root(&self) -> Option<PathBuf> {
        Some(std::fs::canonicalize(&self.dir).unwrap_or_else(|_| self.dir.clone()))
    }

    async fn at(&self, volume: &str) -> Option<String> {
        Some(self.volume_path(volume).to_string_lossy().into_owned())
    }

    async fn observe(&self) -> Result<PoolState> {
        std::fs::create_dir_all(self.snapshot_dir())
            .map_err(|e| HostError::failed(format!("{} is not usable: {e}", self.dir.display())))?;

        let mut volumes = BTreeMap::new();
        for (name, path) in Self::files_in(&self.dir) {
            // One file this pool cannot measure is one volume's size unknown,
            // not a pool that cannot be read. The `?` that used to be here made
            // every volume in the pool wait on the worst file in it — and the
            // report that comes out of a failed observe is "doing nothing this
            // pass", which is a whole pool stopped by one bad object.
            match self.virtual_gib(&path).await {
                Ok(gib) => {
                    volumes.insert(name, gib);
                }
                Err(e) => tracing::warn!(
                    file = %path.display(),
                    error = %e,
                    "could not measure this volume; the rest of the pool is reported anyway"
                ),
            }
        }

        let mut snapshots = BTreeMap::new();
        for (name, path) in Self::files_in(&self.snapshot_dir()) {
            // The source is in a snapshot's identity rather than in a field, so
            // it is read back out of the name — the same rule
            // `storage::source_volume` applies to the object. A file whose name
            // is not a snapshot of a volume is not attributed to one.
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
                    gib: self.virtual_gib(&path).await?,
                },
            );
        }

        // Free space plus what this pool already holds, so the number a
        // scheduler subtracts an allocation from lands back on the free space —
        // the same accounting the LVM pool does, for the same reason: the
        // filesystem may not be this pool's alone.
        let mine_gib: u64 =
            volumes.values().sum::<u64>() + snapshots.values().map(|s| s.gib).sum::<u64>();
        Ok(PoolState {
            volumes,
            capacity_gib: self.available_gib().await? + mine_gib,
            backend: "directory".to_string(),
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
            return Err(HostError::failed(format!(
                "this volume asks to be encrypted with {key}, which names an entry in the \
                 project's KMS — and there is no KMS for this pool to ask. It is refused rather \
                 than made in plaintext and reported ready."
            )));
        }
        let path = self.volume_path(volume);
        refuse_to_replace(&path)?;

        match source {
            Origin::Blank => {
                self.atomically(&path, |partial| async move {
                    let (partial, size) = (partial.to_string_lossy(), format!("{gib}G"));
                    self.run(&["create", "-f", "qcow2", &partial, &size])
                        .await
                        .map(|_| ())
                })
                .await
            }
            // Cloning **is** creating it, never a step afterwards: a volume that
            // exists blank for one pass is one a guest can be started from, and
            // that guest finds nothing. The convert writes the partial and the
            // rename publishes it, so there is no moment at which the name exists
            // and the bytes do not.
            Origin::Image {
                name,
                stored,
                digest,
                source,
                format,
            } => {
                // By what the node calls it on disk — its digest — and not by
                // the resource name with its slashes flattened, which is what
                // this looked for and no node has ever written. A first-class
                // operation failed here every time, with a sentence naming a
                // path nothing would ever create.
                let from =
                    crate::pool::image_on_disk(&self.images, name, stored, digest, source).await?;
                let image = Disk {
                    path: &from,
                    format,
                };
                self.atomically(&path, |partial| async move {
                    convert_image(&self.qemu_img, image, Disk::qcow2(&partial)).await?;
                    self.grow_file(&partial, gib).await
                })
                .await
            }
            Origin::Snapshot(snapshot) => {
                let from = self.snapshot_path(snapshot);
                if !from.exists() {
                    return Err(HostError::failed(format!(
                        "{snapshot} is not in this pool, so nothing can be copied from it"
                    )));
                }
                // A full copy rather than a backing-file chain. A chain is
                // cheaper and makes the new volume unreadable the moment the
                // snapshot it hangs off is deleted — which the platform allows,
                // because a snapshot's own guard is about volumes it was taken
                // *from*, not volumes made from it.
                self.restore(Disk::qcow2(&from), &path, gib).await
            }
            // A restore. The same convert as a snapshot, from a file that is
            // not in this pool at all — which is the whole point of a backup,
            // and the reason the path is resolved by the agent rather than
            // guessed here.
            Origin::File(from) => {
                if !on_file(from.path, |path| Ok(path.exists())).await? {
                    return Err(HostError::failed(format!(
                        "{} is not on this machine, so nothing can be restored from it. Is \
                         the target mounted here?",
                        from.path.display()
                    )));
                }
                self.restore(from, &path, gib).await
            }
        }
    }

    async fn grow(&self, volume: &str, to_gib: u64) -> Result<()> {
        self.grow_file(&self.volume_path(volume), to_gib).await
    }

    async fn clear_unfinished(&self, volume: &str) -> Result<()> {
        let partial = self.volume_path(volume).with_extension("partial");
        if partial.exists() {
            stop_conversion_to(&partial).await?;
            std::fs::remove_file(&partial)?;
        }
        Ok(())
    }

    async fn destroy(&self, volume: &str) -> Result<()> {
        let path = self.volume_path(volume);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            // Already gone is what was wanted. The pass is level-triggered and
            // asks again on every round.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(HostError::failed(format!(
                "{} could not be removed: {e}",
                path.display()
            ))),
        }
    }

    async fn copy_out(&self, volume: &str, path: &str) -> Result<u64> {
        self.copy_file_out(&self.volume_path(volume), volume, path)
            .await
    }

    /// From a snapshot, which is what a backup copies: the snapshot is a
    /// moment, and the live volume is not.
    async fn copy_out_snapshot(&self, snapshot: &str, path: &str) -> Result<u64> {
        self.copy_file_out(&self.snapshot_path(snapshot), snapshot, path)
            .await
    }

    async fn take_snapshot(&self, snapshot: &str, volume: &str) -> Result<()> {
        let from = self.volume_path(volume);
        if !from.exists() {
            return Err(HostError::failed(format!(
                "{volume} is not in this pool, so there is nothing to copy"
            )));
        }
        std::fs::create_dir_all(self.snapshot_dir()).map_err(|e| {
            HostError::failed(format!(
                "{} is not usable: {e}",
                self.snapshot_dir().display()
            ))
        })?;
        let path = self.snapshot_path(snapshot);
        refuse_to_replace(&path)?;
        // A full copy, and the rename is what makes it exist. Anything that
        // reported a half-written copy would be reporting it for ever: the model
        // never takes a snapshot a second time, because a copy made later is a
        // copy of a different moment under a name somebody trusts.
        self.copy_as_qcow2(Disk::qcow2(&from), &path).await
    }

    async fn destroy_snapshot(&self, snapshot: &str) -> Result<()> {
        let path = self.snapshot_path(snapshot);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(HostError::failed(format!(
                "{} could not be removed: {e}",
                path.display()
            ))),
        }
    }
}

/// Volumes and snapshots are made once: what has the name already is somebody's data.
/// The copy of a backup is not one of them, it is written again until it is finished.
fn refuse_to_replace(path: &Path) -> Result<()> {
    match path.exists() {
        true => Err(HostError::failed(format!(
            "{} is there already, and is not replaced",
            path.display()
        ))),
        false => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Storage that hangs costs a pass its patience, and not the pool.
    #[tokio::test]
    async fn a_call_that_does_not_come_back_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        let hangs = dir.path().join("qemu-img");
        // Written by a shell: a file this process has open for writing cannot be
        // executed while another test forks.
        let made = std::process::Command::new("sh")
            .arg("-c")
            .arg("printf '#!/bin/sh\\nexec sleep 60\\n' > \"$0\" && chmod 755 \"$0\"")
            .arg(&hangs)
            .status()
            .unwrap();
        assert!(made.success());
        let mut pool = DirectoryPool::new(dir.path().join("pool"), dir.path());
        std::fs::create_dir_all(dir.path().join("pool")).unwrap();
        pool.qemu_img = hangs.display().to_string();
        pool.patience = Duration::from_millis(200);
        let why = pool
            .provision("projects/p1/volumes/v1", 1, Origin::Blank, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(why.contains("did not finish"), "{why}");
        assert!(pool.observe().await.unwrap().volumes.is_empty());
    }

    /// The pool's own numbers are whole GiB, so one that is too small by less
    /// than that would never be grown later.
    #[tokio::test]
    async fn a_volume_has_no_name_before_it_has_its_size() {
        if std::process::Command::new("qemu-img")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipped: needs qemu-img");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cannot_grow = dir.path().join("qemu-img");
        crate::fake::write_script(
            &cannot_grow,
            "#!/bin/sh\n[ \"$1\" = resize ] && exit 1\nexec qemu-img \"$@\"\n",
        );
        let raw = dir.path().join("one-and-a-half");
        std::fs::File::create(&raw)
            .unwrap()
            .set_len(3 << 29)
            .unwrap();
        let mut pool = DirectoryPool::new(dir.path().join("pool"), dir.path());
        std::fs::create_dir_all(&pool.dir).unwrap();
        pool.qemu_img = cannot_grow.display().to_string();
        let volume = "projects/p1/volumes/v1";
        let from = || Origin::File(Disk::raw(&raw));
        pool.provision(volume, 2, from(), None).await.unwrap_err();
        assert!(pool.observe().await.unwrap().volumes.is_empty());

        pool.qemu_img = "qemu-img".into();
        pool.provision(volume, 2, from(), None).await.unwrap();
        let path = pool.volume_path(volume);
        assert_eq!(pool.virtual_bytes(&path).await.unwrap(), 2 * GIB);
    }
}
