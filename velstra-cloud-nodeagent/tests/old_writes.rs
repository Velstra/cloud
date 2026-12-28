//! What a machine keeps of a guest's last writes, and what its next guest gets.

use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};

use velstra_cloud_model::{migration::MigrationMode, throttle::Limits};
use velstra_cloud_nodeagent::{
    Boot, CloudHypervisorVmm, Layout, QemuVmm, VmRequest, Vmm, old_errors::hear,
};

const GUEST: &str = "projects/p1/instances/i1";
const VOLUME: &str = "projects/p1/volumes/data";
const TOOLS: &str = "VELSTRA_TEST_TOOLS";

/// Every way a hypervisor comes to open a disk. The volumes that arrive with a
/// guest are the agent's to hear: see `migration.rs`.
const WAYS: [&str; 5] = [
    "start",
    "start from a volume",
    "attach",
    "receive",
    "receive from a volume",
];

fn request(boot_disk: Option<String>) -> VmRequest {
    VmRequest {
        devices: Vec::new(),
        instance: GUEST.into(),
        vcpus: 1,
        memory_mib: 512,
        image: "projects/p1/images/i".into(),
        root_disk_gib: 1,
        boot_volume: boot_disk.as_ref().map(|_| VOLUME.into()),
        boot_disk,
        nics: vec![],
        cpu_baseline: None,
        machine_type: None,
        cloud_init: None,
    }
}

/// Why nothing came of it. There is no hypervisor here, so nothing ever does.
async fn refusal(hypervisor: &str, way: &str, tools: &Path, disk: &Path) -> String {
    let root = tempfile::tempdir().unwrap();
    let layout = Layout {
        run_dir: root.path().join("disks"),
        sockets_dir: Some(root.path().join("run")),
        binary: tools.join(hypervisor).display().to_string(),
        // Something to boot with, which nothing here ever reads.
        boot: Boot::Firmware(Some(tools.join("plain.raw"))),
        ..Layout::default()
    };
    let vmm: Box<dyn Vmm> = match hypervisor {
        "cloud-hypervisor" => Box::new(CloudHypervisorVmm::new(layout.clone())),
        _ => Box::new(QemuVmm::new(layout.clone())),
    };
    let own = layout.disk(GUEST);
    std::fs::create_dir_all(own.parent().unwrap()).unwrap();
    symlink(disk, &own).unwrap();
    let volume = || disk.display().to_string();
    let from_volume = way.ends_with("from a volume");
    let request = request(from_volume.then(volume));
    let done = match way.split(' ').next().unwrap() {
        "start" => vmm.start(&request).await,
        "receive" => {
            let listens = vmm
                .prepare_receiver(&request, &[], MigrationMode::Live)
                .await;
            listens.map(|_| ())
        }
        _ => {
            let at = volume();
            let opened = vmm.open_volume(GUEST, VOLUME, &at, false, Limits::default());
            opened.await.map(|_| ())
        }
    };
    done.expect_err("there is no hypervisor").to_string()
}

/// `/dev/null` cannot be synced, and it is refused for that wherever a disk is
/// opened. An ordinary file gets past it, to the hypervisor that is not there.
#[tokio::test]
async fn a_disk_is_heard_wherever_one_is_opened() {
    let Some(tools) = std::env::var_os(TOOLS).map(PathBuf::from) else {
        return again_with_tools();
    };
    let plain = tools.join("plain.raw");
    std::fs::write(&plain, [0; 4096]).unwrap();
    for hypervisor in ["cloud-hypervisor", "qemu-system-x86_64"] {
        for way in WAYS {
            const HEARD: &str = "so no guest is given it";
            let why = refusal(hypervisor, way, &tools, Path::new("/dev/null")).await;
            assert!(why.contains(HEARD), "{hypervisor}, {way}: {why}");
            let why = refusal(hypervisor, way, &tools, &plain).await;
            assert!(!why.contains(HEARD), "{hypervisor}, {way}: {why}");
        }
    }
}

/// This test in a process of its own, where systemd knows of no unit and there is
/// a hypervisor that says its version and does nothing.
fn again_with_tools() {
    let tools = tempfile::tempdir().unwrap();
    for (name, says) in [
        ("systemctl", "inactive"),
        ("cloud-hypervisor", "cloud-hypervisor v54.2"),
        ("qemu-system-x86_64", "QEMU emulator version 10.0.0"),
    ] {
        let tool = tools.path().join(name);
        std::fs::write(&tool, format!("#!/bin/sh\necho '{says}'\n")).unwrap();
        std::fs::set_permissions(&tool, PermissionsExt::from_mode(0o755)).unwrap();
    }
    let done = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_disk_is_heard_wherever_one_is_opened"])
        .env("PATH", tools.path())
        .env(TOOLS, tools.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&done.stdout);
    assert!(done.status.success(), "{said}");
    assert!(said.contains("1 passed"), "{said}");
}

/// A filesystem on a device that can be made to fail.
struct Storage {
    root: tempfile::TempDir,
    device: String,
    name: String,
    sectors: u64,
}

fn run(program: &str, args: &[&str]) -> String {
    let done = Command::new(program).args(args).output().unwrap();
    let why = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{program} {args:?}: {why}");
    String::from_utf8(done.stdout).unwrap().trim().to_string()
}

impl Storage {
    fn new() -> Self {
        const SIZE: u64 = 16 << 20;
        let root = tempfile::tempdir().unwrap();
        let image = root.path().join("device");
        File::create(&image).unwrap().set_len(SIZE).unwrap();
        let device = run("losetup", &["--find", "--show", image.to_str().unwrap()]);
        let storage = Self {
            name: format!("velstra-old-writes-{}", std::process::id()),
            sectors: SIZE / 512,
            root,
            device,
        };
        run(
            "dmsetup",
            &["create", &storage.name, "--table", &storage.table()],
        );
        let mapped = format!("/dev/mapper/{}", storage.name);
        run("mkfs.ext2", &["-q", &mapped]);
        std::fs::create_dir(storage.at("")).unwrap();
        run("mount", &[&mapped, storage.at("").to_str().unwrap()]);
        storage
    }

    fn at(&self, name: &str) -> PathBuf {
        self.root.path().join("mounted").join(name)
    }

    fn table(&self) -> String {
        format!("0 {} linear {} 0", self.sectors, self.device)
    }

    fn switch_to(&self, table: &str) {
        run("dmsetup", &["suspend", "--nolockfs", &self.name]);
        run("dmsetup", &["load", &self.name, "--table", table]);
        run("dmsetup", &["resume", &self.name]);
    }

    fn fails(&self) {
        self.switch_to(&format!("0 {} error", self.sectors));
    }

    fn works(&self) {
        self.switch_to(&self.table());
    }
}

impl Drop for Storage {
    fn drop(&mut self) {
        for (program, last) in [
            ("umount", self.at("").to_str().unwrap()),
            ("dmsetup remove", &self.name),
            ("losetup --detach", &self.device),
        ] {
            let mut words = program.split(' ');
            let _ = Command::new(words.next().unwrap())
                .args(words)
                .arg(last)
                .status();
        }
    }
}

fn begins_with(disk: &Path) -> u8 {
    let mut first = [0];
    File::open(disk)
        .unwrap()
        .read_exact_at(&mut first, 0)
        .unwrap();
    first[0]
}

/// The guest's last write fails after its VMM is gone. The kernel keeps the page
/// and the error. The next guest gets neither.
#[tokio::test]
async fn the_next_guest_begins_with_what_is_stored() {
    let on_path = |program: &&str| {
        let paths = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&paths).any(|dir| dir.join(program).is_file())
    };
    let can = std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
        && Path::new("/dev/mapper/control").exists()
        && ["dmsetup", "losetup", "mkfs.ext2", "mount"]
            .iter()
            .all(on_path);
    if !can {
        let must = std::env::var_os("VELSTRA_BLOCK_REQUIRED").is_some();
        assert!(!must, "this machine cannot make a device that fails");
        eprintln!("skipped: needs root, dmsetup, losetup and mkfs.ext2");
        return;
    }
    let storage = Storage::new();
    let (disk, broken) = (storage.at("root.raw"), storage.at("broken.raw"));
    for disk in [&disk, &broken] {
        std::fs::write(disk, vec![b's'; 1 << 20]).unwrap();
        File::open(disk).unwrap().sync_all().unwrap();
    }

    storage.fails();
    for disk in [&disk, &broken] {
        let vmm = OpenOptions::new().write(true).open(disk).unwrap();
        vmm.write_all_at(&[b'l'; 4096], 0).unwrap();
        drop(vmm);
    }
    let _ = Command::new("sync").status();
    // Still so: that is no error of an earlier guest.
    let why = hear(broken.to_str().unwrap())
        .await
        .unwrap_err()
        .to_string();
    assert!(why.contains("cannot be read"), "{why}");

    storage.works();
    assert_eq!(begins_with(&disk), b'l', "the kernel has kept the page");
    hear(disk.to_str().unwrap()).await.unwrap();
    assert_eq!(begins_with(&disk), b's');
    // What the next VMM is told at its first flush.
    let vmm = OpenOptions::new().write(true).open(&disk).unwrap();
    vmm.write_all_at(b"n", 0).unwrap();
    vmm.sync_all().unwrap();
}
