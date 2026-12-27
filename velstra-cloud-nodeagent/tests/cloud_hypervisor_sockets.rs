//! Where a Cloud Hypervisor guest is spoken to, with a state directory that
//! several machines mount.
//!
//! The first test needs nothing. The second starts guests and needs root,
//! systemd, `/dev/kvm`, `cloud-hypervisor`, `ch-remote` and `openssl`, and a guest in
//! `VELSTRA_TEST_GUEST` as in `guests_use_every_pool.rs`.

use std::{
    os::unix::{fs::MetadataExt, net::UnixListener},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use velstra_cloud_model::{
    migration::MigrationMode,
    resources::{ImageFormat, InstanceState},
};
use velstra_cloud_nodeagent::{
    Boot, CloudHypervisorVmm, Layout, Scope, VmRequest, Vmm,
    host::Transfer,
    hostfs::{known_units, unit_is_active, unit_slug},
};

const GUEST: &str = "projects/p1/instances/sock1";

fn is_root() -> bool {
    std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
}

fn scope() -> Scope {
    if is_root() {
        Scope::System
    } else {
        Scope::User
    }
}

/// An agent on one of the machines that share `root`: its sockets are its own.
/// `None` is an agent from before they were, which made them beside the disk.
fn agent(root: &Path, machine: Option<&str>, boot: Boot) -> (Layout, CloudHypervisorVmm) {
    let layout = Layout {
        run_dir: root.join("shared"),
        sockets_dir: machine.map(|name| root.join(name)),
        migration_address: Some("127.0.0.1".into()),
        migration_tls_dir: Some(root.join("tls")),
        image_dir: root.join("images"),
        incoming_dir: root.join("images/incoming"),
        binary: "cloud-hypervisor".into(),
        boot,
        scope: scope(),
        slice: "velstra-test.slice".into(),
        ..Layout::default()
    };
    (layout.clone(), CloudHypervisorVmm::new(layout))
}

/// A socket of another machine is a file here, and nobody answers on it.
#[tokio::test]
async fn what_another_machine_listens_on_is_not_this_ones_to_remove() {
    let root = tempfile::Builder::new().prefix("vs").tempdir().unwrap();
    let (theirs, _) = agent(root.path(), None, Boot::Firmware(None));
    // One that runs there, and one that is about to arrive there.
    let runs = theirs.dir(GUEST);
    let arrives = theirs.dir("projects/p1/instances/sock2");
    for dir in [&runs, &arrives] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let sockets = [runs.join("api.sock"), arrives.join("incoming.sock")];
    for socket in &sockets {
        drop(UnixListener::bind(socket).unwrap());
    }
    let url = arrives.join("receiver.url");
    std::fs::write(&url, "tcp:10.0.0.2:4900").unwrap();

    let (_, ours) = agent(root.path(), Some("b"), Boot::Firmware(None));
    let seen = ours.observe().await.unwrap();
    let removed: Vec<_> = sockets
        .iter()
        .chain([&url])
        .filter(|f| !f.exists())
        .collect();
    assert!(removed.is_empty(), "{removed:?}");
    assert!(seen.vms.is_empty(), "{:?}", seen.vms);
    if known_units(scope(), &["velstra-vm-"]).await.is_some() {
        assert!(seen.receivers.is_empty(), "{:?}", seen.receivers);
    }
}

/// One authority, and a certificate of it for each end of a transfer.
fn make_certificates(dir: &Path) {
    const MAKE: &str = r#"
        cd "$0"
        openssl req -x509 -newkey rsa:2048 -nodes -keyout ca-key.pem -out ca-cert.pem \
            -subj /CN=test -days 2 -addext basicConstraints=critical,CA:TRUE
        printf 'subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\n' > ext
        for end in server client; do
            openssl req -newkey rsa:2048 -nodes -keyout $end-key.pem -out $end.csr -subj /CN=$end
            openssl x509 -req -in $end.csr -CA ca-cert.pem -CAkey ca-key.pem \
                -CAcreateserial -days 2 -extfile ext -out $end-cert.pem
        done"#;
    std::fs::create_dir_all(dir).unwrap();
    let made = std::process::Command::new("sh")
        .args(["-ec", MAKE])
        .arg(dir)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&made.stderr);
    assert!(made.status.success(), "{said}");
}

fn can_start(guest: &Path) -> bool {
    let on_path = |program: &str| {
        let paths = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&paths).any(|dir| dir.join(program).is_file())
    };
    is_root()
        && Path::new("/dev/kvm").exists()
        && guest.join("vmlinuz").exists()
        && ["cloud-hypervisor", "ch-remote", "systemd-run", "openssl"]
            .into_iter()
            .all(on_path)
}

async fn until(vmm: &CloudHypervisorVmm, what: &str, wanted: Option<InstanceState>) {
    let started = Instant::now();
    loop {
        let seen = vmm.observe().await.unwrap();
        let state = seen.vms.get(GUEST).map(|vm| vm.state);
        if state == wanted && !seen.sending.contains(GUEST) {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{what}: {state:?} instead of {wanted:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn is_up(prefix: &str) -> bool {
    unit_is_active(scope(), &format!("{prefix}{}", unit_slug(GUEST))).await
}

/// The transfer to `url`, on this machine.
fn to(url: String) -> Transfer {
    Transfer {
        instance: GUEST.to_string(),
        url,
        mode: MigrationMode::Live,
        connections: 1,
        downtime_ms: 300,
        timeout_s: 30,
    }
}

/// Asked of the VMM: with both ends on one machine the agent sees the receiver.
/// It refuses this for as long as a transfer has its guest.
fn is_sending(layout: &Layout) -> bool {
    let asked = std::process::Command::new("ch-remote")
        .arg("--api-socket")
        .arg(layout.sockets(GUEST).join("api.sock"))
        .arg("counters")
        .output()
        .unwrap();
    String::from_utf8_lossy(&asked.stderr).contains("currently migrating")
}

/// The receiver stands still, so that the transfer lasts until it is cancelled.
/// Afterwards the guest runs where it was, and nothing is left of the other end.
async fn cancel_a_move(ours: &CloudHypervisorVmm, layout: &Layout, request: &VmRequest) {
    let url = ours
        .prepare_receiver(request, &[], MigrationMode::Live)
        .await;
    signal("velstra-in-", "STOP");
    ours.send(&to(url.unwrap())).await.unwrap();
    let started = Instant::now();
    while !is_sending(layout) {
        assert!(started.elapsed() < Duration::from_secs(10), "never sent");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    ours.cancel_send(GUEST).await.unwrap();
    signal("velstra-in-", "CONT");
    let started = Instant::now();
    while is_sending(layout) {
        // Well before the transfer would have ended by itself.
        assert!(started.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(is_up("velstra-vm-").await);
    ours.tear_down_receiver(GUEST).await.unwrap();
    assert!(!is_up("velstra-in-").await);
    for left in ["incoming.sock", "receiver.url", "migrate.sock"] {
        assert!(!layout.sockets(GUEST).join(left).exists(), "{left}");
    }
    until(ours, "not moved", Some(InstanceState::Running)).await;
    assert!(ours.observe().await.unwrap().receivers.is_empty());
    // Nothing is under way any more, and that is no error.
    ours.cancel_send(GUEST).await.unwrap();
    until(ours, "cancelled twice", Some(InstanceState::Running)).await;
}

/// To another VMM on this machine, and from then on it answers elsewhere.
async fn move_here(ours: &CloudHypervisorVmm, another: &CloudHypervisorVmm, request: &VmRequest) {
    let url = ours
        .prepare_receiver(request, &[], MigrationMode::Live)
        .await
        .unwrap();
    let waits = ours.observe().await.unwrap().receivers;
    assert_eq!(waits.get(GUEST).map(|receiver| &receiver.url), Some(&url));
    assert!(another.observe().await.unwrap().receivers.is_empty());
    // Looked at all the time, which must not disturb what is on its way.
    let mut arrival = std::pin::pin!(ours.arrival(GUEST, Duration::from_millis(50)));
    let early = tokio::time::timeout(Duration::from_secs(1), &mut arrival).await;
    assert!(early.is_err(), "arrived before it was sent");
    ours.send(&to(url)).await.unwrap();
    let started = Instant::now();
    let arrived = tokio::time::timeout(Duration::from_secs(20), &mut arrival).await;
    assert!(arrived.is_ok(), "nobody noticed that it arrived");
    eprintln!("arrived {:?} after it was sent", started.elapsed());
    while is_up("velstra-vm-").await && started.elapsed() < Duration::from_secs(20) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    until(ours, "moved", Some(InstanceState::Running)).await;
    assert!(is_up("velstra-in-").await && !is_up("velstra-vm-").await);
}

fn signal(unit: &str, signal: &str) {
    let sent = std::process::Command::new("systemctl")
        .args(["kill", &format!("--signal={signal}")])
        .arg(format!("{unit}{}.service", unit_slug(GUEST)))
        .status()
        .unwrap();
    assert!(sent.success());
}

/// What the guest arrived in is no receiver any more, also while it is busy.
async fn is_no_receiver(vmm: &CloudHypervisorVmm, layout: &Layout) {
    assert!(!layout.sockets(GUEST).join("receiver.url").exists());
    signal("velstra-in-", "STOP");
    until(vmm, "busy", Some(InstanceState::Failed)).await;
    vmm.tear_down_receiver(GUEST).await.unwrap_err();
    signal("velstra-in-", "CONT");
    until(vmm, "no longer busy", Some(InstanceState::Running)).await;
}

/// A start of a guest that has arrived here. While it answers it is left alone.
async fn start_again(vmm: &CloudHypervisorVmm, request: &VmRequest) {
    vmm.start(request).await.unwrap();
    assert!(is_up("velstra-in-").await && !is_up("velstra-vm-").await);
    until(
        vmm,
        "asked to start once more",
        Some(InstanceState::Running),
    )
    .await;
}

#[tokio::test]
async fn a_guest_is_reached_by_its_own_machine_and_by_no_other() {
    let guest = PathBuf::from(std::env::var_os("VELSTRA_TEST_GUEST").unwrap_or_default());
    if !can_start(&guest) {
        eprintln!("skipped: needs root, systemd, /dev/kvm, cloud-hypervisor and a guest");
        return;
    }
    let boot = Boot::Kernel {
        kernel: guest.join("vmlinuz"),
        cmdline: "console=ttyS0".into(),
        initrd: Some(guest.join("initrd.gz")),
    };
    let running = Some(InstanceState::Running);
    let root = tempfile::Builder::new()
        .prefix("vs")
        .tempdir_in("/tmp")
        .unwrap();
    make_certificates(&root.path().join("tls"));
    let (_, earlier) = agent(root.path(), None, boot.clone());
    let (layout, ours) = agent(root.path(), Some("a"), boot.clone());
    let (_, another) = agent(root.path(), Some("b"), boot);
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

    // One from before the upgrade keeps its socket, and stays in hand.
    earlier
        .create_disk(GUEST, 1, "projects/p1/images/i", ImageFormat::Raw)
        .await
        .unwrap();
    earlier.start(&request).await.unwrap();
    until(&earlier, "started by an earlier agent", running).await;
    until(&ours, "taken over by this agent", running).await;
    ours.kill(GUEST).await.unwrap();
    assert!(!is_up("velstra-vm-").await);
    until(&ours, "killed", None).await;

    // One started now has nothing where the others look.
    ours.start(&request).await.unwrap();
    until(&ours, "started by this agent", running).await;
    assert!(layout.sockets(GUEST).join("api.sock").exists());
    until(&another, "seen from another machine", None).await;
    until(&ours, "after the other machine looked", running).await;

    cancel_a_move(&ours, &layout, &request).await;
    move_here(&ours, &another, &request).await;
    is_no_receiver(&ours, &layout).await;
    start_again(&ours, &request).await;
    ours.kill(GUEST).await.unwrap();
    assert!(!is_up("velstra-in-").await, "killed, and it still runs");
    ours.delete(GUEST).await.unwrap();
    assert!(!layout.sockets(GUEST).exists() && !layout.dir(GUEST).exists());
}
