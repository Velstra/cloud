//! A guest on each hypervisor, from a raw and from a qcow2 image, on each kind
//! of storage, and a second disk attached while it runs.
//!
//! What is asked is whether the format the agent states is the format that is
//! there. When it is not, a guest still starts and still reports `Running`: it
//! only finds something else on its disk. So the guest is what answers.
//!
//! Needs root, systemd and `/dev/kvm`, and says which part it skipped:
//!
//! * `VELSTRA_TEST_GUEST` — a directory with `vmlinuz` and `initrd.gz`. The
//!   initramfs prints `DISK <name> <seven bytes>` once a second for each virtio
//!   disk, read from its second sector.
//! * `VELSTRA_TEST_VG` — a volume group for LVM volumes.
//! * `VELSTRA_TEST_CEPH` — `<volume pool>,<image pool>`, reached as
//!   `client.admin`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};
use velstra_cloud_model::{
    hypervisor::{self, GuestHypervisor},
    migration::MigrationMode,
    resources::ImageFormat,
};
use velstra_cloud_nodeagent::{
    Boot, CloudHypervisorVmm, Layout, QemuVmm, Scope, Transfer, VmRequest, Vmm,
    ceph_pool::{CephConfig, CephPool},
    directory_pool::DirectoryPool,
    hostfs,
    lvm_pool::{LvmConfig, LvmPool},
    places,
    pool::{Origin, Storage},
};

const MARK: &[u8; 7] = b"VELSTRA";
const MIB: usize = 1 << 20;

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
}

/// Asked for by name where only one hypervisor is worth the time.
fn is_wanted(kind: &str) -> bool {
    if std::env::var("VELSTRA_TEST_HYPERVISOR").is_ok_and(|only| only != kind) {
        return false;
    }
    if !on_path(kind) {
        eprintln!("skipped {kind}: not on this machine");
    }
    on_path(kind)
}

/// A disk with [`MARK`] on its second sector, published as an image.
fn publish(images: &Path, format: ImageFormat) -> String {
    let raw = images.join("being-made.raw");
    let mut bytes = vec![0u8; 8 * MIB];
    bytes[512..519].copy_from_slice(MARK);
    std::fs::write(&raw, bytes).unwrap();
    let made = match format {
        ImageFormat::Raw => raw,
        ImageFormat::Qcow2 => {
            let qcow2 = images.join("being-made.qcow2");
            let done = std::process::Command::new("qemu-img")
                .args(["convert", "-f", "raw", "-O", "qcow2"])
                .args([&raw, &qcow2])
                .status()
                .unwrap();
            assert!(done.success());
            qcow2
        }
    };
    let out = std::process::Command::new("sha256sum")
        .arg(&made)
        .output()
        .unwrap();
    let stored = format!("sha256-{}", String::from_utf8_lossy(&out.stdout[..64]));
    std::fs::rename(made, images.join(&stored)).unwrap();
    stored
}

struct Machine {
    layout: Layout,
    vmm: Arc<dyn Vmm>,
}

impl Machine {
    fn new(kind: &str, dir: &Path, guest: &Path) -> Self {
        let mut layout = Layout {
            run_dir: dir.join(kind),
            image_dir: dir.join("images"),
            incoming_dir: dir.join("images/incoming"),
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
        layout.ceph.user = Some("admin".into());
        let vmm: Arc<dyn Vmm> = match kind {
            "cloud-hypervisor" => Arc::new(CloudHypervisorVmm::new(layout.clone())),
            _ => Arc::new(QemuVmm::new(layout.clone())),
        };
        Self { layout, vmm }
    }

    fn request(&self, instance: &str, volume: Option<(&str, String)>) -> VmRequest {
        let (boot_volume, boot_disk) = volume.map(|(v, at)| (v.to_string(), at)).unzip();
        VmRequest {
            devices: Vec::new(),
            instance: instance.to_string(),
            vcpus: 1,
            memory_mib: 512,
            image: "projects/p1/images/i".into(),
            root_disk_gib: 1,
            boot_disk,
            boot_volume,
            nics: vec![],
            cpu_baseline: None,
            machine_type: None,
            cloud_init: None,
        }
    }

    /// Whether the hypervisor says that these volumes are open, each at the place
    /// that is its own and by its name. The disk the agent keeps for the guest is not
    /// among them.
    async fn has_open(&self, instance: &str, volumes: &[&str]) -> Result<(), String> {
        let host = self.vmm.observe().await.map_err(|e| e.to_string())?;
        let open = host.open_disks.get(instance).cloned().unwrap_or_default();
        let mut found: Vec<_> = open.iter().map(|d| places::volume_at(&d.place)).collect();
        found.sort();
        let wanted: Vec<_> = volumes.iter().map(|v| Some(v.to_string())).collect();
        let are_named = open.iter().all(|d| d.volume == places::volume_at(&d.place));
        match found == wanted && are_named {
            true => Ok(()),
            false => Err(format!("{volumes:?} are to be open, and it says {open:?}")),
        }
    }

    async fn volumes(&self) -> BTreeMap<String, String> {
        self.vmm.observe().await.unwrap().volumes
    }

    /// Take a volume from the running guest, and wait until its process has let
    /// go of it. The one it boots from stays.
    async fn gives_back(&self, instance: &str, volume: &str, stays: &str) -> Result<(), String> {
        let started = Instant::now();
        let mut held = String::new();
        while started.elapsed() < patience() {
            // Once more, like the agent does in each pass.
            let done = match self.volumes().await.contains_key(volume) {
                true => self.vmm.close_volume(instance, volume).await,
                false => self.vmm.cleanup_detached_volume(instance, volume).await,
            };
            let after = self.volumes().await;
            match done {
                Err(why) => held = why.to_string(),
                Ok(()) if !after.contains_key(stays) => return Err(format!("{stays} is gone")),
                Ok(()) if !after.contains_key(volume) => return Ok(()),
                Ok(()) => {}
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(format!("{volume} is still held: {held}"))
    }

    /// A guest that stands still lets nothing go. Asked to, it keeps the volume,
    /// and the agent says so until the guest goes on.
    async fn keeps_while_it_stands(&self, instance: &str, volume: &str) -> Result<(), String> {
        let before = self.volumes().await;
        if !before.contains_key(volume) {
            return Err(format!("it has {volume}, and says {before:?}"));
        }
        self.stand_still(instance, true).await;
        let mut is_held = true;
        for _ in 0..2 {
            // Refused by one hypervisor and only noted by the other.
            let _ = self.vmm.close_volume(instance, volume).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
            is_held &= self.volumes().await.contains_key(volume);
        }
        self.stand_still(instance, false).await;
        match is_held {
            true => Ok(()),
            false => Err(format!("{volume} counts as released while it is open")),
        }
    }

    /// Stop the guest's processor, or let it go on. The agent has no such call.
    async fn stand_still(&self, instance: &str, still: bool) {
        let (socket, said) = match self.vmm.vmm_name() {
            "cloud-hypervisor" => {
                let call = if still { "pause" } else { "resume" };
                let asked = format!(
                    "PUT /api/v1/vm.{call} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
                );
                ("api.sock", asked)
            }
            _ => {
                let call = if still { "stop" } else { "cont" };
                let hello = r#"{"execute":"qmp_capabilities"}"#;
                ("qmp.sock", format!("{hello}\n{{\"execute\":\"{call}\"}}\n"))
            }
        };
        let mut stream = UnixStream::connect(self.layout.socket(instance, socket))
            .await
            .unwrap();
        stream.write_all(said.as_bytes()).await.unwrap();
        // Long enough to be carried out, and the answer read.
        let mut answer = vec![0; 4096];
        for _ in 0..4 {
            let wait = tokio::time::timeout(Duration::from_millis(300), stream.read(&mut answer));
            if !matches!(wait.await, Ok(Ok(read)) if read > 0) {
                break;
            }
        }
    }

    /// Wait for the guest to say it reads the mark on this disk.
    async fn reads(&self, instance: &str, disk: &str) -> Result<(), String> {
        let wanted = format!("DISK {disk} VELSTRA");
        let mut said = String::new();
        let started = Instant::now();
        while started.elapsed() < patience() {
            said = std::fs::read_to_string(self.layout.console(instance)).unwrap_or_default();
            if said.contains(&wanted) {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let tail = said.lines().rev().take(6).collect::<Vec<_>>().join(" | ");
        Err(format!("no {wanted:?} on the console: {tail}"))
    }
}

/// How long a guest may take to get to its disks. Seconds, where this machine
/// has KVM to itself; minutes, where it is a guest of a guest.
fn patience() -> Duration {
    let told = std::env::var("VELSTRA_TEST_PATIENCE").ok();
    Duration::from_secs(told.and_then(|secs| secs.parse().ok()).unwrap_or(20))
}

/// Boot from the image, attach a second volume made from it and take it away
/// again while the guest goes on with the first.
async fn one_case(
    machine: &Machine,
    pool: Option<&dyn Storage>,
    stored: &str,
    format: ImageFormat,
) -> Result<(), String> {
    let instance = "projects/p1/instances/pools-1";
    let failed = |e: velstra_cloud_nodeagent::host::HostError| e.to_string();
    // One each, because a cluster keeps an image it has.
    let name = match format {
        ImageFormat::Raw => "projects/p1/images/raw",
        ImageFormat::Qcow2 => "projects/p1/images/qcow2",
    };
    let image = || Origin::Image {
        name,
        stored: Some(stored),
        digest: None,
        source: None,
        format,
    };
    let Some(pool) = pool else {
        let digest = stored.replace('-', ":");
        let made = machine.vmm.create_disk(instance, 1, &digest, format).await;
        made.map_err(failed)?;
        let request = machine.request(instance, None);
        machine.vmm.start(&request).await.map_err(failed)?;
        let mut read = machine.reads(instance, "vda").await;
        if read.is_ok() {
            read = machine.has_open(instance, &[]).await;
        }
        machine.vmm.delete(instance).await.map_err(failed)?;
        return read;
    };
    // A dot and an ending that means something elsewhere: names decide nothing.
    let (root, data) = ("projects/p1/volumes/root.qcow2", "projects/p1/volumes/data");
    for volume in [root, data] {
        // Left by a case that failed; usually there is none.
        let _ = pool.destroy(volume).await;
        let made = pool.provision(volume, 1, image(), None).await;
        made.map_err(failed)?;
    }
    let (at_root, at_data) = (pool.at(root).await.unwrap(), pool.at(data).await.unwrap());
    let request = machine.request(instance, Some((root, at_root)));
    machine.vmm.start(&request).await.map_err(failed)?;
    let mut read = machine.reads(instance, "vda").await;
    if read.is_ok() {
        read = match machine
            .vmm
            .open_volume(instance, data, &at_data, false, Default::default())
            .await
        {
            Ok(_) => machine.reads(instance, "vdb").await,
            Err(e) => Err(format!("attaching: {e}")),
        };
    }
    if read.is_ok() {
        read = machine.has_open(instance, &[data, root]).await;
    }
    if read.is_ok() {
        read = machine.keeps_while_it_stands(instance, data).await;
    }
    if read.is_ok() {
        read = machine.gives_back(instance, data, root).await;
    }
    // While the guest runs: LVM and Ceph refuse a volume that is still open.
    if read.is_ok() {
        read = pool.destroy(data).await.map_err(failed);
    }
    machine.vmm.delete(instance).await.map_err(failed)?;
    if read.is_err() {
        let _ = pool.destroy(data).await;
    }
    pool.destroy(root).await.map_err(failed)?;
    read
}

fn pools(dir: &Path) -> Vec<(&'static str, Option<Box<dyn Storage>>)> {
    let images = dir.join("images");
    let mut pools: Vec<(&'static str, Option<Box<dyn Storage>>)> = vec![
        ("local", None),
        (
            "directory",
            Some(Box::new(DirectoryPool::new(dir.join("pool"), &images))),
        ),
    ];
    match std::env::var("VELSTRA_TEST_VG") {
        Ok(group) => {
            let mut config = LvmConfig::new(&group);
            config.images = Some(images.clone());
            config.patience = std::time::Duration::from_secs(120);
            pools.push(("lvm", Some(Box::new(LvmPool::new(config)))));
        }
        Err(_) => eprintln!("skipped lvm: no VELSTRA_TEST_VG"),
    }
    match std::env::var("VELSTRA_TEST_CEPH") {
        Ok(both) => {
            let (volumes, of_images) = both.split_once(',').expect("two pools");
            let mut config = CephConfig::new(volumes, of_images);
            config.user = "client.admin".into();
            config.images = Some(images);
            pools.push(("ceph", Some(Box::new(CephPool::new(config)))));
        }
        Err(_) => eprintln!("skipped ceph: no VELSTRA_TEST_CEPH"),
    }
    pools
}

#[tokio::test]
async fn a_guest_reads_its_disks_on_every_pool() {
    let Some(guest) = std::env::var_os("VELSTRA_TEST_GUEST").map(PathBuf::from) else {
        eprintln!("skipped: no VELSTRA_TEST_GUEST");
        return;
    };
    // Short, because a unix socket path is capped at 108 bytes.
    let dir = tempfile::Builder::new()
        .prefix("vp")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir_all(dir.path().join("images/incoming")).unwrap();
    std::fs::create_dir_all(dir.path().join("pool")).unwrap();
    let mut wrong = Vec::new();
    for format in [ImageFormat::Raw, ImageFormat::Qcow2] {
        let stored = publish(&dir.path().join("images"), format);
        assert!(hostfs::stored_as(&stored.replace('-', ":")).is_some());
        for kind in ["qemu-system-x86_64", "cloud-hypervisor"] {
            if !is_wanted(kind) {
                continue;
            }
            let machine = Machine::new(kind, dir.path(), &guest);
            for (name, pool) in pools(dir.path()) {
                // Cloud Hypervisor has no RBD driver, and the agent says so.
                if name == "ceph" && kind == "cloud-hypervisor" {
                    continue;
                }
                let case = format!("{kind}, {name}, {format:?}");
                match one_case(&machine, pool.as_deref(), &stored, format).await {
                    Ok(()) => eprintln!("ok: {case}"),
                    Err(why) => wrong.push(format!("{case}: {why}")),
                }
                // Not worth waiting for the others, which are the same guest.
                assert!(wrong.len() < 3, "{}", wrong.join("\n"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Of a running guest: its release, which is this node's, and the machine type
/// it was started with. One that this QEMU does not have becomes its newest.
#[tokio::test]
async fn a_running_guest_is_what_it_was_started_with() {
    let Some(guest) = std::env::var_os("VELSTRA_TEST_GUEST").map(PathBuf::from) else {
        eprintln!("skipped: no VELSTRA_TEST_GUEST");
        return;
    };
    let dir = tempfile::Builder::new()
        .prefix("vm")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir_all(dir.path().join("images/incoming")).unwrap();
    let stored = publish(&dir.path().join("images"), ImageFormat::Raw);
    for kind in ["qemu-system-x86_64", "cloud-hypervisor"] {
        if !is_wanted(kind) {
            continue;
        }
        let machine = Machine::new(kind, dir.path(), &guest);
        let node = machine.vmm.observe().await.unwrap().hypervisor.unwrap();
        let newest = hypervisor::newest(&node.machine_types);
        let older = node
            .machine_types
            .iter()
            .find(|t| Some(*t) != newest.as_ref());
        assert_eq!(older.is_some(), kind.starts_with("qemu"), "{node:?}");
        for (given, wanted) in [
            (older.cloned(), older.cloned()),
            (Some("pc-i440fx-99.0".to_string()), newest),
        ] {
            let has = runs_with(&machine, &stored, given).await;
            assert!(
                has.version.starts_with(&node.version),
                "{has:?} on {node:?}"
            );
            assert_eq!(has.machine_type, wanted.unwrap_or_default());
        }
        eprintln!("ok: {kind} {}", node.version);
    }
}

async fn runs_with(machine: &Machine, stored: &str, given: Option<String>) -> GuestHypervisor {
    let instance = "projects/p1/instances/machine-1";
    let digest = stored.replace('-', ":");
    let made = machine
        .vmm
        .create_disk(instance, 1, &digest, ImageFormat::Raw)
        .await;
    made.unwrap();
    let request = VmRequest {
        machine_type: given,
        ..machine.request(instance, None)
    };
    machine.vmm.start(&request).await.unwrap();
    let mut seen = None;
    let started = Instant::now();
    while seen.is_none() && started.elapsed() < patience() {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let host = machine.vmm.observe().await.unwrap();
        seen = host.hypervisors.get(instance).cloned();
    }
    machine.vmm.delete(instance).await.unwrap();
    seen.expect("it runs and says under what")
}

/// From one VMM to another next to it, over a unix socket. The platform moves a
/// guest only to another node; this is the same transfer without needing one.
/// With a disk of its own, and booted from a volume with a second one attached:
/// that one can still be taken away where the guest arrived.
#[tokio::test]
async fn a_guest_moves_to_another_vmm() {
    let Some(guest) = std::env::var_os("VELSTRA_TEST_GUEST").map(PathBuf::from) else {
        eprintln!("skipped: no VELSTRA_TEST_GUEST");
        return;
    };
    // The other one cannot: its guest's vsock address is taken until it is gone.
    if !is_wanted("cloud-hypervisor") {
        return;
    }
    let dir = tempfile::Builder::new()
        .prefix("vl")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::create_dir_all(dir.path().join("images/incoming")).unwrap();
    std::fs::create_dir_all(dir.path().join("pool")).unwrap();
    let stored = publish(&dir.path().join("images"), ImageFormat::Raw);
    let machine = Machine::new("cloud-hypervisor", dir.path(), &guest);
    let instance = "projects/p1/instances/moves-1";

    let digest = stored.replace('-', ":");
    let made = machine
        .vmm
        .create_disk(instance, 1, &digest, ImageFormat::Raw)
        .await;
    made.unwrap();
    let request = machine.request(instance, None);
    let own_disk = moves(&machine, &request, &[]).await;
    machine.vmm.delete(instance).await.unwrap();

    let pool = DirectoryPool::new(dir.path().join("pool"), dir.path().join("images"));
    let (root, data) = ("projects/p1/volumes/root", "projects/p1/volumes/data");
    for volume in [root, data] {
        let image = Origin::Image {
            name: "projects/p1/images/raw",
            stored: Some(&stored),
            digest: None,
            source: None,
            format: ImageFormat::Raw,
        };
        pool.provision(volume, 1, image, None).await.unwrap();
    }
    let at_root = pool.at(root).await.unwrap();
    let at_data = pool.at(data).await.unwrap();
    let request = machine.request(instance, Some((root, at_root)));
    let mut volumes = moves(&machine, &request, &[(data, &at_data)]).await;
    if volumes.is_ok() {
        volumes = machine.gives_back(instance, data, root).await;
    }
    machine.vmm.delete(instance).await.unwrap();
    assert_eq!((own_disk, volumes), (Ok(()), Ok(())));
}

/// Start it, attach these, move it, and see it go on in another process.
async fn moves(
    machine: &Machine,
    request: &VmRequest,
    attached: &[(&str, &str)],
) -> Result<(), String> {
    let (vmm, instance) = (&machine.vmm, request.instance.as_str());
    let failed = |e: velstra_cloud_nodeagent::host::HostError| e.to_string();
    vmm.start(request).await.map_err(failed)?;
    machine.reads(instance, "vda").await?;
    for (volume, at) in attached {
        let opened = vmm.open_volume(instance, volume, at, false, Default::default());
        opened.await.map_err(failed)?;
        machine.reads(instance, "vdb").await?;
    }
    let runs_as = async || {
        let host = vmm.observe().await.unwrap();
        host.vms.get(instance).and_then(|vm| vm.pid)
    };
    let before = runs_as().await.ok_or("it runs without a process")?;
    let url = vmm
        .prepare_receiver(request, &[], MigrationMode::Live)
        .await;
    let transfer = Transfer {
        instance: instance.to_string(),
        url: url.map_err(failed)?,
        mode: MigrationMode::Live,
        downtime_ms: 300,
        timeout_s: 60,
        connections: 1,
    };
    assert!(transfer.url.starts_with("unix:"), "{}", transfer.url);
    vmm.send(&transfer).await.map_err(failed)?;
    let started = Instant::now();
    while runs_as().await.is_none_or(|pid| pid == before) {
        if started.elapsed() > patience() {
            let vms = vmm.observe().await.unwrap().vms;
            return Err(format!("it never arrived: {:?}", vms.get(instance)));
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    // The console begins anew where it arrives.
    machine.reads(instance, "vda").await
}
