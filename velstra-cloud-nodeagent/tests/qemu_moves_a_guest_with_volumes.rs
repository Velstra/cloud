//! A QEMU guest is moved while it runs, from one real QEMU to another on this
//! machine, with volumes that were attached to it while it ran.
//!
//! Needs root, systemd, `/dev/kvm`, `/dev/vhost-vsock` and
//! `qemu-system-x86_64`, and a guest in `VELSTRA_TEST_GUEST` as in
//! `guests_use_every_pool.rs`. It says so when it is skipped.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::MetadataExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard};
use velstra_cloud_model::{
    carried::Arriving,
    migration::MigrationMode,
    resources::{ImageFormat, InstanceState},
    throttle::Limits,
};
use velstra_cloud_nodeagent::{
    Boot, Layout, QemuVmm, Scope, VmRequest, Vmm, host::Transfer, hostfs::unit_slug,
};

const FIRST: &str = "projects/p1/volumes/first";
const SECOND: &str = "projects/p1/volumes/second";
const THIRD: &str = "projects/p1/volumes/third";
const LIMITS: Limits = Limits {
    iops: 770,
    read_mibps: 9,
    write_mibps: 8,
};
/// More than what QEMU sends of a guest once it has stopped it.
const LAST_BYTES: usize = 256 * 1024;
const PATIENCE: Duration = Duration::from_secs(40);

/// A name that no guest has, for as long as this process runs.
fn the_guest() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let random = std::fs::read_to_string("/proc/sys/kernel/random/uuid").unwrap();
        let random = random.trim().replace('-', "");
        format!("projects/p1/instances/qmove-{random}")
    })
}

/// The units of guests that systemd knows here. A machine with guests is not one for
/// this test.
fn guests_here() -> String {
    let asked = std::process::Command::new("systemctl")
        .args(["list-units", "--all", "--plain", "--no-legend"])
        .args(["velstra-vm-*", "velstra-in-*", "velstra-send-*"])
        .output()
        .unwrap();
    assert!(asked.status.success(), "{asked:?}");
    String::from_utf8(asked.stdout).unwrap()
}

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
    format!("{prefix}{}.service", unit_slug(the_guest()))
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

/// One command to a QEMU.
fn qmp(socket: &Path, command: &str, arguments: Value) -> Value {
    let stream = UnixStream::connect(socket).unwrap();
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    lines.next().unwrap().unwrap();
    let mut answer = Value::Null;
    for asked in [
        json!({ "execute": "qmp_capabilities" }),
        json!({ "execute": command, "arguments": arguments }),
    ] {
        writeln!(&stream, "{asked}").unwrap();
        answer = lines
            .by_ref()
            .map(|line| serde_json::from_str::<Value>(&line.unwrap()).unwrap())
            .find(|said| said.get("event").is_none())
            .unwrap();
    }
    assert!(answer.get("error").is_none(), "{command}: {answer}");
    answer["return"].clone()
}

/// The disks this unit's QEMU may write to, as the kernel says: QEMU holds a lock
/// on byte 101 of an image for as long as it has the right.
fn writes_to(prefix: &str, root: &Path) -> BTreeSet<String> {
    let pid = systemctl(&["show", "--value", "--property=MainPID", &unit(prefix)]);
    let held = |fd: &std::fs::DirEntry| {
        let file = std::fs::read_link(fd.path()).ok()?;
        let file = file.strip_prefix(root).ok()?.display().to_string();
        let info = format!("/proc/{pid}/fdinfo/{}", fd.file_name().to_string_lossy());
        let info = std::fs::read_to_string(info).ok()?;
        let mut locks = info.lines().filter(|line| line.starts_with("lock:"));
        let is_held = locks.any(|line| {
            let mut range = line.split_whitespace().rev();
            let to: u64 = range.next().and_then(|to| to.parse().ok()).unwrap_or(0);
            let from: u64 = range.next().and_then(|from| from.parse().ok()).unwrap_or(0);
            (from..=to).contains(&101)
        });
        is_held.then_some(file)
    };
    let open = std::fs::read_dir(format!("/proc/{pid}/fd"));
    let open = open.into_iter().flatten().flatten();
    open.filter_map(|fd| held(&fd)).collect()
}

/// The wire between the two, which keeps the last of what is sent for itself until
/// it is told what becomes of it.
struct Wire {
    url: String,
    decide: mpsc::Sender<bool>,
}

impl Wire {
    fn to(receiver: &str, root: &Path) -> Self {
        let at = root.join("wire");
        let _ = std::fs::remove_file(&at);
        let listener = UnixListener::bind(&at).unwrap();
        let receiver = receiver.strip_prefix("unix:").unwrap().to_string();
        let (decide, decided) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut from, _) = listener.accept().unwrap();
            let mut to = UnixStream::connect(receiver).unwrap();
            let (mut kept, mut more) = (Vec::new(), vec![0; 1 << 20]);
            while let Ok(read @ 1..) = from.read(&mut more) {
                kept.extend_from_slice(&more[..read]);
                let passes = kept.len().saturating_sub(LAST_BYTES);
                if to.write_all(&kept[..passes]).is_err() {
                    return;
                }
                kept.drain(..passes);
            }
            if decided.recv() == Ok(true) {
                let _ = to.write_all(&kept);
            }
        });
        Self {
            url: format!("unix:{}", at.display()),
            decide,
        }
    }
}

/// The guests of these tests share a vsock number, so there is one at a time.
static ALONE: Mutex<()> = Mutex::const_new(());

/// Whatever this test started ends with it.
struct Ends;

impl Drop for Ends {
    fn drop(&mut self) {
        for prefix in ["velstra-vm-", "velstra-in-"] {
            // Until it is gone, or the next test would find it.
            systemctl(&["kill", "--signal=SIGKILL", &unit(prefix)]);
            systemctl(&["stop", &unit(prefix)]);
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
    _ends: Ends,
    /// After `_ends`: the next test begins once nothing of this one is left.
    _alone: MutexGuard<'static, ()>,
}

impl Machine {
    fn new(root: &Path, guest: &Path, alone: MutexGuard<'static, ()>) -> Self {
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
            _ends: Ends,
            _alone: alone,
        }
    }

    fn place(&self, volume: &str) -> String {
        let name = volume.rsplit('/').next().unwrap();
        self.root.join(name).display().to_string()
    }

    /// A volume with its own mark on the second sector, which is what the guest says.
    async fn attach(&self, volume: &str, mark: &[u8; 7], read_only: bool, limits: Limits) {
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
            .open_volume(the_guest(), volume, &self.place(volume), read_only, limits)
            .await
            .unwrap();
    }

    fn console(&self) -> String {
        std::fs::read_to_string(self.layout.console(the_guest())).unwrap_or_default()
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

    /// A receiver with what the guest has here, which is how two agents do it.
    async fn receiver(&self, request: &VmRequest) -> String {
        let here = self.vmm.observe().await.unwrap();
        let volumes: Vec<Arriving> = here
            .device_options
            .iter()
            .map(|(volume, options)| Arriving {
                volume: volume.clone(),
                at: self.place(volume),
                attachment: format!("uid of {volume}"),
                limits: Limits::default(),
                device_options: options.clone(),
            })
            .collect();
        let url = self
            .another
            .prepare_receiver(request, &volumes, MigrationMode::Live)
            .await
            .unwrap();
        let started = Instant::now();
        loop {
            let there = self.another.observe().await.unwrap();
            let receiver = there.receivers.get(the_guest());
            if let Some(received) = receiver.and_then(|r| r.volumes.as_ref()) {
                let options: BTreeMap<_, _> = received
                    .iter()
                    .map(|(volume, it)| (volume.clone(), it.device_options.clone()))
                    .collect();
                assert_eq!(options, here.device_options);
                for (volume, it) in received {
                    assert_eq!(it.at, self.place(volume));
                    assert_eq!(it.attachment, format!("uid of {volume}"));
                }
                return url;
            }
            assert!(
                started.elapsed() < PATIENCE,
                "no receiver: {}",
                self.receiver_said()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn send(&self, url: &str) {
        let transfer = Transfer {
            instance: the_guest().to_string(),
            url: url.to_string(),
            mode: MigrationMode::Live,
            connections: 1,
            downtime_ms: 300,
            timeout_s: 30,
        };
        self.vmm.send(&transfer).await.unwrap();
    }

    async fn arrives(&self) {
        let started = Instant::now();
        while !self.another.observe().await.unwrap().runs(the_guest()) {
            assert!(
                started.elapsed() < PATIENCE,
                "it did not arrive: {}",
                self.receiver_said()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn source_may_write(&self) -> BTreeSet<String> {
        writes_to("velstra-vm-", &self.root)
    }

    fn receiver_may_write(&self) -> BTreeSet<String> {
        writes_to("velstra-in-", &self.root)
    }

    /// Everything was sent and nothing has arrived: the source has given its disks
    /// up, and the receiver does not have them yet.
    async fn is_between(&self) {
        let started = Instant::now();
        while !self.source_may_write().is_empty() {
            assert!(self.receiver_may_write().is_empty());
            assert!(started.elapsed() < PATIENCE, "it was never handed over");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        for _ in 0..20 {
            assert!(self.receiver_may_write().is_empty());
            assert!(self.source_may_write().is_empty());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// What QEMU says is set for the disk of a volume.
    fn limits_there(&self, volume: &str) -> [Value; 3] {
        let monitor = self
            .another_layout()
            .socket(the_guest(), "incoming-qmp.sock");
        let disks = qmp(&monitor, "query-block", json!({}));
        let name = volume.replace('/', "_");
        let its = disks.as_array().unwrap().iter().find(|disk| {
            let qdev = disk["qdev"].as_str().unwrap_or("");
            qdev.contains(&format!("/{name}/"))
        });
        let its = &its.unwrap()["inserted"];
        ["iops", "bps_rd", "bps_wr"].map(|name| its[name].clone())
    }

    fn another_layout(&self) -> Layout {
        Layout {
            sockets_dir: Some(self.root.join("b")),
            ..self.layout.clone()
        }
    }

    fn end(&self, prefix: &str) {
        systemctl(&["kill", "--signal=SIGKILL", &unit(prefix)]);
    }
}

fn a_guest() -> VmRequest {
    VmRequest {
        devices: Vec::new(),
        instance: the_guest().to_string(),
        vcpus: 1,
        memory_mib: 512,
        image: "projects/p1/images/i".into(),
        root_disk_gib: 1,
        boot_disk: None,
        boot_volume: None,
        nics: vec![],
        cpu_baseline: None,
        machine_type: None,
        cloud_init: None,
    }
}

/// A guest with three volumes that were plugged in while it ran, the first of them
/// taken out again: the others are where no freshly started QEMU would put them.
async fn a_guest_with_volumes(root: &Path) -> Option<Machine> {
    let guest = PathBuf::from(std::env::var_os("VELSTRA_TEST_GUEST").unwrap_or_default());
    if !can_start(&guest) {
        eprintln!("skipped: needs root, systemd, /dev/kvm, /dev/vhost-vsock, QEMU and a guest");
        return None;
    }
    let alone = ALONE.lock().await;
    let here = guests_here();
    if !here.trim().is_empty() {
        eprintln!("skipped: this machine has guests:\n{here}");
        return None;
    }
    let machine = Machine::new(root, &guest, alone);
    let request = a_guest();
    machine
        .vmm
        .create_disk(the_guest(), 1, &request.image, ImageFormat::Raw)
        .await
        .unwrap();
    machine.vmm.start(&request).await.unwrap();
    machine.says(0, "DISK vda").await;
    let none = Limits::default();
    machine.attach(FIRST, b"FIRST..", false, none).await;
    machine.says(0, "DISK vdb FIRST..").await;
    machine.attach(SECOND, b"SECOND.", false, LIMITS).await;
    machine.says(0, "DISK vdc SECOND.").await;
    machine.vmm.close_volume(the_guest(), FIRST).await.unwrap();
    machine.attach(THIRD, b"THIRD..", true, none).await;
    machine.says(0, "DISK vdb THIRD..").await;
    Some(machine)
}

/// Short, because a unix socket path is capped at 108 bytes.
fn a_root() -> tempfile::TempDir {
    let mut root = tempfile::Builder::new();
    root.prefix("vq").tempdir_in("/tmp").unwrap()
}

#[tokio::test]
async fn a_guest_takes_its_volumes_along() {
    let root = a_root();
    let Some(machine) = a_guest_with_volumes(root.path()).await else {
        return;
    };
    let before = machine.vmm.observe().await.unwrap().device_options;
    assert_eq!(before.len(), 2);
    assert_eq!(before[THIRD]["read-only"], "true");
    let source = machine.source_may_write();
    assert!(source.contains("second") && !source.contains("third"));

    let url = machine.receiver(&a_guest()).await;
    machine
        .another
        .limit_received(the_guest(), SECOND, LIMITS)
        .await
        .unwrap();
    let there = machine.another.observe().await.unwrap();
    let received = there.receivers[the_guest()].volumes.clone().unwrap();
    assert_eq!(received[SECOND].limits, LIMITS);
    assert!(machine.receiver_may_write().is_empty());
    let wire = Wire::to(&url, &machine.root);
    machine.send(&wire.url).await;
    machine.is_between().await;
    wire.decide.send(true).unwrap();
    machine.arrives().await;
    assert!(machine.source_may_write().is_empty());
    assert_eq!(machine.receiver_may_write(), source);
    machine.end("velstra-vm-");

    let here = machine.another.observe().await.unwrap();
    assert_eq!(here.vms[the_guest()].state, InstanceState::Running);
    let open: Vec<_> = here.volumes.keys().cloned().collect();
    assert_eq!(open, [SECOND, THIRD]);
    assert_eq!(here.device_options, before);
    let limits = [770, 9 << 20, 8 << 20].map(Value::from);
    assert_eq!(machine.limits_there(SECOND), limits);
    assert_eq!(machine.limits_there(THIRD), [0, 0, 0].map(Value::from));
    let said = machine.console().len();
    machine.says(said, "DISK vdc SECOND.").await;
    machine.says(said, "DISK vdb THIRD..").await;
    // It is attached here now, and is detached like any other.
    machine
        .another
        .close_volume(the_guest(), SECOND)
        .await
        .unwrap();
    assert!(!machine.receiver_may_write().contains("second"));
    let here = machine.another.observe().await.unwrap();
    let open: Vec<_> = here.volumes.keys().cloned().collect();
    assert_eq!(open, [THIRD]);
    machine.another.delete(the_guest()).await.unwrap();
}

/// The source is gone once it has sent everything. What it sent is enough.
#[tokio::test]
async fn a_source_that_dies_after_the_handover_takes_no_volume_with_it() {
    let root = a_root();
    let Some(machine) = a_guest_with_volumes(root.path()).await else {
        return;
    };
    let source = machine.source_may_write();
    let url = machine.receiver(&a_guest()).await;
    let wire = Wire::to(&url, &machine.root);
    machine.send(&wire.url).await;
    machine.is_between().await;
    machine.end("velstra-vm-");
    assert!(machine.receiver_may_write().is_empty());
    wire.decide.send(true).unwrap();
    machine.arrives().await;
    assert_eq!(machine.receiver_may_write(), source);
    let said = machine.console().len();
    machine.says(said, "DISK vdc SECOND.").await;
    machine.another.delete(the_guest()).await.unwrap();
}

/// The last of it never arrives. The receiver does not take a volume for that.
#[tokio::test]
async fn a_receiver_that_got_only_a_part_never_writes() {
    let root = a_root();
    let Some(machine) = a_guest_with_volumes(root.path()).await else {
        return;
    };
    let url = machine.receiver(&a_guest()).await;
    let wire = Wire::to(&url, &machine.root);
    machine.send(&wire.url).await;
    machine.is_between().await;
    machine.end("velstra-vm-");
    wire.decide.send(false).unwrap();
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(5) {
        assert!(machine.receiver_may_write().is_empty());
        assert!(!machine.another.observe().await.unwrap().runs(the_guest()));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Called off while its memory is copied, the guest goes on where it is, and so do
/// its volumes.
#[tokio::test]
async fn a_move_that_is_called_off_leaves_the_volumes_where_they_are() {
    let root = a_root();
    let Some(machine) = a_guest_with_volumes(root.path()).await else {
        return;
    };
    let source = machine.source_may_write();
    let url = machine.receiver(&a_guest()).await;
    let slow = json!({ "max-bandwidth": 1 << 20 });
    let monitor = machine.layout.socket(the_guest(), "qmp.sock");
    qmp(&monitor, "migrate-set-parameters", slow);
    machine.send(&url).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(machine.receiver_may_write().is_empty());
    machine.vmm.cancel_send(the_guest()).await.unwrap();
    // It ends by itself when the other side hangs up, and does not answer while it
    // does. An agent asks again in its next pass, and so does this.
    let started = Instant::now();
    while let Err(why) = machine.another.tear_down_receiver(the_guest()).await {
        assert!(started.elapsed() < PATIENCE, "{why}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(3) {
        assert_eq!(machine.source_may_write(), source);
        assert!(machine.receiver_may_write().is_empty());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let said = machine.console().len();
    machine.says(said, "DISK vdc SECOND.").await;
    machine.vmm.close_volume(the_guest(), SECOND).await.unwrap();
    machine.vmm.delete(the_guest()).await.unwrap();
}
