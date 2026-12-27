//! A QEMU guest is moved while it runs, from one real QEMU to another on this
//! machine, with volumes that were attached to it while it ran.
//!
//! Needs root, systemd, `/dev/kvm`, `/dev/vhost-vsock` and
//! `qemu-system-x86_64`, and a guest in `VELSTRA_TEST_GUEST` as in
//! `guests_use_every_pool.rs`. It says so when it is skipped.

use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use velstra_cloud_model::{
    migration::MigrationMode,
    resources::{ImageFormat, InstanceState},
};
use velstra_cloud_nodeagent::{
    Boot, Layout, QemuVmm, Scope, VmRequest, Vmm, host::Transfer, hostfs::unit_slug,
};

const GUEST: &str = "projects/p1/instances/qmove1";
const FIRST: &str = "projects/p1/volumes/first";
const SECOND: &str = "projects/p1/volumes/second";
const PATIENCE: Duration = Duration::from_secs(40);

fn can_start(guest: &Path) -> bool {
    let on_path = |program: &str| {
        let paths = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&paths).any(|dir| dir.join(program).is_file())
    };
    std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
        && Path::new("/dev/kvm").exists()
        && Path::new("/dev/vhost-vsock").exists()
        && guest.join("vmlinuz").exists()
        && ["qemu-system-x86_64", "qemu-img", "systemd-run"]
            .into_iter()
            .all(on_path)
}

/// The two units a guest can have here: where it was started, and where it arrives.
fn unit(prefix: &str) -> String {
    format!("{prefix}{}.service", unit_slug(GUEST))
}

fn systemctl(args: &[&str]) -> String {
    let done = std::process::Command::new("systemctl")
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&done.stdout).trim().to_string()
}

/// The QEMU a guest arrives in. A vsock number is given once on a machine, and the
/// guest that is on its way out has it still: that is the one thing two machines
/// would not have in common.
fn another_qemu(root: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    const SCRIPT: &str = "#!/bin/sh\nfor a do shift; case $a in vhost-vsock-pci,*) \
        a=vhost-vsock-pci,guest-cid=4242;; esac; set -- \"$@\" \"$a\"; done\n\
        exec qemu-system-x86_64 \"$@\"\n";
    let path = root.join("another-qemu");
    std::fs::write(&path, SCRIPT).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

/// Whatever this test started ends with it.
struct Ends;

impl Drop for Ends {
    fn drop(&mut self) {
        for prefix in ["velstra-vm-", "velstra-in-"] {
            systemctl(&["kill", "--signal=SIGKILL", &unit(prefix)]);
            systemctl(&["reset-failed", &unit(prefix)]);
        }
    }
}

struct Machine {
    layout: Layout,
    vmm: QemuVmm,
    /// Where the guest arrives. Like another machine on the same storage: its
    /// sockets are its own.
    another: QemuVmm,
    root: PathBuf,
}

impl Machine {
    fn new(root: &Path, guest: &Path) -> Self {
        let layout = Layout {
            run_dir: root.join("run"),
            sockets_dir: Some(root.join("a")),
            image_dir: root.join("images"),
            incoming_dir: root.join("images/incoming"),
            binary: "qemu-system-x86_64".into(),
            boot: Boot::Kernel {
                kernel: guest.join("vmlinuz"),
                cmdline: "console=ttyS0 quiet".into(),
                initrd: Some(guest.join("initrd.gz")),
            },
            scope: Scope::System,
            slice: "velstra-test.slice".into(),
            ..Layout::default()
        };
        let arrives = Layout {
            binary: another_qemu(root),
            sockets_dir: Some(root.join("b")),
            ..layout.clone()
        };
        Self {
            vmm: QemuVmm::new(layout.clone()),
            another: QemuVmm::new(arrives),
            layout,
            root: root.to_path_buf(),
        }
    }

    fn place(&self, volume: &str) -> String {
        let name = volume.rsplit('/').next().unwrap();
        self.root.join(name).display().to_string()
    }

    /// A volume with its own mark on the second sector, which is what the guest says.
    async fn attach(&self, volume: &str, mark: &[u8; 7]) {
        let mut bytes = vec![0u8; 8 << 20];
        bytes[512..519].copy_from_slice(mark);
        let raw = self.root.join("being-made.raw");
        std::fs::write(&raw, bytes).unwrap();
        let made = std::process::Command::new("qemu-img")
            .args(["convert", "-f", "raw", "-O", "qcow2"])
            .arg(&raw)
            .arg(self.place(volume))
            .status()
            .unwrap();
        assert!(made.success());
        self.vmm
            .open_volume(
                GUEST,
                volume,
                &self.place(volume),
                false,
                Default::default(),
            )
            .await
            .unwrap();
    }

    fn console(&self) -> String {
        std::fs::read_to_string(self.layout.console(GUEST)).unwrap_or_default()
    }

    /// Wait until the guest says this after what it had said by `from`.
    async fn says(&self, from: usize, wanted: &str) {
        let started = Instant::now();
        while !self.console().get(from..).unwrap_or("").contains(wanted) {
            assert!(
                started.elapsed() < PATIENCE,
                "no {wanted:?} on the console, which ends with {:?}",
                self.console().lines().rev().take(4).collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn receiver_said(&self) -> String {
        let unit = unit("velstra-in-");
        let said = std::process::Command::new("journalctl")
            .args(["--no-pager", "--output=cat", "--lines=20", "--unit", &unit])
            .output()
            .unwrap();
        String::from_utf8_lossy(&said.stdout)
            .lines()
            .filter(|line| line.starts_with("qemu"))
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// To another QEMU on this machine. The one it leaves is ended, as its agent does.
    async fn move_it(&self, request: &VmRequest) -> Result<(), String> {
        let url = self
            .another
            .prepare_receiver(request, MigrationMode::Live)
            .await
            .map_err(|e| e.to_string())?;
        let started = Instant::now();
        loop {
            let there = self.another.observe().await.unwrap();
            if there.receivers.contains_key(GUEST) {
                break;
            }
            if started.elapsed() > PATIENCE {
                return Err(format!("no receiver: {}", self.receiver_said()));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let transfer = Transfer {
            instance: GUEST.to_string(),
            url,
            mode: MigrationMode::Live,
            connections: 1,
            downtime_ms: 300,
            timeout_s: 30,
        };
        self.vmm.send(&transfer).await.map_err(|e| e.to_string())?;
        let started = Instant::now();
        while !self.another.observe().await.unwrap().runs(GUEST) {
            let here = self.vmm.observe().await.unwrap();
            let why = here.migration_failures.get(GUEST).cloned();
            if why.is_some() || started.elapsed() > PATIENCE {
                let why = why.unwrap_or_else(|| "it did not arrive".into());
                return Err(format!("{why}; the receiver: {}", self.receiver_said()));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        systemctl(&["kill", "--signal=SIGKILL", &unit("velstra-vm-")]);
        Ok(())
    }
}

/// Two volumes are plugged in and the first is taken out again, so that the
/// second is where no freshly started QEMU would put it.
#[tokio::test]
async fn a_guest_takes_its_volumes_along() {
    let guest = PathBuf::from(std::env::var_os("VELSTRA_TEST_GUEST").unwrap_or_default());
    if !can_start(&guest) {
        eprintln!("skipped: needs root, systemd, /dev/kvm, /dev/vhost-vsock, QEMU and a guest");
        return;
    }
    // Short, because a unix socket path is capped at 108 bytes.
    let root = tempfile::Builder::new()
        .prefix("vq")
        .tempdir_in("/tmp")
        .unwrap();
    let _ends = Ends;
    let machine = Machine::new(root.path(), &guest);
    let request = VmRequest {
        devices: Vec::new(),
        instance: GUEST.to_string(),
        vcpus: 1,
        memory_mib: 512,
        image: "projects/p1/images/i".into(),
        root_disk_gib: 1,
        boot_disk: None,
        boot_volume: None,
        nics: vec![],
        cpu_baseline: None,
        cloud_init: None,
    };
    machine
        .vmm
        .create_disk(GUEST, 1, &request.image, ImageFormat::Raw)
        .await
        .unwrap();
    machine.vmm.start(&request).await.unwrap();
    machine.says(0, "DISK vda").await;
    machine.attach(FIRST, b"FIRST..").await;
    machine.says(0, "DISK vdb FIRST..").await;
    machine.attach(SECOND, b"SECOND.").await;
    machine.says(0, "DISK vdc SECOND.").await;
    machine.vmm.close_volume(GUEST, FIRST).await.unwrap();

    machine.move_it(&request).await.unwrap();

    let here = machine.another.observe().await.unwrap();
    assert_eq!(here.vms[GUEST].state, InstanceState::Running);
    let open: Vec<_> = here.volumes.keys().cloned().collect();
    assert_eq!(open, [SECOND]);
    machine
        .says(machine.console().len(), "DISK vdc SECOND.")
        .await;
    machine.another.delete(GUEST).await.unwrap();
}
