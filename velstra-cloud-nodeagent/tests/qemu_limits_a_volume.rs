//! What a volume may take, as a real QEMU says it, with an agent that is told only by
//! the objects of the cell.
//!
//! Needs root, systemd, `/dev/kvm`, `/dev/vhost-vsock` and `qemu-system-x86_64`, and a
//! guest in `VELSTRA_TEST_GUEST` as in `guests_use_every_pool.rs`. It says so when it
//! is skipped.

mod common;

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use common::{CELL, REGION, attachments, create_attachment, create_instance, read_attachment};
use serde_json::{Value, json};
use velstra_cloud_model::{access::Writer, resources::InstanceState, throttle::Limits};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, Boot, FakeDatapath, Layout, QemuVmm, Scope, Vmm,
    hostfs::{slug, unit_slug},
};
use velstra_cloud_store::Store;

const ROOT: &str = "projects/p1/volumes/root";
const DATA: &str = "projects/p1/volumes/data";
const LATE: &str = "projects/p1/volumes/late";
const PATIENCE: Duration = Duration::from_secs(40);

/// A name that no guest has, for as long as this process runs.
fn the_guest() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| {
        let random = std::fs::read_to_string("/proc/sys/kernel/random/uuid").unwrap();
        let random = random.trim().replace('-', "");
        format!("projects/p1/instances/qlimit-{random}")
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

/// Whatever this test started ends with it.
struct Ends;

impl Ends {
    fn kill() {
        let unit = format!("velstra-vm-{}.service", unit_slug(the_guest()));
        for args in [
            &["kill", "--signal=SIGKILL", &unit][..],
            &["stop", &unit],
            &["reset-failed", &unit],
        ] {
            let _ = std::process::Command::new("systemctl").args(args).output();
        }
    }
}

impl Drop for Ends {
    fn drop(&mut self) {
        Self::kill();
    }
}

struct Machine {
    store: Arc<dyn Store>,
    layout: Layout,
    root: PathBuf,
}

impl Machine {
    /// An agent that knows nothing yet, as after a restart.
    fn agent(&self) -> Agent {
        let mut config = AgentConfig::new("node-a", REGION, CELL);
        config.resend_after = Duration::ZERO;
        let vmm = Arc::new(QemuVmm::new(self.layout.clone()));
        Agent::new(
            self.store.clone(),
            config,
            vmm,
            Arc::new(FakeDatapath::new()),
        )
    }

    async fn volume(&self, id: &str, volume: &str, limits: Limits) {
        let at = self.root.join(format!("{}.qcow2", slug(volume)));
        let made = std::process::Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2"])
            .args([at.as_os_str(), "8M".as_ref()])
            .status();
        assert!(made.unwrap().success());
        let name = format!("projects/p1/attachments/{id}");
        create_attachment(&self.store, &name, volume, the_guest(), "node-a").await;
        let mut stored = read_attachment(&self.store, &name).await;
        stored.spec.at = at.display().to_string();
        stored.spec.limits = limits;
        stored.meta.generation += 1;
        self.write(&stored).await;
    }

    async fn write(&self, attachment: &velstra_cloud_model::resources::Attachment) {
        let controller = Writer::controller("test");
        let attachments = attachments(&self.store);
        attachments.update(attachment, &controller).await.unwrap();
    }

    async fn limit(&self, id: &str, limits: Limits) {
        let name = format!("projects/p1/attachments/{id}");
        let mut stored = read_attachment(&self.store, &name).await;
        stored.spec.limits = limits;
        stored.meta.generation += 1;
        self.write(&stored).await;
    }

    fn qmp(&self, command: &str, arguments: Value) -> Value {
        let socket = self.layout.sockets(the_guest()).join("qmp.sock");
        let stream = UnixStream::connect(&socket).unwrap_or_else(|e| panic!("{socket:?}: {e}"));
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

    /// The disk with this file, as QEMU says.
    fn disk(&self, volume: &str) -> Option<Value> {
        let answer = self.qmp("query-block", json!({}));
        let is_it = |block: &&Value| {
            block["inserted"]["file"]
                .to_string()
                .contains(&slug(volume))
        };
        answer.as_array().unwrap().iter().find(is_it).cloned()
    }

    /// What this disk may take: operations, bytes read and bytes written.
    fn has(&self, volume: &str) -> Option<[u64; 3]> {
        let disk = self.disk(volume)?;
        Some(["iops", "bps_rd", "bps_wr"].map(|key| disk["inserted"][key].as_u64().unwrap()))
    }

    /// Passes of this agent until both volumes are open.
    async fn runs(&self, agent: &Agent) {
        let started = Instant::now();
        loop {
            let pass = agent.resync().await;
            let vmm = QemuVmm::new(self.layout.clone());
            let host = vmm.observe().await.unwrap();
            let state = host.vms.get(the_guest()).map(|vm| vm.state);
            let is_open = |volume: &str| host.volumes.contains_key(volume);
            if state == Some(InstanceState::Running) && is_open(ROOT) && is_open(DATA) {
                return;
            }
            let guest = common::read_instance(&self.store, the_guest()).await;
            assert!(
                started.elapsed() < PATIENCE,
                "{state:?}, {pass:?}, {:?}",
                guest.status.conditions
            );
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}

fn limits(iops: u32, read_mibps: u32, write_mibps: u32) -> Limits {
    Limits {
        iops,
        read_mibps,
        write_mibps,
    }
}

const MIB: u64 = 1 << 20;

#[tokio::test(flavor = "multi_thread")]
async fn a_volume_has_its_limits_for_as_long_as_it_is_open() {
    let guest = PathBuf::from(std::env::var("VELSTRA_TEST_GUEST").unwrap_or_default());
    if !can_start(&guest) {
        eprintln!("skipped: no root, no QEMU, no KVM or no guest in VELSTRA_TEST_GUEST");
        return;
    }
    let here = guests_here();
    if !here.trim().is_empty() {
        eprintln!("skipped: this machine has guests:\n{here}");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let _ends = Ends;
    let root = dir.path().to_path_buf();
    let machine = Machine {
        store: common::store(),
        layout: Layout {
            run_dir: root.join("run"),
            sockets_dir: Some(root.join("s")),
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
        },
        root,
    };
    create_instance(&machine.store, the_guest(), Some("node-a"), None, &[]).await;
    common::edit_instance(&machine.store, the_guest(), |spec| {
        spec.boot_volume = ROOT.into();
        spec.vcpus = 1;
        spec.memory_mib = 256;
        spec.ssh_keys.clear();
        spec.user_data = None;
    })
    .await;
    machine.volume("root", ROOT, limits(500, 0, 7)).await;
    machine.volume("data", DATA, limits(770, 9, 8)).await;

    // Attached with limits, and the disk the guest boots from.
    let agent = machine.agent();
    machine.runs(&agent).await;
    agent.resync().await;
    assert_eq!(machine.has(DATA), Some([770, 9 * MIB, 8 * MIB]));
    assert_eq!(machine.has(ROOT), Some([500, 0, 7 * MIB]));

    // Changed while they are open.
    machine.limit("data", limits(100, 0, 3)).await;
    machine.limit("root", limits(0, 0, 0)).await;
    agent.resync().await;
    assert_eq!(machine.has(DATA), Some([100, 0, 3 * MIB]));
    assert_eq!(machine.has(ROOT), Some([0, 0, 0]));

    // A guest that was started before without them, and a new agent.
    let disk = machine.disk(DATA).unwrap()["qdev"].clone();
    let none = json!({ "id": disk, "bps": 0, "bps_rd": 0, "bps_wr": 0, "iops": 0,
        "iops_rd": 0, "iops_wr": 0 });
    machine.qmp("block_set_io_throttle", none);
    assert_eq!(machine.has(DATA), Some([0, 0, 0]));
    let agent = machine.agent();
    agent.resync().await;
    assert_eq!(machine.has(DATA), Some([100, 0, 3 * MIB]));
    let settled = agent.resync().await;
    assert_eq!((settled.actions, settled.failures), (0, 0), "{settled:?}");

    // The guest starts anew, in another QEMU.
    machine.limit("root", limits(0, 6, 0)).await;
    Ends::kill();
    machine.runs(&agent).await;
    agent.resync().await;
    assert_eq!(machine.has(DATA), Some([100, 0, 3 * MIB]));
    assert_eq!(machine.has(ROOT), Some([0, 6 * MIB, 0]));

    a_raw_volume_somebody_else_has_is_opened_once_it_is_free(&machine).await;
}

struct Loop(String);

impl Drop for Loop {
    fn drop(&mut self) {
        let detach = ["--detach", &self.0];
        let _ = std::process::Command::new("losetup").args(detach).status();
    }
}

/// QEMU opens a raw volume first and then refuses it to the device, so what it
/// opened has to go again before the next try.
async fn a_raw_volume_somebody_else_has_is_opened_once_it_is_free(machine: &Machine) {
    // A volume that is raw is a device, as with LVM.
    let file = machine.root.join("late");
    std::fs::write(&file, vec![0; 8 << 20]).unwrap();
    let made = std::process::Command::new("losetup")
        .args(["--find", "--show"])
        .arg(&file)
        .output()
        .unwrap();
    let at = String::from_utf8_lossy(&made.stdout).trim().to_string();
    if at.is_empty() {
        eprintln!("skipped the raw volume: no loop device");
        return;
    }
    let _ends = Loop(at.clone());
    let mut other = std::process::Command::new("qemu-system-x86_64")
        .args(["-nodefaults", "-display", "none", "-S", "-m", "64"])
        .args(["-drive", &format!("file={at},format=raw,if=virtio")])
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let vmm = QemuVmm::new(machine.layout.clone());
    let open = || vmm.open_volume(the_guest(), LATE, &at, false, limits(40, 0, 0));
    let mut refused = Vec::new();
    for _ in 0..2 {
        refused.push(open().await.map_err(|e| e.to_string()));
        let nodes = machine.qmp("query-named-block-nodes", json!({}));
        refused.push(match nodes.to_string().contains(&at) {
            true => Ok("QEMU has it open".into()),
            false => Err("lock".into()),
        });
    }
    other.kill().unwrap();
    other.wait().unwrap();
    let is_refused = |it: &Result<String, String>| it.as_ref().is_err_and(|e| e.contains("lock"));
    assert!(refused.iter().all(is_refused), "{refused:?}");
    open().await.unwrap();
    let host = vmm.observe().await.unwrap();
    assert_eq!(host.limits.get(LATE), Some(&limits(40, 0, 0)));
}
