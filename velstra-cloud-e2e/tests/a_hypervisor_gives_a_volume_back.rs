//! One volume and two guests on each real hypervisor, with the controllers that give the
//! volume to one of them and the agent that opens and closes it.
//!
//! Who has it open is read from the processes, not from what anybody says about them.
//!
//! Needs root, systemd, `/dev/kvm`, `/dev/vhost-vsock`, `qemu-img` and the hypervisors,
//! and a guest in `VELSTRA_TEST_GUEST` as in `guests_use_every_pool.rs` of the node
//! agent. It says so when it is skipped, or one of the hypervisors is.
//!
//! It is not for a node that is in use, and is skipped where systemd knows a guest. Its
//! own have names that no other guest has, and it stops nothing else.

use std::{
    io::{Read, Write},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use velstra_cloud_controller::{
    attachment::AttachmentController, disk::DiskController, instance::InstanceController, sweep,
};
use velstra_cloud_model::{
    Writer,
    meta::{ConditionStatus, Meta, Placement, ResourceName, Timestamp, condition},
    resources::{
        AttachmentSpec, AttachmentStatus, Instance, InstanceSpec, InstanceState, InstanceStatus,
        NODE_RELEASE_FINALIZER, NodeSpec, NodeStatus, Resource, VolumeSpec, VolumeStatus,
    },
};
use velstra_cloud_nodeagent::{
    Agent, AgentConfig, Boot, CloudHypervisorVmm, FakeDatapath, Layout, QemuVmm, Scope, Vmm,
    hostfs::{slug, unit_slug},
};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

const REGION: &str = "eu-central";
const CELL: &str = "cell-1";
const DATA: &str = "projects/p1/volumes/data";
const CLOUD_HYPERVISOR: &str = "cloud-hypervisor";
const QEMU: &str = "qemu-system-x86_64";
/// A guest of a guest can take minutes.
const PATIENCE: Duration = Duration::from_secs(180);

fn on_path(program: &str) -> bool {
    let paths = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&paths).any(|dir| dir.join(program).is_file())
}

fn can_start(guest: &Path) -> bool {
    std::fs::metadata("/proc/self").is_ok_and(|me| me.uid() == 0)
        && Path::new("/dev/kvm").exists()
        && guest.join("vmlinuz").exists()
        && Path::new("/dev/vhost-vsock").exists()
        && ["qemu-img", "systemd-run"].into_iter().all(on_path)
}

/// The units of guests that systemd knows here, whoever started them.
fn guests_here() -> String {
    let asked = std::process::Command::new("systemctl")
        .args(["list-units", "--all", "--plain", "--no-legend"])
        .args(["velstra-vm-*", "velstra-in-*", "velstra-send-*"])
        .output()
        .unwrap();
    assert!(asked.status.success(), "{asked:?}");
    String::from_utf8(asked.stdout).unwrap()
}

/// A name that no guest has, for as long as this process runs.
fn a_new_name(id: &str) -> &'static str {
    let random = std::fs::read_to_string("/proc/sys/kernel/random/uuid").unwrap();
    let random = random.trim().replace('-', "");
    format!("projects/p1/instances/{id}-{random}").leak()
}

/// The two guests of this test. They end with it.
struct Ends([&'static str; 2]);

impl Drop for Ends {
    fn drop(&mut self) {
        for guest in self.0 {
            let unit = format!("velstra-vm-{}.service", unit_slug(guest));
            for args in [
                &["kill", "--signal=SIGKILL", &unit][..],
                &["stop", &unit],
                &["reset-failed", &unit],
            ] {
                let _ = std::process::Command::new("systemctl").args(args).output();
            }
        }
    }
}

fn meta(name: &str) -> Meta {
    let name = ResourceName::parse(name).unwrap();
    Meta::new(name, Placement::new(REGION, CELL))
}

struct Cell {
    web: &'static str,
    db: &'static str,
    store: Arc<dyn Store>,
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
    layout: Layout,
    agent: Agent,
    root: PathBuf,
}

impl Cell {
    fn new(kind: &str, [web, db]: [&'static str; 2], root: &Path, guest: &Path) -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let layout = Layout {
            run_dir: root.join("run"),
            sockets_dir: Some(root.join("s")),
            image_dir: root.join("images"),
            incoming_dir: root.join("images/incoming"),
            binary: kind.into(),
            boot: Boot::Kernel {
                kernel: guest.join("vmlinuz"),
                cmdline: "console=ttyS0 quiet".into(),
                initrd: Some(guest.join("initrd.gz")),
            },
            scope: Scope::System,
            slice: "velstra-test.slice".into(),
            ..Layout::default()
        };
        let mut config = AgentConfig::new("node-a", REGION, CELL);
        config.resend_after = Duration::ZERO;
        let vmm: Arc<dyn Vmm> = match kind {
            CLOUD_HYPERVISOR => Arc::new(CloudHypervisorVmm::new(layout.clone())),
            _ => Arc::new(QemuVmm::new(layout.clone())),
        };
        let agent = Agent::new(store.clone(), config, vmm, Arc::new(FakeDatapath::new()));
        Self {
            web,
            db,
            instances: TypedStore::new(store.clone(), CELL, "instances"),
            attachments: TypedStore::new(store.clone(), CELL, "attachments"),
            store,
            layout,
            agent,
            root: root.to_path_buf(),
        }
    }

    /// A node that is heard from has no reason to end guests.
    async fn register_its_node(&self) {
        let nodes: TypedStore<NodeSpec, NodeStatus> =
            TypedStore::new(self.store.clone(), CELL, "nodes");
        let node = Resource::new(
            meta("nodes/node-a"),
            NodeSpec::default(),
            NodeStatus::default(),
        );
        let test = Writer::controller("test");
        nodes.create(&node, &test).await.unwrap();
    }

    fn place(&self, volume: &str) -> PathBuf {
        self.root.join(format!("{}.qcow2", slug(volume)))
    }

    async fn volume(&self, name: &str) {
        let at = self.place(name);
        let made = std::process::Command::new("qemu-img")
            .args(["create", "-q", "-f", "qcow2"])
            .args([at.as_os_str(), "8M".as_ref()])
            .status();
        assert!(made.unwrap().success());
        let mut volume = Resource::new(meta(name), VolumeSpec::default(), VolumeStatus::default());
        volume.status.at = Some(at.display().to_string());
        let volumes: TypedStore<VolumeSpec, VolumeStatus> =
            TypedStore::new(self.store.clone(), CELL, "volumes");
        let test = Writer::controller("test");
        volumes.create(&volume, &test).await.unwrap();
    }

    async fn guest(&self, name: &str, root: &str, volumes: &[&str]) {
        self.volume(root).await;
        let spec = InstanceSpec {
            vcpus: 1,
            memory_mib: 256,
            boot_volume: root.into(),
            volumes: volumes.iter().map(|v| v.to_string()).collect(),
            node: Some("node-a".into()),
            ..Default::default()
        };
        let guest = Resource::new(meta(name), spec, InstanceStatus::default());
        let test = Writer::controller("test");
        self.instances.create(&guest, &test).await.unwrap();
    }

    async fn read(&self, name: &str) -> Option<Instance> {
        self.instances.get(name).await.unwrap()
    }

    async fn change(&self, name: &str, change: impl FnOnce(&mut Instance)) {
        let mut guest = self.read(name).await.unwrap();
        let before = guest.spec.clone();
        change(&mut guest);
        guest.meta.generation += u64::from(guest.spec != before);
        let test = Writer::controller("test");
        self.instances.update(&guest, &test).await.unwrap();
    }

    /// The guests whose hypervisor has the file of the volume open.
    fn has_it_open(&self) -> Vec<&'static str> {
        let place = self.place(DATA);
        let mut found = Vec::new();
        for process in std::fs::read_dir("/proc").unwrap().flatten() {
            let dir = process.path();
            let Ok(files) = std::fs::read_dir(dir.join("fd")) else {
                continue;
            };
            let is_it = |f: std::fs::DirEntry| std::fs::read_link(f.path()).ok();
            if !files.flatten().filter_map(is_it).any(|at| at == place) {
                continue;
            }
            let said = std::fs::read(dir.join("cmdline")).unwrap_or_default();
            let said = String::from_utf8_lossy(&said).into_owned();
            let its = [self.web, self.db]
                .into_iter()
                .find(|guest| said.contains(&slug(guest)));
            found.push(its.unwrap_or_else(|| panic!("who is {said:?}")));
        }
        found.sort();
        found.dedup();
        found
    }

    /// One turn of the controllers and the agent. The volume is never open twice, and
    /// whoever has it open is the one its attachment is for.
    async fn turn(&self) -> Vec<&'static str> {
        let volumes = TypedStore::new(self.store.clone(), CELL, "volumes");
        let nodes = TypedStore::new(self.store.clone(), CELL, "nodes");
        let disks = DiskController::new(self.attachments.clone(), self.instances.clone())
            .with_nodes(nodes.clone());
        let guards = AttachmentController::new(self.attachments.clone(), volumes)
            .with_guests(self.instances.clone(), nodes);
        let guests = InstanceController::new(self.instances.clone());
        sweep(&guests, &self.instances).await.unwrap();
        sweep(&disks, &self.instances).await.unwrap();
        sweep(&guards, &self.attachments).await.unwrap();
        self.is_open_as_attached().await;
        self.agent.resync().await;
        // Its deadline to end guests stays far away.
        assert!(self.agent.quiet_for() < Duration::from_secs(30));
        let open = self.is_open_as_attached().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        open
    }

    async fn is_open_as_attached(&self) -> Vec<&'static str> {
        let all = self.attachments.list().await.unwrap();
        let of_data = all.iter().filter(|a| a.spec.volume == DATA);
        let placed = of_data.filter(|a| !a.spec.at.is_empty());
        let placed: Vec<&str> = placed.map(|a| a.spec.instance.as_str()).collect();
        assert!(placed.len() < 2, "{placed:?}");
        let open = self.has_it_open();
        assert!(
            open.iter().all(|guest| placed.contains(guest)),
            "{open:?}, {placed:?}"
        );
        open
    }

    async fn turns_until_open_at(&self, guest: &'static str) {
        let started = Instant::now();
        while self.turn().await != [guest] {
            let web = self.read(self.web).await.map(|g| g.status.conditions);
            let db = self.read(self.db).await.map(|g| g.status.conditions);
            assert!(started.elapsed() < PATIENCE, "{web:#?}\n{db:#?}");
        }
    }

    /// Stop the guest's processor, or let it go on. The agent has no such call.
    fn stand_still(&self, guest: &str, still: bool) {
        let api = self.layout.socket(guest, "api.sock");
        let (socket, asked, wanted) = match api.exists() {
            true => {
                let call = if still { "pause" } else { "resume" };
                let asked = format!(
                    "PUT /api/v1/vm.{call} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
                );
                (api, asked, "HTTP/1.1 20")
            }
            false => {
                let call = if still { "stop" } else { "cont" };
                let hello = r#"{"execute":"qmp_capabilities"}"#;
                let asked = format!("{hello}\n{{\"execute\":\"{call}\",\"id\":\"said\"}}\n");
                (
                    self.layout.socket(guest, "qmp.sock"),
                    asked,
                    r#""id": "said""#,
                )
            }
        };
        let mut stream = UnixStream::connect(socket).unwrap();
        stream.write_all(asked.as_bytes()).unwrap();
        let wait = Some(Duration::from_secs(5));
        stream.set_read_timeout(wait).unwrap();
        let mut answer = String::new();
        while !answer.contains(wanted) {
            let mut part = [0; 1024];
            let read = stream.read(&mut part).unwrap_or(0);
            assert!(read > 0, "{asked}: {answer}");
            answer += &String::from_utf8_lossy(&part[..read]);
        }
        assert!(!answer.contains("\"error\""), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_volume_goes_to_the_next_guest_once_the_first_has_closed_it() {
    let guest = PathBuf::from(std::env::var("VELSTRA_TEST_GUEST").unwrap_or_default());
    if !can_start(&guest) {
        eprintln!("skipped: no root, no KVM, no vsock, no qemu-img or no VELSTRA_TEST_GUEST");
        return;
    }
    let here = guests_here();
    if !here.trim().is_empty() {
        eprintln!("skipped: this machine has guests:\n{here}");
        return;
    }
    for kind in [CLOUD_HYPERVISOR, QEMU] {
        match on_path(kind) {
            true => one_case(kind, &guest).await,
            false => eprintln!("skipped {kind}: not on this machine"),
        }
    }
}

async fn one_case(kind: &str, guest: &Path) {
    let dir = tempfile::tempdir().unwrap();
    let names = [a_new_name("web"), a_new_name("db")];
    let _ends = Ends(names);
    let cell = Cell::new(kind, names, dir.path(), guest);
    let [web, db] = names;
    cell.register_its_node().await;
    cell.volume(DATA).await;
    cell.guest(web, "projects/p1/volumes/root-web", &[DATA])
        .await;
    cell.guest(db, "projects/p1/volumes/root-db", &[]).await;
    cell.turns_until_open_at(web).await;

    // The second one runs, and waits.
    cell.change(db, |g| g.spec.volumes = vec![DATA.into()])
        .await;
    let started = Instant::now();
    loop {
        assert_eq!(cell.turn().await, [web]);
        let waiting = cell.read(db).await.unwrap().status;
        let said = condition(&waiting.conditions, "VolumesAttached");
        if said.is_some_and(|c| c.status == ConditionStatus::False) {
            assert_eq!(waiting.state, InstanceState::Running);
            break;
        }
        assert!(started.elapsed() < PATIENCE, "{waiting:#?}");
    }

    // A guest that stands still does not let a disk go, whatever it was asked.
    cell.stand_still(web, true);
    cell.change(web, |g| g.spec.volumes.clear()).await;
    for _ in 0..12 {
        assert_eq!(cell.turn().await, [web]);
    }
    cell.stand_still(web, false);
    cell.turns_until_open_at(db).await;
    eprintln!("ok: {kind}, taken off the list");

    // Back to the first one, because the second one is deleted while it runs.
    cell.change(web, |g| g.spec.volumes = vec![DATA.into()])
        .await;
    assert_eq!(cell.turn().await, [db]);
    cell.change(db, |g| {
        g.meta.add_finalizer(NODE_RELEASE_FINALIZER);
        g.meta.deleted_at = Some(Timestamp::now());
    })
    .await;
    cell.turns_until_open_at(web).await;
    eprintln!("ok: {kind}, the guest was deleted");
}
