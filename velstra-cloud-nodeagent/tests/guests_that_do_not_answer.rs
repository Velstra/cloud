//! A guest whose VMM does not answer, on each hypervisor.
//!
//! Needs root, systemd, `/dev/kvm`, both hypervisors, and a guest in `VELSTRA_TEST_GUEST` as in `guests_use_every_pool.rs`.

use std::{
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use velstra_cloud_model::resources::{ImageFormat, InstanceState};
use velstra_cloud_nodeagent::{
    Boot, CloudHypervisorVmm, Layout, QemuVmm, Scope, VmRequest, Vmm,
    hostfs::{main_pid, systemd_run, unit_is_active, unit_slug},
};

const HYPERVISORS: [&str; 2] = ["cloud-hypervisor", "qemu-system-x86_64"];
const IMAGE: &str = "projects/p1/images/i";

/// The guest to start, if this machine can start one.
fn guest() -> Option<PathBuf> {
    let guest = PathBuf::from(std::env::var_os("VELSTRA_TEST_GUEST")?);
    let paths = std::env::var_os("PATH")?;
    let on_path = |program: &str| std::env::split_paths(&paths).any(|d| d.join(program).is_file());
    let can = std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
        && Path::new("/dev/kvm").exists()
        && guest.join("vmlinuz").exists()
        && HYPERVISORS.into_iter().all(on_path)
        && ["ch-remote", "systemd-run", "openssl"]
            .into_iter()
            .all(on_path);
    can.then_some(guest)
}

struct Node {
    layout: Layout,
    vmm: Box<dyn Vmm>,
    request: VmRequest,
    _root: tempfile::TempDir,
}

impl Node {
    /// A node with `name` running on it.
    async fn with(hypervisor: &str, name: &str, guest: &Path) -> Self {
        let root = tempfile::Builder::new()
            .prefix("vq")
            .tempdir_in("/tmp")
            .unwrap();
        let layout = Layout {
            run_dir: root.path().join("disks"),
            sockets_dir: Some(root.path().join("run")),
            image_dir: root.path().join("images"),
            incoming_dir: root.path().join("images/incoming"),
            binary: hypervisor.into(),
            boot: Boot::Kernel {
                kernel: guest.join("vmlinuz"),
                cmdline: "console=ttyS0".into(),
                initrd: Some(guest.join("initrd.gz")),
            },
            scope: Scope::System,
            slice: "velstra-test.slice".into(),
            ..Layout::default()
        };
        let vmm: Box<dyn Vmm> = match hypervisor {
            "cloud-hypervisor" => Box::new(CloudHypervisorVmm::new(layout.clone())),
            _ => Box::new(QemuVmm::new(layout.clone())),
        };
        let request = VmRequest {
            devices: Vec::new(),
            instance: format!("projects/p1/instances/{name}"),
            vcpus: 1,
            memory_mib: 512,
            image: IMAGE.into(),
            root_disk_gib: 1,
            boot_disk: None,
            boot_volume: None,
            nics: vec![],
            cpu_baseline: None,
            cloud_init: None,
        };
        let node = Self {
            layout,
            vmm,
            request,
            _root: root,
        };
        node.vmm
            .create_disk(node.instance(), 1, IMAGE, ImageFormat::Raw)
            .await
            .unwrap();
        node.vmm.start(&node.request).await.unwrap();
        node.until(InstanceState::Running).await;
        node
    }

    fn instance(&self) -> &str {
        &self.request.instance
    }

    fn unit(&self, prefix: &str) -> String {
        format!("{prefix}{}", unit_slug(self.instance()))
    }

    async fn is_up(&self, prefix: &str) -> bool {
        unit_is_active(Scope::System, &self.unit(prefix)).await
    }

    fn systemctl(&self, args: &[&str], prefix: &str) {
        let done = std::process::Command::new("systemctl")
            .args(args)
            .arg(format!("{}.service", self.unit(prefix)))
            .status()
            .unwrap();
        assert!(done.success(), "{args:?} {prefix}");
    }

    async fn until(&self, wanted: InstanceState) {
        let started = Instant::now();
        loop {
            let seen = self.vmm.observe().await.unwrap();
            let state = seen.vms.get(self.instance()).map(|vm| vm.state);
            if state == Some(wanted) {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{}: {state:?} instead of {wanted:?}",
                self.layout.binary
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Run the guest in the unit and on the socket of one that arrived from
    /// another machine.
    async fn has_it_arrive(&self) {
        let pid = main_pid(Scope::System, &self.unit("velstra-vm-")).await;
        let command = std::fs::read(format!("/proc/{}/cmdline", pid.unwrap())).unwrap();
        let args: Vec<OsString> = String::from_utf8(command)
            .unwrap()
            .split_terminator('\0')
            .skip(1)
            .map(|arg| {
                arg.replace("/api.sock", "/incoming.sock")
                    .replace("/qmp.sock", "/incoming-qmp.sock")
                    .into()
            })
            .collect();
        self.systemctl(&["stop"], "velstra-vm-");
        for socket in ["api.sock", "qmp.sock"] {
            let _ = std::fs::remove_file(self.layout.socket(self.instance(), socket));
        }
        systemd_run(
            Scope::System,
            &self.unit("velstra-in-"),
            &self.layout.slice,
            &self.layout.dir(self.instance()),
            &self.layout.binary,
            &args,
        )
        .await
        .unwrap();
        self.until(InstanceState::Running).await;
    }
}

/// Its disk goes with it, so nothing may have that disk open afterwards.
#[tokio::test]
async fn a_deleted_guest_has_ended_however_it_came_here() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for hypervisor in HYPERVISORS {
        let node = Node::with(hypervisor, "quiet-1", &guest).await;
        node.has_it_arrive().await;
        node.systemctl(&["kill", "--signal=STOP"], "velstra-in-");
        node.vmm.delete(node.instance()).await.unwrap();
        let left = node.is_up("velstra-in-").await;
        if left {
            node.systemctl(&["kill", "--signal=KILL"], "velstra-in-");
        }
        assert!(!left, "{hypervisor}: deleted, and it still runs");
        assert!(!node.layout.dir(node.instance()).exists());
        eprintln!("ok: {hypervisor}");
    }
}
