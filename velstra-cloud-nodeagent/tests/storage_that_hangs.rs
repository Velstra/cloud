//! Storage that does not answer holds up nothing but what is on it.
//!
//! It is a FUSE filesystem that nobody serves: every call on it waits, as on a share whose
//! server went away, until its device is closed. The directory of the guest is there.

use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

use velstra_cloud_model::migration::MigrationMode;
use velstra_cloud_nodeagent::{Boot, CloudHypervisorVmm, Layout, QemuVmm, VmRequest, Vmm};

const GUEST: &str = "projects/p1/instances/i1";
const INSIDE: &str = "VELSTRA_TEST_TOOLS";

/// Far longer than any of these calls may take.
const IS_HELD_UP: Duration = Duration::from_secs(90);

/// Run this test again where it may mount, where systemd knows of no unit, and with
/// hypervisors that say their version and do nothing. True in there.
fn can_mount(test: &str) -> bool {
    if std::env::var_os(INSIDE).is_some() {
        return true;
    }
    let is_root = std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0);
    let unshare = || {
        let mut unshare = Command::new("unshare");
        if !is_root {
            unshare.args(["--user", "--map-root-user"]);
        }
        unshare.arg("--mount");
        unshare
    };
    let tools = tempfile::tempdir().unwrap();
    let mut mounts = unshare();
    mounts.args(["sh", "-c", &format!("{MOUNT} && umount -l \"$1\""), "sh"]);
    if !mounts
        .arg(tools.path())
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let must = std::env::var_os("VELSTRA_BLOCK_REQUIRED").is_some();
        assert!(!must, "this machine cannot mount storage that hangs");
        eprintln!("skipped: needs /dev/fuse, and root or user namespaces that may mount");
        return false;
    }
    for (name, says) in [
        ("systemctl", "inactive"),
        ("cloud-hypervisor", "cloud-hypervisor v54.2"),
        ("qemu-system-x86_64", "QEMU emulator version 10.0.0"),
    ] {
        let tool = tools.path().join(name);
        std::fs::write(&tool, format!("#!/bin/sh\necho '{says}'\n")).unwrap();
        std::fs::set_permissions(&tool, PermissionsExt::from_mode(0o755)).unwrap();
    }
    let path = std::env::var("PATH").unwrap_or_default();
    let status = unshare()
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env("PATH", format!("{}:{path}", tools.path().display()))
        .env(INSIDE, tools.path())
        .status()
        .unwrap();
    assert!(status.success(), "{test} failed in its namespace");
    false
}

/// Mount it on `$1`. The device stays open as long as the shell.
const MOUNT: &str = "exec 9<>/dev/fuse && \
    mount -i -t fuse -o fd=9,rootmode=40000,user_id=0,group_id=0 hangs \"$1\"";

/// Storage that hangs until this is dropped.
struct Hangs(Child);

impl Hangs {
    fn on(dir: &Path) -> Self {
        let holder = Command::new("sh")
            .args(["-c", &format!("{MOUNT} && echo mounted && read -r _"), "sh"])
            .arg(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut hangs = Self(holder);
        let mut said = String::new();
        let out = hangs.0.stdout.take().unwrap();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(out), &mut said).unwrap();
        assert_eq!(said, "mounted\n");
        hangs
    }
}

impl Drop for Hangs {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Machine {
    root: tempfile::TempDir,
    layout: Layout,
    hypervisor: &'static str,
}

impl Machine {
    fn new(hypervisor: &'static str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let layout = Layout {
            run_dir: root.path().join("disks"),
            sockets_dir: Some(root.path().join("run")),
            binary: hypervisor.into(),
            // Something to boot with, which nothing here ever reads.
            boot: Boot::Firmware(std::env::current_exe().ok()),
            ..Layout::default()
        };
        std::fs::create_dir_all(layout.dir(GUEST)).unwrap();
        Self {
            root,
            layout,
            hypervisor,
        }
    }

    fn hypervisor(&self) -> Box<dyn Vmm> {
        match self.hypervisor {
            "cloud-hypervisor" => Box::new(CloudHypervisorVmm::new(self.layout.clone())),
            _ => Box::new(QemuVmm::new(self.layout.clone())),
        }
    }

    /// What `ask` answers while the directory of the guest hangs, on a machine with a single
    /// thread for all its work. `None` if that thread was held up.
    fn says<T, F>(&self, ask: F) -> Option<T>
    where
        T: Send + 'static,
        F: AsyncFnOnce(&dyn Vmm) -> T + Send + 'static,
    {
        let hangs = Hangs::on(&self.layout.dir(GUEST));
        let vmm = self.hypervisor();
        let (answer, answers) = mpsc::channel();
        let at_work = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = answer.send(runtime.block_on(ask(vmm.as_ref())));
        });
        let said = answers.recv_timeout(IS_HELD_UP).ok();
        drop(hangs);
        at_work.join().unwrap();
        let dir = self.layout.dir(GUEST);
        let done = Command::new("umount").arg("-l").arg(&dir).status().unwrap();
        assert!(done.success(), "{}", dir.display());
        said
    }
}

fn request() -> VmRequest {
    VmRequest {
        devices: Vec::new(),
        instance: GUEST.into(),
        vcpus: 1,
        memory_mib: 512,
        image: "projects/p1/images/i".into(),
        root_disk_gib: 1,
        boot_volume: None,
        boot_disk: None,
        nics: vec![],
        cpu_baseline: None,
        machine_type: None,
        cloud_init: None,
    }
}

const HYPERVISORS: [&str; 2] = ["cloud-hypervisor", "qemu-system-x86_64"];

#[test]
fn the_place_of_a_disk_is_named_without_its_storage() {
    if !can_mount("the_place_of_a_disk_is_named_without_its_storage") {
        return;
    }
    for hypervisor in HYPERVISORS {
        let machine = Machine::new(hypervisor);
        let said = machine.says(async |vmm| vmm.disk_path(GUEST));
        let place: Option<PathBuf> = said.expect(hypervisor);
        assert_eq!(place, Some(machine.layout.disk(GUEST)), "{hypervisor}");
        assert!(place.unwrap().starts_with(machine.root.path()));
    }
}

/// And it has not been deleted then.
#[test]
fn a_delete_gives_up_on_storage_that_hangs() {
    if !can_mount("a_delete_gives_up_on_storage_that_hangs") {
        return;
    }
    for hypervisor in HYPERVISORS {
        let machine = Machine::new(hypervisor);
        let said = machine.says(async |vmm| {
            let first = vmm.delete(GUEST).await.map_err(|e| e.to_string());
            // Not once more for every pass.
            let next = vmm.delete(GUEST).await.map_err(|e| e.to_string());
            (first, next)
        });
        let (first, next) = said.expect(hypervisor);
        let (first, next) = (first.unwrap_err(), next.unwrap_err());
        assert!(first.contains("did not answer"), "{hypervisor}: {first}");
        assert!(next.contains("an earlier call"), "{hypervisor}: {next}");
    }
}

#[test]
fn whatever_is_done_to_a_guest_gives_up_on_storage_that_hangs() {
    if !can_mount("whatever_is_done_to_a_guest_gives_up_on_storage_that_hangs") {
        return;
    }
    for hypervisor in HYPERVISORS {
        for what in ["start", "receive", "make a disk", "grow"] {
            let machine = Machine::new(hypervisor);
            let said = machine.says(async move |vmm| {
                let done = match what {
                    "start" => vmm.start(&request()).await,
                    "receive" => {
                        let mode = MigrationMode::Live;
                        let listens = vmm.prepare_receiver(&request(), &[], mode).await;
                        listens.map(|_| ())
                    }
                    "make a disk" => vmm.create_disk(GUEST, 1, "", Default::default()).await,
                    _ => vmm.grow_disk(GUEST, 2).await,
                };
                done.unwrap_err().to_string()
            });
            let why = said.unwrap_or_else(|| panic!("{hypervisor}, {what}: it is held up"));
            assert!(
                why.contains("did not answer"),
                "{hypervisor}, {what}: {why}"
            );
        }
    }
}
