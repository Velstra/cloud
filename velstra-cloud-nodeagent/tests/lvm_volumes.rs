//! What a volume on LVM holds before anybody wrote to it, and which logical
//! volume belongs to which name.
//!
//! Needs an LVM volume group nobody else uses, with 6 GiB free, in
//! `VELSTRA_TEST_VG`, and skips without it. The tests take turns: they are
//! about which extents a volume gets.

use std::{
    io::{Seek, SeekFrom},
    os::unix::fs::FileExt,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use velstra_cloud_nodeagent::{
    disk_image::Disk,
    lvm_pool::{LvmConfig, LvmPool},
    pool::{Origin, Storage},
};

const MIB: usize = 1 << 20;
const GIB: u64 = 1 << 30;
/// What the group's extents hold before a test begins.
const EARLIER: u8 = 0xA5;

static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn done(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{program} {args:?}: {said}");
    String::from_utf8(out.stdout).unwrap()
}

struct Group {
    name: String,
    dir: tempfile::TempDir,
    _turn: tokio::sync::MutexGuard<'static, ()>,
}

impl Group {
    async fn new() -> Option<Self> {
        let Ok(name) = std::env::var("VELSTRA_TEST_VG") else {
            eprintln!("skipped: no VELSTRA_TEST_VG");
            return None;
        };
        let group = Self {
            name,
            dir: tempfile::tempdir().unwrap(),
            _turn: TURN.lock().await,
        };
        assert_eq!(group.volumes(), "", "the group is not empty");
        Some(group)
    }

    fn pool(&self) -> LvmPool {
        LvmPool::new(LvmConfig::new(&self.name))
    }

    fn volumes(&self) -> String {
        let names = ["--noheadings", "-o", "lv_name", &self.name];
        done("lvs", &names).trim().to_string()
    }

    fn device(&self, lv: &str) -> String {
        format!("/dev/{}/{lv}", self.name)
    }

    fn make(&self, lv: &str, size: &str) {
        done(
            "lvcreate",
            &["--yes", "--size", size, "--name", lv, &self.name],
        );
    }

    /// The first free extents, which the next volumes get, had something in
    /// them before.
    fn use_the_space(&self, gib: u64) {
        self.make("used", &format!("{gib}G"));
        let used = self.device("used");
        fill(&used, 0, gib * GIB);
        done("lvremove", &["--yes", &used]);
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        let _ = Command::new("lvremove")
            .args(["--yes", &self.name])
            .output();
    }
}

fn fill(device: &str, from: u64, to: u64) {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(device)
        .unwrap();
    let block = vec![EARLIER; MIB];
    for at in (from..to).step_by(MIB) {
        file.write_all_at(&block, at).unwrap();
    }
    file.sync_all().unwrap();
}

/// The first place from `from` on that is not zero, and what is there.
fn first_not_zero(device: &str, from: u64) -> Option<(u64, u8)> {
    first_in(&std::fs::File::open(device).unwrap(), from)
}

fn first_in(device: &std::fs::File, from: u64) -> Option<(u64, u8)> {
    let mut block = vec![0u8; MIB];
    let mut at = from;
    loop {
        let read = device.read_at(&mut block, at).unwrap();
        if read == 0 {
            return None;
        }
        if let Some(nth) = block[..read].iter().position(|byte| *byte != 0) {
            return Some((at + nth as u64, block[nth]));
        }
        at += read as u64;
    }
}

fn size_of(device: &str) -> u64 {
    size_in(&std::fs::File::open(device).unwrap())
}

fn size_in(mut device: &std::fs::File) -> u64 {
    device.seek(SeekFrom::End(0)).unwrap()
}

/// Ask for a volume as the pool agent does, until it is there.
async fn volume(pool: &LvmPool, name: &str, gib: u64, from: Origin<'_>) -> String {
    for _ in 0..600 {
        pool.provision(name, gib, from, None).await.unwrap();
        if pool.observe().await.unwrap().volumes.contains_key(name) {
            return pool.at(name).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("{name} is not there after two minutes");
}

async fn grown(pool: &LvmPool, name: &str, gib: u64) {
    for _ in 0..600 {
        pool.grow(name, gib).await.unwrap();
        if pool.observe().await.unwrap().volumes.get(name) == Some(&gib) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("{name} did not grow within two minutes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_volume_reads_as_zeroes_wherever_nothing_was_written() {
    let Some(group) = Group::new().await else {
        return;
    };
    let pool = group.pool();
    let mut wrong = Vec::new();

    group.use_the_space(1);
    let blank = "projects/p1/volumes/blank";
    let device = volume(&pool, blank, 1, Origin::Blank).await;
    assert_eq!(size_of(&device), GIB);
    wrong.extend(first_not_zero(&device, 0).map(|at| ("blank", at)));
    pool.destroy(blank).await.unwrap();

    // An image with a hole in it, that ends in the middle of a sector.
    let mut content = vec![0u8; 3 * MIB + 700];
    content[..MIB].fill(1);
    content[3 * MIB..].fill(2);
    let raw = group.dir.path().join("content");
    std::fs::write(&raw, &content).unwrap();
    let qcow2 = group.dir.path().join("content.qcow2");
    let (from, to) = (raw.to_str().unwrap(), qcow2.to_str().unwrap());
    done(
        "qemu-img",
        &["convert", "-f", "raw", "-O", "qcow2", from, to],
    );
    for (kind, disk) in [("raw", Disk::raw(&raw)), ("qcow2", Disk::qcow2(&qcow2))] {
        group.use_the_space(2);
        let name = format!("projects/p1/volumes/{kind}");
        let device = volume(&pool, &name, 2, Origin::File(disk)).await;
        let mut start = vec![0u8; content.len()];
        let file = std::fs::File::open(&device).unwrap();
        file.read_exact_at(&mut start, 0).unwrap();
        drop(file);
        assert!(start == content, "{kind}: not what it was made from");
        wrong.extend(first_not_zero(&device, content.len() as u64).map(|at| (kind, at)));
        pool.destroy(&name).await.unwrap();
    }

    // And one that is larger than the snapshot it is made from.
    group.use_the_space(4);
    let source = "projects/p1/volumes/source";
    let device = volume(&pool, source, 1, Origin::Blank).await;
    fill(&device, 0, GIB);
    let snapshot = format!("{source}/snapshots/s1");
    pool.take_snapshot(&snapshot, source).await.unwrap();
    let clone = "projects/p1/volumes/clone";
    let device = volume(&pool, clone, 2, Origin::Snapshot(&snapshot)).await;
    assert_eq!(first_not_zero(&device, 0), Some((0, EARLIER)));
    wrong.extend(first_not_zero(&device, GIB).map(|at| ("clone", at)));
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// Also at the moment it becomes visible, with the volume open all along.
#[tokio::test(flavor = "multi_thread")]
async fn the_space_a_volume_grows_by_reads_as_zeroes() {
    let Some(group) = Group::new().await else {
        return;
    };
    let pool = group.pool();
    let name = "projects/p1/volumes/grows";
    let device = volume(&pool, name, 1, Origin::Blank).await;
    fill(&device, 0, GIB);
    // Something in the way, so that what is added is not next to it.
    let next = "projects/p1/volumes/next";
    volume(&pool, next, 1, Origin::Blank).await;
    group.use_the_space(2);

    let is_over = AtomicBool::new(false);
    let seen = std::thread::scope(|scope| {
        let guest = scope.spawn(|| {
            let device = std::fs::File::open(&device).unwrap();
            let mut last = GIB;
            let mut seen = Vec::new();
            while !is_over.load(Ordering::Relaxed) {
                let size = size_in(&device);
                if size > last {
                    seen.push((last, size, first_in(&device, last)));
                    last = size;
                }
            }
            seen
        });
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                grown(&pool, name, 2).await;
                grown(&pool, name, 3).await;
                tokio::time::sleep(Duration::from_millis(500)).await;
            });
        });
        is_over.store(true, Ordering::Relaxed);
        guest.join().unwrap()
    });
    assert_eq!(size_of(&device), 3 * GIB);
    assert!(!seen.is_empty(), "nobody looked");
    assert!(seen.iter().all(|(.., found)| found.is_none()), "{seen:?}");
    // What was there before is what it was.
    let file = std::fs::File::open(&device).unwrap();
    let mut block = vec![0u8; MIB];
    for at in (0..GIB).step_by(MIB) {
        file.read_exact_at(&mut block, at).unwrap();
        assert!(block.iter().all(|byte| *byte == EARLIER), "changed at {at}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_thin_volume_reads_as_zeroes_wherever_nothing_was_written() {
    let Some(group) = Group::new().await else {
        return;
    };
    // As somebody may have made it, for speed.
    done(
        "lvcreate",
        &[
            "--yes",
            "--type",
            "thin-pool",
            "--zero",
            "n",
            "--size",
            "1536M",
            "--name",
            "thin",
            &group.name,
        ],
    );
    let in_pool = format!("{}/thin", group.name);
    let thin = ["--yes", "--virtualsize", "1G", "--thinpool", &in_pool];
    done("lvcreate", &[&thin[..], &["--name", "used"]].concat());
    fill(&group.device("used"), 0, GIB);
    done("lvremove", &["--yes", &group.device("used")]);

    let mut config = LvmConfig::new(&group.name);
    config.thin_pool = Some("thin".into());
    let pool = LvmPool::new(config);
    let name = "projects/p1/volumes/thin";
    let device = volume(&pool, name, 1, Origin::Blank).await;
    grown(&pool, name, 2).await;
    // A little in every chunk makes the pool hand out all of them.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&device)
        .unwrap();
    const CHUNK: u64 = 64 << 10;
    for at in (0..GIB).step_by(CHUNK as usize) {
        file.write_all_at(&[0u8; 4096], at).unwrap();
    }
    file.sync_all().unwrap();
    assert_eq!(first_not_zero(&device, 0), None);
    drop(file);
    pool.destroy(name).await.unwrap();

    // A volume from before the pool had a thin pool stays what it is.
    let name = "projects/p1/volumes/thick";
    let device = volume(&group.pool(), name, 1, Origin::Blank).await;
    group.use_the_space(1);
    grown(&pool, name, 2).await;
    assert_eq!(first_not_zero(&device, 0), None);
    let snapshot = format!("{name}/snapshots/s1");
    pool.take_snapshot(&snapshot, name).await.unwrap();
    let why = pool.grow(name, 3).await.unwrap_err().to_string();
    assert!(why.contains("snapshots"), "{why}");
    pool.destroy(name).await.unwrap_err();
    pool.destroy_snapshot(&snapshot).await.unwrap();
    pool.destroy(name).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn names_that_look_alike_are_volumes_of_their_own() {
    let Some(group) = Group::new().await else {
        return;
    };
    let pool = group.pool();
    let one = "projects/a/volumes/b-volumes-c";
    let other = "projects/a-volumes-b/volumes/c";
    for (name, mark) in [(one, b"ONE"), (other, b"TWO")] {
        pool.provision(name, 1, Origin::Blank, None).await.unwrap();
        let seen = pool.observe().await.unwrap().volumes;
        assert_eq!(seen.get(name), Some(&1), "{name} was made: {seen:?}");
        let device = std::fs::OpenOptions::new()
            .write(true)
            .open(pool.at(name).await.unwrap())
            .unwrap();
        device.write_all_at(mark, 0).unwrap();
        device.sync_all().unwrap();
        drop(device);
    }
    let snapshot = format!("{one}/snapshots/before-1");
    pool.take_snapshot(&snapshot, one).await.unwrap();
    let copies = pool.observe().await.unwrap().snapshots;
    assert_eq!(copies.get(&snapshot).map(|copy| &*copy.volume), Some(one));
    pool.destroy_snapshot(&snapshot).await.unwrap();

    pool.destroy(one).await.unwrap();
    let seen = pool.observe().await.unwrap().volumes;
    assert_eq!(seen.keys().collect::<Vec<_>>(), [other]);
    let mut mark = [0u8; 3];
    let device = std::fs::File::open(pool.at(other).await.unwrap()).unwrap();
    device.read_exact_at(&mut mark, 0).unwrap();
    assert_eq!(&mark, b"TWO");
}

/// As it goes with a large one: the pool has other things to do meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_volume_is_made_and_grown_over_several_passes() {
    let Some(group) = Group::new().await else {
        return;
    };
    let mut config = LvmConfig::new(&group.name);
    config.patience = Duration::ZERO;
    let pool = LvmPool::new(config);
    let name = "projects/p1/volumes/large";
    pool.provision(name, 1, Origin::Blank, None).await.unwrap();
    let seen = pool.observe().await.unwrap();
    assert!(!seen.volumes.contains_key(name), "it counts too early");
    assert_eq!(pool.at(name).await, None);
    volume(&pool, name, 1, Origin::Blank).await;

    // What an agent that ended in the middle was about to add.
    let left = "velstragrow+projects+p1+volumes+large";
    group.make(left, "2G");
    pool.grow(name, 2).await.unwrap();
    let seen = pool.observe().await.unwrap();
    assert_eq!(seen.volumes.get(name), Some(&1), "it is larger too early");
    grown(&pool, name, 2).await;
    assert!(!group.volumes().contains(left));

    // One that goes in the middle takes that along.
    group.make(left, "2G");
    pool.grow(name, 3).await.unwrap();
    pool.destroy(name).await.unwrap();
    pool.provision(name, 1, Origin::Blank, None).await.unwrap();
    pool.clear_unfinished(name).await.unwrap();
    assert_eq!(group.volumes(), "");
}

/// Not before it is begun and not in the middle, where its space is there already.
#[tokio::test(flavor = "multi_thread")]
async fn no_volume_is_made_from_a_copy_that_is_gone() {
    let Some(group) = Group::new().await else {
        return;
    };
    let pool = group.pool();
    let (data, restored) = ("projects/p1/volumes/data", "projects/p1/volumes/restored");
    volume(&pool, data, 1, Origin::Blank).await;
    let before = group.volumes();
    let copy = format!("{data}/snapshots/s1");
    let missing = group.dir.path().join("missing");
    let file = Origin::File(Disk::raw(&missing));
    for source in [Origin::Snapshot(&copy), file] {
        pool.provision(restored, 2, source, None).await.unwrap_err();
        assert_eq!(group.volumes(), before, "{source:?}");
    }

    let mut config = LvmConfig::new(&group.name);
    config.patience = Duration::ZERO;
    let pool = LvmPool::new(config);
    pool.take_snapshot(&copy, data).await.unwrap();
    let source = Origin::Snapshot(&copy);
    pool.provision(restored, 2, source, None).await.unwrap();
    pool.destroy_snapshot(&copy).await.unwrap();
    for _ in 0..3 {
        let why = pool.provision(restored, 2, source, None).await;
        let why = why.unwrap_err().to_string();
        assert!(why.contains(&copy), "{why}");
        let seen = pool.observe().await.unwrap();
        assert!(!seen.volumes.contains_key(restored), "it counts");
        assert_eq!(pool.at(restored).await, None);
    }
    pool.clear_unfinished(restored).await.unwrap();
    assert_eq!(group.volumes(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_empty_volume_is_made_next_to_one_of_0_1_0() {
    let Some(group) = Group::new().await else {
        return;
    };
    let pool = group.pool();
    let earlier = "velstra-projects-p1-volumes-data";
    group.make(earlier, "1G");
    fill(&group.device(earlier), 0, MIB as u64);
    let name = "projects/p1/volumes/data";
    let ours = velstra_cloud_nodeagent::lvm_pool::lv_name(name);

    let refused = pool.provision(name, 1, Origin::Blank, None).await;
    let why = refused.unwrap_err().to_string();
    assert!(why.contains(name) && why.contains("0.1.0"), "{why}");
    // Whose volume it is learns nothing about the machine.
    assert!(!why.contains(&group.name), "{why}");
    assert_eq!(group.volumes(), earlier, "nothing is made");
    assert!(pool.observe().await.unwrap().volumes.is_empty());
    volume(&pool, "projects/p1/volumes/other", 1, Origin::Blank).await;

    // As the log says.
    done("lvrename", &[&group.name, earlier, &ours]);
    assert_eq!(pool.observe().await.unwrap().volumes.get(name), Some(&1));
    let device = pool.at(name).await.unwrap();
    assert_eq!(first_not_zero(&device, 0), Some((0, EARLIER)));
}
