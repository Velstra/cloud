//! A disk has the content of its own file and of no other.
//!
//! Asked for on every kind of storage a disk can be on, and from every side one
//! arrives:
//!
//! * an image that names a second file is refused;
//! * a guest's own disk is what the guest wrote, whatever that looks like;
//! * an image that is recorded as raw is its bytes, whatever they look like.
//!
//! Needs `qemu-img`. LVM and Ceph take part where there is one:
//! `VELSTRA_TEST_VG` and `VELSTRA_TEST_CEPH`, as in
//! `pools_finish_what_they_start.rs`.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use velstra_cloud_model::resources::ImageFormat;
use velstra_cloud_nodeagent::{
    ceph_pool::{CephConfig, CephPool},
    directory_pool::DirectoryPool,
    hostfs::{Layout, create_disk, sha256_file},
    lvm_pool::{LvmConfig, LvmPool},
    pool::{Origin, Storage},
};

/// What is in the second file, and must not be in any disk.
const ELSEWHERE: &[u8] = b"CONTENT OF ANOTHER FILE";
const MIB: usize = 1 << 20;

fn done(program: &str, args: &[&str]) {
    let out = Command::new(program).args(args).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{program} {args:?}: {said}");
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn has(bytes: &[u8], what: &[u8]) -> bool {
    bytes.windows(what.len()).any(|part| part == what)
}

struct Cell {
    dir: tempfile::TempDir,
    pools: Vec<(&'static str, Box<dyn Storage>)>,
}

impl Cell {
    /// `None`, and said so, without `qemu-img`.
    fn new() -> Option<Self> {
        if Command::new("qemu-img").arg("--version").output().is_err() {
            eprintln!("skipped: no qemu-img on this machine");
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path().join("images");
        std::fs::create_dir_all(&images).unwrap();
        std::fs::create_dir_all(dir.path().join("pool")).unwrap();
        let mut elsewhere = vec![0u8; MIB];
        elsewhere[..ELSEWHERE.len()].copy_from_slice(ELSEWHERE);
        std::fs::write(dir.path().join("elsewhere"), elsewhere).unwrap();
        let mut pools: Vec<(&'static str, Box<dyn Storage>)> = vec![(
            "directory",
            Box::new(DirectoryPool::new(dir.path().join("pool"), &images)),
        )];
        if let Ok(group) = std::env::var("VELSTRA_TEST_VG") {
            let mut config = LvmConfig::new(&group);
            config.images = Some(images.clone());
            config.patience = std::time::Duration::from_secs(120);
            pools.push(("lvm", Box::new(LvmPool::new(config))));
        }
        if let Ok(both) = std::env::var("VELSTRA_TEST_CEPH") {
            let (volumes, of_images) = both.split_once(',').expect("two pools");
            let mut config = CephConfig::new(volumes, of_images);
            config.user = "client.admin".into();
            config.images = Some(images);
            pools.push(("ceph", Box::new(CephPool::new(config))));
        }
        Some(Self { dir, pools })
    }

    fn elsewhere(&self) -> PathBuf {
        self.dir.path().join("elsewhere")
    }

    /// A qcow2 whose content is in the second file.
    fn overlay(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        let backing = self.elsewhere();
        let args = ["create", "-q", "-f", "qcow2", "-F", "raw", "-b"];
        done(
            "qemu-img",
            &[&args[..], &[text(&backing), text(&path)]].concat(),
        );
        path
    }

    /// The other way for a qcow2 to have its content there.
    fn with_data_file(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        let data = self.dir.path().join(format!("{name}.data"));
        let options = format!("data_file={},data_file_raw=on", data.display());
        done(
            "qemu-img",
            &[
                "create",
                "-q",
                "-f",
                "qcow2",
                "-o",
                &options,
                text(&path),
                "1M",
            ],
        );
        std::fs::copy(self.elsewhere(), &data).unwrap();
        path
    }

    /// A text that describes a disk in another file.
    fn description(&self, name: &str) -> PathBuf {
        let path = self.dir.path().join(name);
        let options = ["-o", "subformat=monolithicFlat"];
        let args = ["create", "-q", "-f", "vmdk"];
        done(
            "qemu-img",
            &[&args[..], &options[..], &[text(&path), "1M"]].concat(),
        );
        // It names the other file relative to itself, and is kept in two places.
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        let flat = path.with_file_name(format!("{stem}-flat.vmdk"));
        std::fs::copy(self.elsewhere(), &flat).unwrap();
        let images = self.dir.path().join("images");
        std::fs::copy(&flat, images.join(flat.file_name().unwrap())).unwrap();
        path
    }

    /// Where a machine keeps a verified image, and what it calls it.
    async fn publish(&self, image: &Path) -> String {
        let stored = format!("sha256-{}", sha256_file(image).await.unwrap());
        let kept = self.dir.path().join("images").join(&stored);
        std::fs::copy(image, kept).unwrap();
        stored
    }

    /// The first MiB of what a guest would see at `place`.
    fn read(&self, place: &str) -> Vec<u8> {
        let raw = self.dir.path().join("read.raw");
        let _ = std::fs::remove_file(&raw);
        if let Some(image) = place.strip_prefix("rbd:") {
            done("rbd", &["export", "--no-progress", image, text(&raw)]);
        } else {
            let is_device = place.starts_with("/dev/");
            let format = if is_device { "raw" } else { "qcow2" };
            done(
                "qemu-img",
                &["convert", "-f", format, "-O", "raw", place, text(&raw)],
            );
        }
        let mut bytes = std::fs::read(raw).unwrap();
        bytes.resize(MIB, 0);
        bytes
    }

    /// The same for a backup, which is raw where the pool is Ceph.
    fn read_backup(&self, kind: &str, path: &Path) -> Vec<u8> {
        if kind == "ceph" {
            let mut bytes = std::fs::read(path).unwrap();
            bytes.truncate(MIB);
            return bytes;
        }
        self.read(text(path))
    }

    async fn root_disk(&self, image: &Path, format: ImageFormat) -> Result<Vec<u8>, String> {
        let layout = Layout {
            run_dir: self.dir.path().join("run"),
            ..Default::default()
        };
        let guest = format!("projects/p1/instances/{}", id(image));
        create_disk(&layout, &guest, 1, Some(image), format)
            .await
            .map_err(|e| e.to_string())?;
        let mut bytes = std::fs::read(layout.disk(&guest)).unwrap();
        bytes.truncate(MIB);
        Ok(bytes)
    }
}

fn id(image: &Path) -> String {
    let name = image.file_name().unwrap().to_string_lossy();
    format!("{}-{}", name.replace('.', "-"), std::process::id())
}

fn origin<'a>(name: &'a str, stored: &'a str, format: ImageFormat) -> Origin<'a> {
    Origin::Image {
        name,
        stored: Some(stored),
        digest: None,
        source: None,
        format,
    }
}

#[tokio::test]
async fn an_image_that_names_a_second_file_makes_no_disk() {
    let Some(cell) = Cell::new() else { return };
    let mut wrong = Vec::new();
    for image in [cell.overlay("overlay"), cell.with_data_file("data")] {
        if cell.root_disk(&image, ImageFormat::Qcow2).await.is_ok() {
            wrong.push(format!("root disk from {}", id(&image)));
        }
        let stored = cell.publish(&image).await;
        let name = format!("projects/p1/images/{}", id(&image));
        for (kind, pool) in &cell.pools {
            let volume = format!("projects/p1/volumes/{}", id(&image));
            let from = origin(&name, &stored, ImageFormat::Qcow2);
            if pool.provision(&volume, 1, from, None).await.is_ok() {
                wrong.push(format!("{kind} volume from {}", id(&image)));
                pool.destroy(&volume).await.unwrap();
            }
            assert!(!pool.observe().await.unwrap().volumes.contains_key(&volume));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Every copy of a guest's disk is what the guest wrote, also where that looks
/// like the start of a qcow2.
#[tokio::test]
async fn a_copy_of_a_guests_disk_is_what_the_guest_wrote() {
    let Some(cell) = Cell::new() else { return };
    let mut wrote = std::fs::read(cell.overlay("header")).unwrap();
    wrote.resize(MIB, 0);
    let written = cell.dir.path().join("written");
    std::fs::write(&written, &wrote).unwrap();
    let mut wrong = Vec::new();
    for (kind, pool) in &cell.pools {
        let volume = format!("projects/p1/volumes/guest-{}", std::process::id());
        let clone = format!("{volume}-clone");
        let snapshot = format!("{volume}/snapshots/s1");
        pool.provision(&volume, 1, Origin::Blank, None)
            .await
            .unwrap();
        let place = pool.at(&volume).await.unwrap();
        write_as_a_guest(&written, &place);

        let backup = cell.dir.path().join(format!("{kind}.backup"));
        pool.copy_out(&volume, text(&backup)).await.unwrap();
        let mut copies = vec![("backup", cell.read_backup(kind, &backup))];
        pool.take_snapshot(&snapshot, &volume).await.unwrap();
        let backup = cell.dir.path().join(format!("{kind}.snapshot"));
        pool.copy_out_snapshot(&snapshot, text(&backup))
            .await
            .unwrap();
        copies.push(("snapshot", cell.read_backup(kind, &backup)));
        pool.provision(&clone, 1, Origin::Snapshot(&snapshot), None)
            .await
            .unwrap();
        copies.push(("clone", cell.read(&pool.at(&clone).await.unwrap())));

        for (what, bytes) in copies {
            if bytes != wrote {
                let from_there = has(&bytes, ELSEWHERE);
                wrong.push(format!("{kind} {what}, from the other file: {from_there}"));
            }
        }
        pool.destroy(&clone).await.unwrap();
        pool.destroy_snapshot(&snapshot).await.unwrap();
        pool.destroy(&volume).await.unwrap();
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Onto the disk, past whatever the storage puts around it.
fn write_as_a_guest(written: &Path, place: &str) {
    if let Some(image) = place.strip_prefix("rbd:") {
        done("rbd", &["rm", "--no-progress", image]);
        done("rbd", &["import", "--no-progress", text(written), image]);
    } else {
        let is_device = place.starts_with("/dev/");
        let format = if is_device { "raw" } else { "qcow2" };
        let keep: &[&str] = if is_device { &["-n"] } else { &[] };
        let args = [&["convert"], keep, &["-f", "raw", "-O", format]].concat();
        done("qemu-img", &[&args[..], &[text(written), place]].concat());
    }
}

#[tokio::test]
async fn an_image_recorded_as_raw_is_its_bytes() {
    let Some(cell) = Cell::new() else { return };
    let image = cell.description("described.vmdk");
    // Only as far as the image goes. What a pool has behind it is a question
    // of its own.
    let expected = std::fs::read(&image).unwrap();
    let mut wrong = Vec::new();
    let root = cell.root_disk(&image, ImageFormat::Raw).await.unwrap();
    if !root.starts_with(&expected) {
        let from_there = has(&root, ELSEWHERE);
        wrong.push(format!("root disk, from the other file: {from_there}"));
    }
    let stored = cell.publish(&image).await;
    let name = format!("projects/p1/images/{}", id(&image));
    for (kind, pool) in &cell.pools {
        let volume = format!("projects/p1/volumes/{}", id(&image));
        let from = origin(&name, &stored, ImageFormat::Raw);
        if let Err(why) = pool.provision(&volume, 1, from, None).await {
            wrong.push(format!("{kind}: {why}"));
            continue;
        }
        let bytes = cell.read(&pool.at(&volume).await.unwrap());
        if !bytes.starts_with(&expected) {
            let from_there = has(&bytes, ELSEWHERE);
            wrong.push(format!("{kind}, from the other file: {from_there}"));
        }
        pool.destroy(&volume).await.unwrap();
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}
