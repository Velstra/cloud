//! A guest whose VMM ends as soon as it is started, on each hypervisor.
//!
//! Needs root, systemd, `/dev/kvm`, both hypervisors, and a guest in `VELSTRA_TEST_GUEST` as in `guests_use_every_pool.rs`.

use std::{
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use velstra_cloud_model::{
    handover::ReceiverPhase,
    migration::MigrationMode,
    resources::{ImageFormat, InstanceState},
};
use velstra_cloud_nodeagent::{
    Boot, CloudHypervisorVmm, Layout, QemuVmm, Scope, Transfer, VmRequest, Vmm,
    host::HostState,
    hostfs::{systemd_run, unit_property, unit_slug},
};

/// What each is started with that it does not know, and what the guest's owner
/// reads then. The option itself is only for the operator.
const HYPERVISORS: [(&str, &str, &str); 2] = [
    ("cloud-hypervisor", "--no-such-option", OTHER),
    (
        "qemu-system-x86_64",
        "-cpu no-such-model",
        "does not know the guest's CPU model",
    ),
];
const OTHER: &str = "the hypervisor ended; the operator sees the details";
const IMAGE: &str = "projects/p1/images/i";

/// The guest to start, if this machine can start one.
fn guest() -> Option<PathBuf> {
    let guest = PathBuf::from(std::env::var_os("VELSTRA_TEST_GUEST")?);
    let paths = std::env::var_os("PATH")?;
    let on_path = |program: &str| std::env::split_paths(&paths).any(|d| d.join(program).is_file());
    let can = std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
        && Path::new("/dev/kvm").exists()
        && guest.join("vmlinuz").exists()
        && HYPERVISORS.iter().all(|(program, ..)| on_path(program))
        && ["ch-remote", "systemd-run"].into_iter().all(on_path);
    can.then_some(guest)
}

struct Node {
    layout: Layout,
    vmm: Box<dyn Vmm>,
    request: VmRequest,
    hypervisor: &'static str,
    _dirs: [tempfile::TempDir; 2],
}

impl Node {
    async fn new(hypervisor: &'static str, name: &str, guest: &Path) -> Self {
        let dir = |parent| {
            let mut builder = tempfile::Builder::new();
            builder.prefix("vf").tempdir_in(parent).unwrap()
        };
        // Nothing may be run from `/tmp` everywhere, and a socket needs a short path.
        let (root, bin) = (dir("/tmp"), dir("/var/tmp"));
        let layout = Layout {
            run_dir: root.path().join("disks"),
            sockets_dir: Some(root.path().join("run")),
            image_dir: root.path().join("images"),
            incoming_dir: root.path().join("images/incoming"),
            binary: bin.path().join("vmm").display().to_string(),
            boot: Boot::Kernel {
                kernel: guest.join("vmlinuz"),
                cmdline: "console=ttyS0".into(),
                initrd: Some(guest.join("initrd.gz")),
            },
            scope: Scope::System,
            slice: "velstra-test.slice".into(),
            ..Layout::default()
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
        write_vmm(Path::new(&layout.binary), hypervisor, "");
        let vmm: Box<dyn Vmm> = match hypervisor {
            "cloud-hypervisor" => Box::new(CloudHypervisorVmm::new(layout.clone())),
            _ => Box::new(QemuVmm::new(layout.clone())),
        };
        vmm.create_disk(&request.instance, 1, IMAGE, ImageFormat::Raw)
            .await
            .unwrap();
        Self {
            layout,
            vmm,
            request,
            hypervisor,
            _dirs: [root, bin],
        }
    }

    /// The hypervisor of this node, from now on started with this as well.
    fn add_option(&self, option: &str) {
        write_vmm(Path::new(&self.layout.binary), self.hypervisor, option);
    }

    /// Away from here, to where nobody listens.
    fn to_nobody(&self) -> Transfer {
        Transfer {
            instance: self.instance().to_string(),
            url: format!("unix:{}", self.layout.run_dir.join("nobody").display()),
            mode: MigrationMode::Live,
            downtime_ms: 300,
            timeout_s: 10,
            connections: 1,
        }
    }

    fn instance(&self) -> &str {
        &self.request.instance
    }

    /// The guest or its receiver. The guests of other tests are on this machine too.
    fn is_in(&self, seen: &HostState) -> bool {
        seen.vms.contains_key(self.instance()) || seen.receivers.contains_key(self.instance())
    }

    /// Whether anything here could be taken for the guest itself.
    fn has_a_guest(&self, seen: &HostState) -> bool {
        seen.runs(self.instance())
            || seen.arrived.contains(self.instance())
            || seen.unanswered.contains(self.instance())
    }

    async fn property(&self, prefix: &str, property: &str) -> String {
        let unit = format!("{prefix}{}", unit_slug(self.instance()));
        unit_property(Scope::System, &unit, property)
            .await
            .unwrap_or_default()
    }

    async fn until(&self, wanted: InstanceState) -> String {
        let started = Instant::now();
        loop {
            let seen = self.vmm.observe().await.unwrap();
            let vm = seen.vms.get(self.instance());
            if let Some(vm) = vm.filter(|vm| vm.state == wanted) {
                return vm.console_tail.clone();
            }
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{}: {:?} instead of {wanted:?}",
                self.hypervisor,
                vm.map(|vm| vm.state)
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Until systemd says so as well: before that it only does not answer.
    async fn kill_it(&self) {
        self.kill_unit("velstra-vm-").await;
    }

    async fn kill_unit(&self, prefix: &str) {
        let killed = std::process::Command::new("systemctl")
            .args(["kill", "--signal=KILL"])
            .arg(format!("{prefix}{}.service", unit_slug(self.instance())))
            .status()
            .unwrap();
        assert!(killed.success());
        let started = Instant::now();
        while self.property(prefix, "ActiveState").await != "failed" {
            assert!(started.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn receive(&self) -> String {
        let done = self
            .vmm
            .prepare_receiver(&self.request, &[], MigrationMode::Live)
            .await;
        done.expect_err("a receiver that has failed").to_string()
    }

    /// Why it did not start. On a busy machine that takes longer than a start is
    /// watched, and then the next look at the machine says it.
    async fn start(&self) -> String {
        match self.vmm.start(&self.request).await {
            Err(why) => why.to_string(),
            Ok(()) => self.until(InstanceState::Failed).await,
        }
    }
}

/// Where a program is: a unit does not look in the same places.
fn found(program: &str) -> String {
    let paths = std::env::var_os("PATH").unwrap();
    let mut places = std::env::split_paths(&paths).map(|dir| dir.join(program));
    places.find(|p| p.is_file()).unwrap().display().to_string()
}

/// `--version` is answered as always: the node asks for it first.
fn write_vmm(path: &Path, hypervisor: &str, option: &str) {
    let real = found(hypervisor);
    let script = format!(
        "#!/bin/bash\n[ \"$1\" = --version ] && exec {real} --version\n\
         exec -a {hypervisor} {real} \"$@\" {option}\n"
    );
    // By another name first: one that is being started cannot be written.
    let new = path.with_extension("new");
    // And by another process: a test beside this one that forks meanwhile would hold
    // the file open for writing, and then it cannot be started.
    let written = std::process::Command::new("sh")
        .args(["-c", "printf %s \"$1\" > \"$2\"", "sh", &script])
        .arg(&new)
        .status()
        .unwrap();
    assert!(written.success());
    std::fs::set_permissions(&new, PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::rename(new, path).unwrap();
}

/// No unit of this guest is left behind in systemd.
fn assert_forgotten(instance: &str) {
    let units = std::process::Command::new("systemctl")
        .args(["list-units", "--all", "--plain", "--no-legend"])
        .arg(format!("velstra-*-{}.service", unit_slug(instance)))
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&units.stdout), "");
}

#[tokio::test]
async fn a_guest_that_cannot_start_says_why_and_is_not_tried_all_the_time() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for (hypervisor, option, reason) in HYPERVISORS {
        let node = Node::new(hypervisor, "fails-1", &guest).await;
        node.add_option(option);
        for _ in 0..2 {
            let why = node.start().await;
            assert!(why.contains(reason), "{hypervisor}: {why}");
            let shown = node.until(InstanceState::Failed).await;
            assert!(shown.contains(reason), "{hypervisor}: {shown:?}");
            assert!(
                !(why + &shown).contains("no-such"),
                "{hypervisor}: {shown:?}"
            );
        }

        let started = "ExecMainStartTimestampMonotonic";
        let last = node.property("velstra-vm-", started).await;
        let why = node.start().await;
        assert!(why.contains(reason), "{hypervisor}: {why}");
        assert!(why.contains("2 times in a row"), "{hypervisor}: {why}");
        assert_eq!(node.property("velstra-vm-", started).await, last);

        // Whoever stops it and starts it again does not wait.
        node.vmm.kill(node.instance()).await.unwrap();
        assert_forgotten(node.instance());
        node.add_option("");
        node.vmm.start(&node.request).await.unwrap();
        node.until(InstanceState::Running).await;
        node.vmm.delete(node.instance()).await.unwrap();
        assert_forgotten(node.instance());
        eprintln!("ok: {hypervisor}");
    }
}

/// One that has failed is still shown, and has nothing open: its volumes are free,
/// whether it left a socket behind or never made one.
#[tokio::test]
async fn a_guest_that_failed_holds_no_volume() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for (hypervisor, option, _) in HYPERVISORS {
        let node = Node::new(hypervisor, "fails-6", &guest).await;
        let holds = async || {
            node.until(InstanceState::Failed).await;
            let seen = node.vmm.observe().await.unwrap();
            let its_disks_are_unsaid = seen.silent_on_disks.contains(node.instance());
            its_disks_are_unsaid || seen.unanswered.contains(node.instance())
        };
        node.vmm.start(&node.request).await.unwrap();
        node.until(InstanceState::Running).await;
        node.kill_it().await;
        assert!(!holds().await, "{hypervisor}: it was killed");

        node.vmm.kill(node.instance()).await.unwrap();
        node.add_option(option);
        node.start().await;
        assert!(!holds().await, "{hypervisor}: it failed at once");
        node.vmm.delete(node.instance()).await.unwrap();
        eprintln!("ok: {hypervisor}");
    }
}

#[tokio::test]
async fn a_receiver_that_cannot_start_says_why() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for (hypervisor, option, reason) in HYPERVISORS {
        let node = Node::new(hypervisor, "fails-2", &guest).await;
        node.add_option(option);
        for _ in 0..2 {
            let why = node.receive().await;
            assert!(why.contains(reason), "{hypervisor}: {why}");
            // It holds no guest, so there is none to report.
            let seen = node.vmm.observe().await.unwrap();
            assert!(!node.is_in(&seen), "{hypervisor}: {seen:?}");
            assert_forgotten(node.instance());
        }
        let why = node.receive().await;
        assert!(why.contains("2 times in a row"), "{hypervisor}: {why}");
        node.vmm.delete(node.instance()).await.unwrap();
        eprintln!("ok: {hypervisor}");
    }
}

/// It listened, and ended before a guest came. The next one waits as after any
/// other failure, also when this one was cleared away first.
#[tokio::test]
async fn a_receiver_that_dies_while_it_waits_is_not_made_again_all_the_time() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for (hypervisor, ..) in HYPERVISORS {
        let node = Node::new(hypervisor, "fails-7", &guest).await;
        for _ in 0..2 {
            node.vmm
                .prepare_receiver(&node.request, &[], MigrationMode::Live)
                .await
                .unwrap();
            node.kill_unit("velstra-in-").await;
            let seen = node.vmm.observe().await.unwrap();
            assert!(!node.has_a_guest(&seen), "{hypervisor}: {seen:?}");
            node.vmm.tear_down_receiver(node.instance()).await.unwrap();
            let seen = node.vmm.observe().await.unwrap();
            assert!(!node.is_in(&seen), "{hypervisor}: {seen:?}");
        }
        let why = node.receive().await;
        assert!(why.contains("2 times in a row"), "{hypervisor}: {why}");
        node.vmm.delete(node.instance()).await.unwrap();
        assert_forgotten(node.instance());
        eprintln!("ok: {hypervisor}");
    }
}

/// An agent that ends while it sets up a receiver leaves the note of it, or also a VMM
/// that nobody told to listen. Neither is taken for the guest, and the next agent makes
/// another receiver.
#[tokio::test]
async fn a_receiver_that_was_set_up_halfway_is_no_guest() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    let node = Node::new("cloud-hypervisor", "fails-10", &guest).await;
    for has_vmm in [false, true] {
        node.layout.make_sockets_dir(node.instance()).unwrap();
        let place = |name| node.layout.socket(node.instance(), name);
        let url = format!("unix:{}", place("migrate.sock").display());
        std::fs::write(place("receiver.url"), &url).unwrap();
        if has_vmm {
            let api = place("incoming.sock");
            let unit = format!("velstra-in-{}", unit_slug(node.instance()));
            let args = ["--api-socket".into(), api.clone().into()];
            let dir = node.layout.dir(node.instance());
            systemd_run(&node.layout, &unit, &dir, &node.layout.binary, &args)
                .await
                .unwrap();
            let started = Instant::now();
            while !api.exists() {
                assert!(started.elapsed() < Duration::from_secs(10));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        let seen = node.vmm.observe().await.unwrap();
        assert!(!node.has_a_guest(&seen), "{has_vmm}: {seen:?}");
        assert!(!seen.vms.contains_key(node.instance()), "{has_vmm}");
        let phase = seen.receivers.get(node.instance()).map(|r| r.phase);
        // The note alone is nothing that runs here.
        let wanted = has_vmm.then_some(ReceiverPhase::Failed);
        assert_eq!(phase, wanted, "{has_vmm}");

        node.vmm.tear_down_receiver(node.instance()).await.unwrap();
        assert_forgotten(node.instance());
        let made = node
            .vmm
            .prepare_receiver(&node.request, &[], MigrationMode::Live)
            .await;
        // An agent that starts now has nothing but the machine to go by.
        let next = CloudHypervisorVmm::new(node.layout.clone());
        let seen = next.observe().await.unwrap();
        let found = seen.receivers.get(node.instance()).unwrap();
        assert_eq!(found.phase, ReceiverPhase::Waiting, "{has_vmm}");
        assert_eq!(found.url, made.unwrap(), "{has_vmm}");
        node.vmm.tear_down_receiver(node.instance()).await.unwrap();
    }
    node.vmm.delete(node.instance()).await.unwrap();
    assert_forgotten(node.instance());
}

/// There is no guest in it that would have to shut down first.
#[tokio::test]
async fn a_receiver_that_waits_is_ended_at_once() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for (hypervisor, ..) in HYPERVISORS {
        let node = Node::new(hypervisor, "fails-9", &guest).await;
        for way in ["close", "kill", "delete"] {
            node.vmm
                .prepare_receiver(&node.request, &[], MigrationMode::Live)
                .await
                .unwrap();
            let asked = Instant::now();
            let done = match way {
                "close" => node.vmm.tear_down_receiver(node.instance()).await,
                "kill" => node.vmm.kill(node.instance()).await,
                _ => node.vmm.delete(node.instance()).await,
            };
            done.unwrap();
            let took = asked.elapsed();
            assert!(
                took < Duration::from_secs(10),
                "{hypervisor}, {way}: {took:?}"
            );
            assert_forgotten(node.instance());
        }
        eprintln!("ok: {hypervisor}");
    }
}

/// The receiver's own half on Cloud Hypervisor: the VMM is well, and what waits
/// for the guest is not.
#[tokio::test]
async fn a_receiver_that_does_not_listen_is_none() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    let node = Node::new("cloud-hypervisor", "fails-3", &guest).await;
    // In the place of the socket the transfer is to arrive over.
    let taken = node.layout.socket(node.instance(), "migrate.sock");
    std::fs::create_dir_all(taken.join("full")).unwrap();
    let asked = Instant::now();
    let why = node.receive().await;
    assert_eq!(why, OTHER);
    // Its VMM has no guest to be careful with.
    assert!(asked.elapsed() < Duration::from_secs(10));
    let seen = node.vmm.observe().await.unwrap();
    assert!(!node.is_in(&seen), "{seen:?}");
    std::fs::remove_dir_all(taken).unwrap();
    node.vmm
        .prepare_receiver(&node.request, &[], MigrationMode::Live)
        .await
        .unwrap();
    let seen = node.vmm.observe().await.unwrap();
    assert!(seen.receivers.contains_key(node.instance()));
    node.vmm.delete(node.instance()).await.unwrap();
    assert_forgotten(node.instance());
}

#[tokio::test]
async fn a_guest_that_was_killed_is_started_again_at_once() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    for (hypervisor, ..) in HYPERVISORS {
        let node = Node::new(hypervisor, "fails-4", &guest).await;
        node.vmm.start(&node.request).await.unwrap();
        node.until(InstanceState::Running).await;
        node.kill_it().await;
        let shown = node.until(InstanceState::Failed).await;
        assert!(shown.contains(OTHER), "{hypervisor}: {shown}");
        node.vmm.start(&node.request).await.unwrap();
        node.until(InstanceState::Running).await;
        node.vmm.delete(node.instance()).await.unwrap();
        assert_forgotten(node.instance());
        eprintln!("ok: {hypervisor}");
    }
}

/// It may be running where it was sent to, so it is not started again from here.
#[tokio::test]
async fn a_guest_that_failed_while_it_was_sent_away_is_gone() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    let node = Node::new("cloud-hypervisor", "fails-5", &guest).await;
    node.vmm.start(&node.request).await.unwrap();
    node.until(InstanceState::Running).await;
    node.vmm.send(&node.to_nobody()).await.unwrap();
    node.until(InstanceState::Running).await;
    node.kill_it().await;
    let started = Instant::now();
    let is_here = async || !node.vmm.observe().await.unwrap().vms.is_empty();
    while is_here().await {
        assert!(started.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    // And stays so, for whoever looks again.
    assert!(!is_here().await);
    node.vmm.delete(node.instance()).await.unwrap();
    assert_forgotten(node.instance());
}

/// The same, but the transfer has come to nothing, and that is settled.
#[tokio::test]
async fn a_guest_that_fails_after_it_has_stayed_has_failed_here() {
    let Some(guest) = guest() else {
        eprintln!("skipped: needs root, systemd, /dev/kvm, both hypervisors and a guest");
        return;
    };
    let node = Node::new("cloud-hypervisor", "fails-8", &guest).await;
    node.vmm.start(&node.request).await.unwrap();
    node.until(InstanceState::Running).await;
    node.vmm.send(&node.to_nobody()).await.unwrap();
    node.until(InstanceState::Running).await;
    node.vmm.has_stayed(node.instance());
    node.kill_it().await;
    let said = node.until(InstanceState::Failed).await;
    assert!(said.contains(OTHER), "{said}");
    node.vmm.delete(node.instance()).await.unwrap();
    assert_forgotten(node.instance());
}
