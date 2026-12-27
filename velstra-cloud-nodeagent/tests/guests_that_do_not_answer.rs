//! A guest whose VMM does not answer, on each hypervisor.
//!
//! Needs root, systemd, `/dev/kvm`, both hypervisors, and a guest in `VELSTRA_TEST_GUEST` as in `guests_use_every_pool.rs`.

use std::{
    ffi::OsString,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use velstra_cloud_model::resources::{ImageFormat, InstanceState};
use velstra_cloud_nodeagent::{
    Boot, CloudHypervisorVmm, Layout, QemuVmm, Scope, VmRequest, Vmm,
    hostfs::{main_pid, systemd_run, unit_is_active, unit_slug},
};

const HYPERVISORS: [&str; 2] = ["cloud-hypervisor", "qemu-system-x86_64"];
/// Instead of minutes. Longer than one question takes to go unanswered.
const PATIENCE: Duration = Duration::from_secs(20);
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
            patience: PATIENCE,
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
            machine_type: None,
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

    async fn pid(&self, prefix: &str) -> Option<u32> {
        main_pid(Scope::System, &self.unit(prefix)).await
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
        let pid = self.pid("velstra-vm-").await;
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
            &self.layout,
            &self.unit("velstra-in-"),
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

/// What a node does at its fencing deadline. It asks nobody.
#[tokio::test]
async fn a_silent_guest_can_be_killed_at_once() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for hypervisor in HYPERVISORS {
        for arrived in [false, true] {
            let node = Node::with(hypervisor, "quiet-7", &guest).await;
            let mut prefix = "velstra-vm-";
            if arrived {
                node.has_it_arrive().await;
                prefix = "velstra-in-";
            }
            node.systemctl(&["kill", "--signal=STOP"], prefix);
            // The guests of the other tests are in the same slice.
            let is_alive = || {
                let alive = node.vmm.guests_alive();
                alive.iter().any(|guest| guest == node.instance())
            };
            assert!(is_alive(), "{hypervisor}");
            let started = Instant::now();
            node.vmm.pull_the_plug(node.instance()).unwrap();
            while is_alive() {
                assert!(started.elapsed() < Duration::from_secs(5), "{hypervisor}");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            node.vmm.delete(node.instance()).await.unwrap();
            eprintln!("ok: {hypervisor}, arrived: {arrived}");
        }
    }
}

/// A VMM that is busy, or on a busy machine, answers late. Its guest may be
/// well, and ending it is for one that says nothing for a long time.
#[tokio::test]
async fn a_guest_that_answers_late_is_not_started_again() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for hypervisor in HYPERVISORS {
        for arrived in [false, true] {
            let node = Node::with(hypervisor, "quiet-2", &guest).await;
            let mut prefix = "velstra-vm-";
            if arrived {
                node.has_it_arrive().await;
                prefix = "velstra-in-";
            }
            let pid = node.pid(prefix).await;
            node.systemctl(&["kill", "--signal=STOP"], prefix);
            node.until(InstanceState::Failed).await;
            for _ in 0..2 {
                let why = node.vmm.start(&node.request).await.unwrap_err();
                assert!(why.to_string().contains("no guest"), "{why}");
            }
            assert_eq!(node.pid(prefix).await, pid, "{hypervisor}: ended too soon");
            node.systemctl(&["kill", "--signal=CONT"], prefix);
            node.until(InstanceState::Running).await;
            node.vmm.start(&node.request).await.unwrap();
            assert_eq!(node.pid(prefix).await, pid, "{hypervisor}: started again");
            node.vmm.delete(node.instance()).await.unwrap();
            eprintln!("ok: {hypervisor}, arrived: {arrived}");
        }
    }
}

/// What a guest has open is unknown while its VMM runs and does not answer, also when
/// the socket is gone. One that has ended has nothing open, whatever it left behind.
#[tokio::test]
async fn a_vmm_is_silent_on_its_disks_only_while_it_runs() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for hypervisor in HYPERVISORS {
        let node = Node::with(hypervisor, "quiet-4", &guest).await;
        let unit = "velstra-vm-";
        let is_silent = async || {
            let host = node.vmm.observe().await.unwrap();
            host.silent_on_disks.contains(node.instance())
        };
        assert!(!is_silent().await, "{hypervisor}: it answers");
        node.systemctl(&["kill", "--signal=STOP"], unit);
        assert!(is_silent().await, "{hypervisor}: it stands still");
        node.systemctl(&["kill", "--signal=CONT"], unit);
        node.until(InstanceState::Running).await;

        let name = match hypervisor {
            "cloud-hypervisor" => "api.sock",
            _ => "qmp.sock",
        };
        let socket = node.layout.socket(node.instance(), name);
        let aside = socket.with_extension("aside");
        std::fs::rename(&socket, &aside).unwrap();
        assert!(is_silent().await, "{hypervisor}: it runs without a socket");
        std::fs::rename(&aside, &socket).unwrap();
        assert!(!is_silent().await, "{hypervisor}: it answers again");

        // Only the VMM: systemd fails if the rest of the unit is gone by its turn.
        node.systemctl(&["kill", "--signal=KILL", "--kill-whom=main"], unit);
        let started = Instant::now();
        while node.is_up(unit).await {
            assert!(started.elapsed() < PATIENCE, "{hypervisor}: still up");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!is_silent().await, "{hypervisor}: it has ended");
        node.vmm.delete(node.instance()).await.unwrap();
        eprintln!("ok: {hypervisor}");
    }
}

/// Its hypervisor has sent everything and the guest did not arrive. QEMU keeps it
/// standing still then; once it is known to have stayed it is started again.
#[tokio::test]
async fn a_guest_that_was_sent_and_did_not_arrive_is_started_again() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    let node = Node::with("qemu-system-x86_64", "sent-1", &guest).await;
    let unit = "velstra-vm-";
    let before = node.pid(unit).await;
    let socket = node.layout.socket(node.instance(), "qmp.sock");
    let (read, mut write) = tokio::net::UnixStream::connect(&socket)
        .await
        .unwrap()
        .into_split();
    let mut lines = BufReader::new(read).lines();
    for command in [
        r#"{"execute":"qmp_capabilities"}"#,
        r#"{"execute":"migrate","arguments":{"uri":"exec:cat >/dev/null"}}"#,
    ] {
        write.write_all(command.as_bytes()).await.unwrap();
        while !lines.next_line().await.unwrap().unwrap().contains("return") {}
    }
    drop((lines, write));
    node.until(InstanceState::Stopped).await;
    assert_eq!(node.pid(unit).await, before);

    node.vmm.start(&node.request).await.unwrap();
    node.until(InstanceState::Running).await;
    assert_ne!(node.pid(unit).await, before);
    node.vmm.delete(node.instance()).await.unwrap();
    eprintln!("ok");
}

/// A VMM that answers every question with this error, as v54.2 does at the very end of
/// sending its guest away.
async fn refuse(listener: tokio::net::UnixListener) {
    const ERROR: &str =
        r#"["Error from API","API response receive error","receiving on a closed channel"]"#;
    let answer = format!(
        "HTTP/1.1 500 \r\nContent-Length: {}\r\n\r\n{ERROR}",
        ERROR.len()
    );
    while let Ok((mut stream, _)) = listener.accept().await {
        let _ = stream.write_all(answer.as_bytes()).await;
        let _ = stream.read(&mut [0; 1024]).await;
    }
}

/// An error does not say that nothing is open, and does not say that the guest has
/// failed either: a failed one is started again, and this one may be somewhere else.
#[tokio::test]
async fn an_error_says_nothing_of_the_disks() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    let node = Node::with("cloud-hypervisor", "quiet-5", &guest).await;
    let socket = node.layout.socket(node.instance(), "api.sock");
    let aside = socket.with_extension("aside");
    std::fs::rename(&socket, &aside).unwrap();
    let server = tokio::spawn(refuse(tokio::net::UnixListener::bind(&socket).unwrap()));
    let host = node.vmm.observe().await.unwrap();
    let state = host.vms.get(node.instance()).map(|vm| vm.state);
    assert_eq!(state, Some(InstanceState::Stopped));
    assert!(host.silent_on_disks.contains(node.instance()));
    assert!(host.unanswered.contains(node.instance()));

    server.abort();
    std::fs::rename(&aside, &socket).unwrap();
    node.until(InstanceState::Running).await;
    let host = node.vmm.observe().await.unwrap();
    assert!(!host.silent_on_disks.contains(node.instance()));
    node.vmm.delete(node.instance()).await.unwrap();
}

/// And then it is ended before the next one begins: never two of them.
#[tokio::test]
async fn a_guest_that_stays_silent_is_started_again() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for hypervisor in HYPERVISORS {
        for arrived in [false, true] {
            let node = Node::with(hypervisor, "quiet-3", &guest).await;
            let mut prefix = "velstra-vm-";
            if arrived {
                node.has_it_arrive().await;
                prefix = "velstra-in-";
            }
            let silent = node.pid(prefix).await;
            node.systemctl(&["kill", "--signal=STOP"], prefix);
            let started = Instant::now();
            while node.vmm.start(&node.request).await.is_err() {
                assert_eq!(node.pid(prefix).await, silent, "ended, and none begun");
                assert!(!arrived || !node.is_up("velstra-vm-").await, "two VMMs");
                assert!(started.elapsed() < PATIENCE * 3, "{hypervisor}: never");
            }
            assert!(started.elapsed() >= PATIENCE, "{hypervisor}: too soon");
            assert!(!node.is_up("velstra-in-").await, "two VMMs have one disk");

            // Its replacement is slow as well, and is given as much time of its own.
            node.systemctl(&["kill", "--signal=STOP"], "velstra-vm-");
            let slow = node.pid("velstra-vm-").await;
            assert_ne!(slow, silent);
            let again = node.vmm.start(&node.request).await;
            assert_eq!(
                node.pid("velstra-vm-").await,
                slow,
                "{hypervisor}: too soon"
            );
            again.unwrap_err();
            node.systemctl(&["kill", "--signal=CONT"], "velstra-vm-");
            node.until(InstanceState::Running).await;
            node.vmm.delete(node.instance()).await.unwrap();
            eprintln!("ok: {hypervisor}, arrived: {arrived}");
        }
    }
}
