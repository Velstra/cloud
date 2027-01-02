//! A machine in a process.
//!
//! This is not a mock. It is a hypervisor with the behaviours that matter —
//! guests that keep running when the agent goes away, a start that refuses if
//! the image or disk is missing, a guest that can be made to crash on demand —
//! so the whole platform can be exercised end to end on a laptop, in a CI
//! runner, and in every test in this repository.
//!
//! The one rule it holds to: **the machine outlives the agent**. A [`FakeVmm`]
//! clone is a second handle onto the same host, the way a second process on a
//! real node sees the same VMs; it is never a second machine. That is what
//! makes "drop the agent, build another, watch it re-derive" a real test rather
//! than a rehearsal.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use velstra_cloud_model::{
    carried::{Arriving, DeviceOptions},
    handover::ReceiverPhase,
    meta::Timestamp,
    migration::MigrationMode,
    resources::{Capacity, InstanceState, NetworkSpec, PortSpec},
    security::ResolvedRule,
};

use crate::{
    disk_transfer::DiskHere,
    host::{
        Datapath, HostError, HostState, OpenDisk, ProgrammedPort, ReceivedVolume, Receiver, Result,
        Transfer, VmObservation, VmRequest, Vmm,
    },
    hostfs::Layout,
    image_fetch::ImageSource,
};

/// How much a single `send` copies before it either lands or fails.
///
/// The number is arbitrary; that it is copied *before* a failure is not. A
/// pre-copy transfer that dies half way has still moved memory, and the
/// destination has to be able to say how much — otherwise a test of a failed
/// migration cannot tell "nothing was attempted" from "it got most of the way".
const PROGRESS_MIB: u64 = 512;

/// Something that can be made to fail, so a test can ask what the agent does
/// about it rather than assume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Fault {
    Start,
    Stop,
    Delete,
    Disk,
    Pull,
    OpenVolume,
    LimitVolume,
    CloseVolume,
    PrepareReceiver,
    LimitReceived,
    TearDownReceiver,
    Send,
    CancelSend,
}

/// How a hypervisor shows the PCI devices of a guest that holds some, when it does not
/// simply name them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevicesShown {
    /// The guest runs, and there is no word of them yet.
    Late,
    /// It does not answer: the guest looks failed, its process is still there, and
    /// nobody can say what it holds.
    Silent,
    /// It is not in the list of guests, and nobody can say what it holds.
    Unlisted,
}

/// The processor every fake machine reports unless a test says otherwise.
fn ordinary_cpu() -> velstra_cloud_model::cpu::NodeCpu {
    let flags: BTreeSet<String> = [
        "cx16", "lahf_lm", "popcnt", "sse3", "sse4_1", "sse4_2", "ssse3", "avx", "avx2", "bmi1",
        "bmi2", "f16c", "fma", "lzcnt", "movbe",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    velstra_cloud_model::cpu::NodeCpu {
        arch: "x86_64".into(),
        vendor: "GenuineIntel".into(),
        model_name: "Intel(R) Xeon(R) Gold 6248R".into(),
        presents: "host".into(),
        presented_flags: flags.clone(),
        flags,
        can_mask: true,
        ..Default::default()
    }
}

#[derive(Default)]
struct Machine {
    /// Guests that run on the destination while this end has not heard of it:
    /// paused here, and not to be resumed.
    landed: BTreeSet<String>,
    /// Guests that run in the process they arrived in.
    arrived: BTreeSet<String>,
    /// Hypervisors that are there and answer nothing.
    silent: BTreeSet<String>,
    /// Answer, and not whether they have a guest.
    unclear: BTreeSet<String>,
    /// How long ending any of them takes.
    ending_takes: std::time::Duration,
    /// Guests that arrive in the moment their receiver is closed, in a
    /// hypervisor that then says nothing.
    arriving_unheard: BTreeSet<String>,
    /// Receivers that ended while they waited, and left something behind.
    dead_receivers: BTreeSet<String>,
    /// Receivers whose setting up ended halfway: a process, and no URL.
    half_made: BTreeSet<String>,
    /// How often each guest was really booted here.
    boots: BTreeMap<String, usize>,
    /// Guests whose transfer goes on although it was cancelled.
    unstoppable: BTreeSet<String>,
    /// What other machines can reach this one at. Part of every URL it hands
    /// out, so a test reading a published URL can see which node it points at.
    id: String,
    vms: BTreeMap<String, VmObservation>,
    /// Guests whose plug was pulled, in order. A test about escalation has to
    /// tell a graceful stop from a kill, and the observation alone cannot:
    /// both end with the guest not running.
    killed: Vec<String>,
    /// Guests that ignore the power button. `stop` is ACPI — a *request* — and
    /// a guest with no ACPI daemon, or one that is wedged, simply goes on
    /// running. Without a fake that can do this, every escalation path reads as
    /// working because the fake always obeys.
    deaf: BTreeSet<String>,
    disks: BTreeSet<String>,
    /// How long making a disk takes.
    disk_takes: std::time::Duration,
    /// Those anybody has asked about.
    disks_looked_at: BTreeSet<String>,
    /// Those whose storage does not answer.
    stuck_disks: BTreeSet<String>,
    /// The kernel shows none of the guests, as from a wrong slice.
    hidden: bool,
    old_kernel: bool,
    /// Reading the whole machine takes this long.
    observing_takes: std::time::Duration,
    observing_fails: bool,
    /// Reading it takes the thread with it for this long.
    observing_blocks: std::time::Duration,
    /// For how long the first question about one of them is waited for.
    stuck_disk_takes: std::time::Duration,
    /// How big each root disk is, as the fake was asked to make it.
    disk_gib: BTreeMap<String, u64>,
    /// How old a test says a cached image is, in seconds.
    image_ages: BTreeMap<String, u64>,
    images: BTreeSet<String>,
    fetching: BTreeSet<String>,
    /// Disks this fake machine claims to have, so a test can drive the console's
    /// disk picker without a machine that has spare disks.
    devices: Vec<velstra_cloud_model::ceph::BlockDevice>,
    ceph: Option<velstra_cloud_model::ceph::NodeCeph>,
    /// What this fake machine claims its processor is.
    ///
    /// An ordinary one by default, and the *same* one on every fake machine,
    /// because a homogeneous cell is what a test about something else needs
    /// underneath it. A test that wants the "agent too old to report" case
    /// sets this to `None` with [`FakeVmm::with_cpu`] and gets the refusal
    /// that follows from it.
    cpu: Option<velstra_cloud_model::cpu::NodeCpu>,
    /// PCI devices this fake machine claims to have, so a test can drive the
    /// passthrough paths without hardware.
    pci_devices: Vec<velstra_cloud_model::pci::PciDevice>,
    /// Where each pulled image was told to come from, so a test can assert the
    /// node was handed the *right* source and not merely that it pulled.
    pulled_from: BTreeMap<String, String>,
    pulled_with_roots: BTreeMap<String, Vec<std::path::PathBuf>>,
    volumes: BTreeMap<String, String>,
    open_disks: BTreeMap<String, Vec<OpenDisk>>,
    /// Like QEMU, whose receiver knows only what it was started with.
    receives_with_volumes: bool,
    leaves_ports_down: bool,
    /// How each open volume is plugged in, where that is said.
    device_options: BTreeMap<String, DeviceOptions>,
    /// What each receiver was started with.
    received: BTreeMap<String, BTreeMap<String, ReceivedVolume>>,
    /// Guests whose hypervisor does not answer what it has open.
    silent_on_disks: BTreeSet<String>,
    /// Guests that do not show their PCI devices as they should, and how.
    devices_shown: BTreeMap<String, DevicesShown>,
    /// Whether it cannot say who runs here.
    may_run_others: bool,
    /// What each open volume was throttled to, as the VMM was told.
    throttled: BTreeMap<String, velstra_cloud_model::throttle::Limits>,
    receivers: BTreeMap<String, Receiver>,
    /// Transfers this machine has begun and not yet finished, and where each
    /// one is going.
    sending: BTreeMap<String, String>,
    /// Guests that were sent, until it is known that they stayed.
    noted_as_sent: BTreeSet<String>,
    /// Instances whose transfer is to stay in flight until a test says
    /// otherwise, so the agent can be asked what it does *during* a move.
    stalled: BTreeSet<String>,
    /// Every transfer from this machine stays in flight until a test lands it.
    /// See [`FakeVmm::drive_transfers`].
    driven: bool,
    /// How often each thing was asked for, per target. A test that wants to
    /// know an action did not happen twice asks here.
    counts: BTreeMap<(Fault, String), usize>,
    faults: BTreeMap<(Fault, String), String>,
    /// Images whose server says nothing.
    slow_images: BTreeSet<String>,
    next_pid: u32,
    next_port: u16,
    capacity: Capacity,
    /// Where the URLs this machine publishes lead. Shared with every other
    /// machine on the same network.
    network: FakeNetwork,
    /// Which directory the disks are in. Machines with the same one see each
    /// other's.
    state_dir_id: String,
    /// What this machine has written down beside a root disk: guest to move.
    expects: BTreeMap<String, String>,
    /// Root disks that a move has copied here: guest to move.
    copied: BTreeMap<String, String>,
    /// The ids written beside root disks: guest to id.
    disk_ids: BTreeMap<String, String>,
    /// Guests beside whose root disk nothing can be read or written.
    stuck_ids: BTreeSet<String>,
    /// The ids of the disks it has noted as deleted.
    deleted: BTreeSet<String>,
    /// Neither the disks nor what is noted beside them is there.
    is_unmounted: bool,
    /// The disk has no room for another file.
    writes_no_ids: bool,
    /// Guests whose next delete fails after it has removed the disk.
    ends_halfway: BTreeSet<String>,
    /// Root disks that a move has copied from here: guest to move.
    sent: BTreeMap<String, String>,
}

/// The name of the directory all machines on one [`FakeNetwork`] share.
const SHARED_DIR: &str = "one-directory";

/// The wire between two machines: a map from a published URL to whatever is
/// listening behind it.
///
/// This exists because a migration is the one thing a node cannot do alone, and
/// a fake that could not connect two of them would leave the interesting half
/// of the feature untested. The reference is weak on purpose — a machine that
/// has been dropped is a node that is gone, and sending to it must fail the way
/// sending to a dead node fails, not resurrect it.
#[derive(Clone, Default)]
pub struct FakeNetwork {
    wires: Arc<Mutex<BTreeMap<String, Weak<Mutex<Machine>>>>>,
    /// Every machine on it, so that a receiver that goes away can be noticed by
    /// whoever was sending to it.
    hosts: Arc<Mutex<Vec<Weak<Mutex<Machine>>>>>,
}

impl FakeNetwork {
    pub fn new() -> Self {
        Self::default()
    }

    /// A machine on this network, reachable by the URLs it publishes.
    pub fn host(&self, id: &str) -> FakeVmm {
        let vmm = FakeVmm::new();
        {
            let mut m = vmm.machine.lock().unwrap();
            m.id = id.to_string();
            m.network = self.clone();
            m.state_dir_id = SHARED_DIR.into();
        }
        self.hosts
            .lock()
            .unwrap()
            .push(Arc::downgrade(&vmm.machine));
        vmm
    }

    /// The machines that see the disks in this directory.
    fn sharing(&self, state_dir_id: &str) -> Vec<Arc<Mutex<Machine>>> {
        let hosts = self.hosts.lock().unwrap();
        let hosts = hosts.iter().filter_map(Weak::upgrade);
        hosts
            .filter(|host| host.lock().unwrap().state_dir_id == state_dir_id)
            .collect()
    }

    fn listen(&self, url: &str, machine: &Arc<Mutex<Machine>>) {
        self.wires
            .lock()
            .unwrap()
            .insert(url.to_string(), Arc::downgrade(machine));
    }

    fn hang_up(&self, url: &str) {
        self.wires.lock().unwrap().remove(url);
    }

    /// Whoever was sending to `url` finds the connection closed, and keeps the
    /// guest it has.
    fn break_off(&self, instance: &str, url: &str) {
        for machine in self.hosts.lock().unwrap().iter().filter_map(Weak::upgrade) {
            let mut m = machine.lock().unwrap();
            if m.sending.get(instance).is_some_and(|to| to == url) {
                m.sending.remove(instance);
            }
        }
    }

    /// The guest's new hypervisor ended before the source had heard from it. The
    /// source finds the connection closed and resumes the copy it has.
    fn break_off_landed(&self, instance: &str) {
        for machine in self.hosts.lock().unwrap().iter().filter_map(Weak::upgrade) {
            let mut m = machine.lock().unwrap();
            if m.landed.remove(instance) {
                m.sending.remove(instance);
            }
        }
    }

    fn dial(&self, url: &str) -> Option<Arc<Mutex<Machine>>> {
        self.wires.lock().unwrap().get(url)?.upgrade()
    }
}

/// An in-process hypervisor. Cloning shares the machine.
#[derive(Clone)]
pub struct FakeVmm {
    machine: Arc<Mutex<Machine>>,
    /// Where this fake pretends a guest's disk is, when a test has given it
    /// one. A real file, because the one caller reads the bytes and hashes
    /// them — a fake that handed out a path to nothing could not be used to
    /// prove that a capture copies anything.
    disks_on_disk: Arc<Mutex<BTreeMap<String, std::path::PathBuf>>>,
    /// Why this fake starts nothing, for a test about a refused hypervisor.
    refusing: Arc<Mutex<Option<String>>>,
    /// Where it really brings images to, for a test about their servers.
    fetches_to: Option<Layout>,
}

impl Default for FakeVmm {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeVmm {
    /// What one open volume was throttled to, as this VMM was told.
    ///
    /// The ceiling travels from a pool, through a controller, onto the
    /// attachment and into the VMM. Each hop can drop it silently, and this is
    /// what lets a test say it did not.
    pub fn throttle_on(&self, volume: &str) -> Option<velstra_cloud_model::throttle::Limits> {
        self.machine
            .lock()
            .expect("the fake machine is never poisoned")
            .throttled
            .get(volume)
            .copied()
    }

    pub fn new() -> Self {
        Self {
            machine: Arc::new(Mutex::new(Machine {
                id: "fake".to_string(),
                // The same processor on every fake machine, so a cell built
                // out of them is homogeneous — which is what a test about
                // something other than CPUs needs underneath it.
                cpu: Some(ordinary_cpu()),
                next_pid: 1000,
                next_port: 4900,
                capacity: Capacity {
                    vcpus: 32,
                    memory_mib: 131_072,
                    disk_gib: 4096,
                    numa_free_mib: vec![65_536, 65_536],
                    hugepages_1gi: 0,
                },
                ..Default::default()
            })),
            disks_on_disk: Arc::new(Mutex::new(BTreeMap::new())),
            refusing: Arc::new(Mutex::new(None)),
            fetches_to: None,
        }
    }

    /// This machine without the storage the others share: it has a directory of its
    /// own at the same place.
    pub fn loses_the_shared_storage(&self) {
        let (network, shared, written) = {
            let mut m = self.machine.lock().unwrap();
            let own = format!("only-on-{}", m.id);
            let shared = std::mem::replace(&mut m.state_dir_id, own);
            (m.network.clone(), shared, std::mem::take(&mut m.expects))
        };
        // What it has written there stays there.
        if let Some(other) = network.sharing(&shared).first() {
            other.lock().unwrap().expects.extend(written);
        }
    }

    /// The machines that have the storage of this one, and this one.
    fn sharing(&self) -> Vec<Arc<Mutex<Machine>>> {
        let (network, id) = {
            let m = self.machine.lock().unwrap();
            (m.network.clone(), m.state_dir_id.clone())
        };
        network.sharing(&id)
    }

    /// This machine with a copy of the shared storage in its place: every disk is there,
    /// and it is another one.
    pub fn gets_a_copy_of_the_shared_storage(&self) {
        let disks: Vec<String> = self
            .sharing()
            .iter()
            .flat_map(|host| host.lock().unwrap().disks.clone())
            .collect();
        let of = |host: &Arc<Mutex<Machine>>| host.lock().unwrap().disk_ids.clone();
        let ids: BTreeMap<String, String> = self.sharing().iter().flat_map(of).collect();
        self.loses_the_shared_storage();
        let mut m = self.machine.lock().unwrap();
        m.disks.extend(disks);
        m.disk_ids.extend(ids);
    }

    /// How large the disk of this guest is, in whichever machine's hands it was made.
    fn disk_in_reach(&self, instance: &str) -> Option<u64> {
        if self.machine.lock().unwrap().is_unmounted {
            return None;
        }
        let (network, id) = {
            let m = self.machine.lock().unwrap();
            if m.disks.contains(instance) {
                return Some(m.disk_gib.get(instance).copied().unwrap_or(0));
            }
            (m.network.clone(), m.state_dir_id.clone())
        };
        network.sharing(&id).iter().find_map(|host| {
            let m = host.lock().unwrap();
            let size = || m.disk_gib.get(instance).copied().unwrap_or(0);
            m.disks.contains(instance).then(size)
        })
    }

    /// Whether the storage with the root disks is mounted here.
    pub fn is_mounted(&self, is: bool) {
        self.machine.lock().unwrap().is_unmounted = !is;
    }

    /// The disks this machine has noted as deleted.
    pub fn noted_as_deleted(&self) -> BTreeSet<String> {
        self.machine.lock().unwrap().deleted.clone()
    }

    /// The root disk of this guest is here, and a move has copied it.
    pub fn has_a_copy(&self, instance: &str, migration: &str) {
        let mut m = self.machine.lock().unwrap();
        m.disks.insert(instance.to_string());
        m.copied.insert(instance.into(), migration.into());
        m.disk_ids.insert(instance.into(), migration.into());
    }

    /// The same by an agent that gives no ids: what was beside the disk is still there.
    pub fn has_a_copy_by_an_older_agent(&self, instance: &str, migration: &str) {
        let mut m = self.machine.lock().unwrap();
        m.disks.insert(instance.to_string());
        m.copied.insert(instance.into(), migration.into());
    }

    /// What is beside the root disk of this guest, or nothing.
    pub fn has_the_id(&self, instance: &str, id: Option<&str>) {
        for host in self.sharing() {
            host.lock().unwrap().disk_ids.remove(instance);
        }
        if let Some(id) = id {
            let mut m = self.machine.lock().unwrap();
            m.disk_ids.insert(instance.into(), id.into());
        }
    }

    /// Nothing can be read or written beside the root disk of this guest.
    pub fn has_a_stuck_id(&self, instance: &str, is: bool) {
        let mut m = self.machine.lock().unwrap();
        match is {
            true => m.stuck_ids.insert(instance.to_string()),
            false => m.stuck_ids.remove(instance),
        };
    }

    /// There is no room to write an id beside a root disk.
    pub fn cannot_write_ids(&self, is: bool) {
        self.machine.lock().unwrap().writes_no_ids = is;
    }

    /// The next delete of this guest makes room by removing its disk, and then fails.
    pub fn delete_ends_halfway(&self, instance: &str) {
        let mut m = self.machine.lock().unwrap();
        m.ends_halfway.insert(instance.to_string());
    }

    /// A move has copied the root disk of this guest from here.
    pub fn has_sent(&self, instance: &str, migration: &str) {
        let mut m = self.machine.lock().unwrap();
        m.sent.insert(instance.into(), migration.into());
    }

    /// Start nothing from here on, or start guests again with `None`.
    pub fn refuse_to_start(&self, why: Option<&str>) {
        *self.refusing.lock().expect("never poisoned") = why.map(str::to_string);
    }

    /// Put a running guest on the machine with no request behind it — the
    /// state a node is in when a guest outlives its instance record.
    /// A guest running on this machine that this agent did not make.
    ///
    /// What a second node agent on the same box sees: the unit is there, the
    /// disk is under somebody else's state directory. It is not this agent's
    /// to stop, and until the sweep learned that, it stopped it.
    pub fn start_detached_elsewhere(&self, instance: &str) {
        self.start_detached(instance);
        self.machine
            .lock()
            .expect("the fake machine is never poisoned")
            .disks
            .remove(instance);
    }

    pub fn start_detached(&self, instance: &str) {
        let mut m = self.machine.lock().unwrap();
        // With its disk, because a guest this agent started has one under this
        // agent's own state directory — and that is what tells its guests from
        // another agent's on the same machine.
        m.disks.insert(instance.to_string());
        let pid = m.next_pid;
        m.next_pid += 1;
        m.vms.insert(
            instance.to_string(),
            VmObservation {
                size: None,
                console_tail: String::new(),
                console_bytes: 0,
                devices: Vec::new(),
                state: InstanceState::Running,
                pid: Some(pid),
                started_at: Some(Timestamp::now()),
            },
        );
    }

    /// Nudge the free-memory readings by `mib`, the way any two looks at
    /// /proc disagree on a busy machine.
    pub fn wobble_free_memory(&self, mib: u64) {
        let mut m = self.machine.lock().unwrap();
        m.capacity.memory_mib = m.capacity.memory_mib.saturating_sub(mib);
        for n in &mut m.capacity.numa_free_mib {
            *n = n.saturating_sub(mib / 2);
        }
    }

    /// Say how long ago an image was fetched, so a cache sweep can be
    /// exercised without waiting a month for one.
    pub fn image_fetched_secs_ago(&self, stored_as: &str, seconds: u64) {
        self.machine
            .lock()
            .unwrap()
            .image_ages
            .insert(stored_as.to_string(), seconds);
    }

    /// Give a guest a real file to be its disk.
    ///
    /// A real one, because the one caller that asks — making an image out of a
    /// guest — reads the bytes and hashes them. A fake that handed out a path
    /// to nothing could not be used to prove that a capture copies anything.
    pub fn with_disk_file(&self, instance: &str, path: std::path::PathBuf) {
        self.disks_on_disk
            .lock()
            .unwrap()
            .insert(instance.to_string(), path);
    }

    pub fn with_capacity(capacity: Capacity) -> Self {
        let vmm = Self::new();
        vmm.set_capacity(capacity);
        vmm
    }

    /// Resize a machine that already exists — one made by
    /// [`FakeNetwork::host`], which has a wire and a name but the default size.
    pub fn set_capacity(&self, capacity: Capacity) {
        self.machine.lock().unwrap().capacity = capacity;
    }

    /// Give this machine some disks.
    ///
    /// A real VMM reports what `lsblk` says; this is how a test says the same
    /// thing. It matters for the Ceph pass, which decides whether a disk may be
    /// consumed from this list and from nothing else.
    pub fn with_devices(self, devices: Vec<velstra_cloud_model::ceph::BlockDevice>) -> Self {
        self.machine.lock().unwrap().devices = devices;
        self
    }

    /// Fetch images as a real node does.
    pub fn fetching_to(self, layout: Layout) -> Self {
        Self {
            fetches_to: Some(layout),
            ..self
        }
    }

    /// Whether the server of this image says nothing, so that it stays on its way.
    pub fn image_is_slow(&self, image: &str, is_slow: bool) {
        let slow = &mut self.machine.lock().unwrap().slow_images;
        match is_slow {
            true => slow.insert(image.to_string()),
            false => slow.remove(image),
        };
    }

    /// The same for hardware that can be handed to a guest.
    pub fn with_pci_devices(self, devices: Vec<velstra_cloud_model::pci::PciDevice>) -> Self {
        self.machine.lock().unwrap().pci_devices = devices;
        self
    }

    /// Make the next attempt at `what` on `target` fail, until healed.
    pub fn fail(&self, what: Fault, target: &str, why: &str) {
        self.machine
            .lock()
            .unwrap()
            .faults
            .insert((what, target.to_string()), why.to_string());
    }

    pub fn heal(&self, what: Fault, target: &str) {
        self.machine
            .lock()
            .unwrap()
            .faults
            .remove(&(what, target.to_string()));
    }

    /// The guest died in a way the machine could not repair — the VMM exited
    /// and the object it left behind says so. It has nothing open any more.
    pub fn crash(&self, instance: &str) {
        let mut m = self.machine.lock().unwrap();
        if let Some(vm) = m.vms.get_mut(instance) {
            vm.state = InstanceState::Failed;
            vm.pid = None;
            vm.devices.clear();
        }
        for disk in m.open_disks.remove(instance).unwrap_or_default() {
            if let Some(volume) = disk.volume {
                m.volumes.remove(&volume);
            }
        }
    }

    /// The whole machine forgot: a host reboot, or a VMM that vanished without
    /// leaving anything behind.
    pub fn vanish(&self, instance: &str) {
        let mut m = self.machine.lock().unwrap();
        m.vms.remove(instance);
        m.let_go_of_disks(instance);
    }

    /// A disk this guest has open, whoever opened it and when.
    pub fn has_open(&self, instance: &str, disk: OpenDisk) {
        let mut m = self.machine.lock().unwrap();
        if let Some(volume) = &disk.volume {
            m.volumes.insert(volume.clone(), "/dev/vdb".into());
        }
        m.open_disks
            .entry(instance.to_string())
            .or_default()
            .push(disk);
    }

    /// Like QEMU: a receiver has the volumes it was started with, and takes no guest
    /// that has others.
    pub fn receives_with_volumes(&self, does: bool) {
        self.machine.lock().unwrap().receives_with_volumes = does;
    }

    /// Like QEMU: a tap that is down stays down when a guest starts on it.
    pub fn leaves_ports_down(&self, does: bool) {
        self.machine.lock().unwrap().leaves_ports_down = does;
    }

    /// The volumes that can be written to on this machine: those of a guest that is
    /// not on its way out. A receiver that waits has none.
    pub fn may_write(&self) -> BTreeSet<String> {
        let m = self.machine.lock().unwrap();
        let guests = m.vms.iter().filter(|(_, vm)| is_up(vm));
        let guests = guests.filter(|(guest, _)| !m.landed.contains(*guest));
        let open = guests.filter_map(|(guest, _)| m.open_disks.get(guest));
        open.flatten().filter_map(|d| d.volume.clone()).collect()
    }

    /// The volumes the receiver for this guest was started with.
    pub fn received(&self, instance: &str) -> BTreeMap<String, ReceivedVolume> {
        let m = self.machine.lock().unwrap();
        m.received.get(instance).cloned().unwrap_or_default()
    }

    /// Another way of being plugged in than any agent here would choose.
    pub fn is_plugged_in_with(&self, volume: &str, name: &str, value: &str) {
        let mut m = self.machine.lock().unwrap();
        let options = m.device_options.entry(volume.to_string()).or_default();
        options.insert(name.to_string(), value.to_string());
    }

    /// Whether the hypervisor of this guest leaves the question for its disks
    /// unanswered.
    pub fn does_not_say_its_disks(&self, instance: &str, is_silent: bool) {
        let mut m = self.machine.lock().unwrap();
        match is_silent {
            true => m.silent_on_disks.insert(instance.to_string()),
            false => m.silent_on_disks.remove(instance),
        };
    }

    /// Whether, and how, the hypervisor of this guest hides which devices it holds.
    pub fn shows_its_devices(&self, instance: &str, how: Option<DevicesShown>) {
        let shown = &mut self.machine.lock().unwrap().devices_shown;
        match how {
            Some(how) => shown.insert(instance.to_string(), how),
            None => shown.remove(instance),
        };
    }

    /// Whether this machine leaves open which guests run on it.
    pub fn may_run_others(&self, it_may: bool) {
        self.machine.lock().unwrap().may_run_others = it_may;
    }

    /// The devices this guest really holds, whatever is shown of them.
    pub fn devices_held(&self, instance: &str) -> Vec<String> {
        let m = self.machine.lock().unwrap();
        let guest = m.vms.get(instance).filter(|vm| is_up(vm));
        guest.map(|vm| vm.devices.clone()).unwrap_or_default()
    }

    /// The places a guest has disks open at.
    pub fn open_places(&self, instance: &str) -> Vec<String> {
        let m = self.machine.lock().unwrap();
        let open = m.open_disks.get(instance).into_iter().flatten();
        open.map(|disk| disk.place.clone()).collect()
    }

    /// The images this machine has cached, for a test about the sweep.
    pub fn cached_images(&self) -> std::collections::BTreeSet<String> {
        self.machine.lock().unwrap().images.clone()
    }

    pub fn is_running(&self, instance: &str) -> bool {
        self.machine
            .lock()
            .unwrap()
            .vms
            .get(instance)
            .map(|v| v.state == InstanceState::Running)
            .unwrap_or(false)
    }

    /// How often something was asked of this machine. The counter a test uses
    /// to say "and not twice".
    pub fn count(&self, what: Fault, target: &str) -> usize {
        self.machine
            .lock()
            .unwrap()
            .counts
            .get(&(what, target.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// Put an image in the cache without pulling it, for a test that is about
    /// something else.
    /// Say this machine already holds an image, by **digest**.
    ///
    /// The digest and not the name, because that is what a node files bytes
    /// under: a fixture that seeded a name described a machine no real node
    /// resembles, and the check it was meant to satisfy compared the other
    /// spelling.
    pub fn cache_image(&self, digest: &str) {
        self.machine
            .lock()
            .unwrap()
            .images
            .insert(crate::hostfs::stored_as(digest).unwrap_or_else(|| digest.to_string()));
    }

    /// Where this machine was told to fetch `image` from, if it pulled it.
    ///
    /// The question a test has to be able to ask: not "did it pull" but "was it
    /// handed the source the operator registered". Pulling from the wrong place
    /// and pulling from nowhere look identical from the outside otherwise.
    pub fn pulled_from(&self, image: &str) -> Option<String> {
        self.machine.lock().unwrap().pulled_from.get(image).cloned()
    }

    /// The directories a `file://` source of `image` was allowed to be in.
    pub fn local_roots_for(&self, image: &str) -> Vec<std::path::PathBuf> {
        let machine = self.machine.lock().unwrap();
        machine
            .pulled_with_roots
            .get(image)
            .cloned()
            .unwrap_or_default()
    }

    // ---- migration, from a test's side -----------------------------------

    /// Whether something is listening here for that guest right now.
    pub fn is_receiving(&self, instance: &str) -> bool {
        self.machine
            .lock()
            .unwrap()
            .receivers
            .contains_key(instance)
    }

    pub fn received_mib(&self, instance: &str) -> u64 {
        self.machine
            .lock()
            .unwrap()
            .receivers
            .get(instance)
            .map(|r| r.received_mib)
            .unwrap_or(0)
    }

    /// When the guest was started, which a migration must not change: it is
    /// the same guest afterwards.
    pub fn started_at(&self, instance: &str) -> Option<Timestamp> {
        self.machine
            .lock()
            .unwrap()
            .vms
            .get(instance)
            .and_then(|vm| vm.started_at)
    }

    pub fn is_sending(&self, instance: &str) -> bool {
        self.machine.lock().unwrap().sending.contains_key(instance)
    }

    /// Whether it is still noted here that this guest was sent away.
    pub fn is_noted_as_sent(&self, instance: &str) -> bool {
        let machine = self.machine.lock().unwrap();
        machine.noted_as_sent.contains(instance)
    }

    /// Whether this guest's plug was pulled, as opposed to being asked politely.
    /// Both end with a guest that is not running, so the observation alone
    /// cannot tell a test which happened.
    pub fn was_killed(&self, instance: &str) -> bool {
        self.machine
            .lock()
            .unwrap()
            .killed
            .iter()
            .any(|k| k == instance)
    }

    /// This guest ignores the power button from now on. Pulling the plug still
    /// works, which is the whole point of being able to tell the two apart.
    pub fn deafen(&self, instance: &str) {
        self.machine
            .lock()
            .unwrap()
            .deaf
            .insert(instance.to_string());
    }

    /// Hold this guest's next transfer open instead of letting it land, so a
    /// test can ask what the source does while a move is in flight.
    pub fn stall(&self, instance: &str) {
        self.machine
            .lock()
            .unwrap()
            .stalled
            .insert(instance.to_string());
    }

    /// Let a stalled transfer land.
    pub fn finish_transfer(&self, instance: &str) -> Result<()> {
        self.machine.lock().unwrap().stalled.remove(instance);
        let (url, guest) = self.in_flight(instance)?;
        self.hand_over(instance, &url, guest)
    }

    /// Hold every transfer from this machine open, so that a test takes it
    /// through its last moments one at a time: [`Self::land`], then either
    /// [`Self::acknowledge`] or [`Self::lose_acknowledgement`].
    pub fn drive_transfers(&self) {
        self.machine.lock().unwrap().driven = true;
    }

    /// The guest resumes on the destination. The source has not heard of it:
    /// its copy is paused, and its hypervisor is still in the transfer.
    pub fn land(&self, instance: &str) -> Result<()> {
        let (url, guest) = self.in_flight(instance)?;
        self.resume_far_away(instance, &url, &guest)?;
        self.machine
            .lock()
            .unwrap()
            .landed
            .insert(instance.to_string());
        Ok(())
    }

    /// The source hears that the guest runs on the destination, and its
    /// hypervisor ends.
    pub fn acknowledge(&self, instance: &str) {
        let mut m = self.machine.lock().unwrap();
        m.vms.remove(instance);
        m.let_go_of_disks(instance);
        m.sending.remove(instance);
        m.landed.remove(instance);
    }

    /// The source never hears that the guest runs on the destination. Its
    /// hypervisor takes the silence for a failed transfer and resumes the copy
    /// it has, which is what both real ones do.
    pub fn lose_acknowledgement(&self, instance: &str) {
        let mut m = self.machine.lock().unwrap();
        m.sending.remove(instance);
        m.landed.remove(instance);
    }

    /// The hypervisor process of this guest ends without a word, whatever it was
    /// doing. The other end of a transfer sees its connection close: a source
    /// keeps the guest, a receiver that got only part of one is of no more use.
    pub fn kill_hypervisor(&self, instance: &str) {
        let (sending_to, listening) = {
            let mut m = self.machine.lock().unwrap();
            let ran = m.vms.remove(instance).is_some();
            m.let_go_of_disks(instance);
            m.landed.remove(instance);
            m.silent.remove(instance);
            if !ran && !m.receivers.contains_key(instance) {
                return;
            }
            (
                m.sending.remove(instance),
                m.receivers.remove(instance).map(|r| r.url),
            )
        };
        if let Some(url) = sending_to
            && let Some(far) = self.far_end(&url)
        {
            far.lock().unwrap().break_reception(instance);
        }
        if let Some(url) = listening {
            let network = self.machine.lock().unwrap().network.clone();
            network.hang_up(&url);
            network.break_off(instance, &url);
        } else {
            let network = self.machine.lock().unwrap().network.clone();
            network.break_off_landed(instance);
        }
    }

    /// This guest's hypervisor goes on with what it is doing and answers
    /// nothing, until [`Self::hear`].
    pub fn silence(&self, instance: &str) {
        self.machine
            .lock()
            .unwrap()
            .silent
            .insert(instance.to_string());
    }

    /// This guest's hypervisor answers with an error when it is asked for its guest.
    pub fn answers_unclearly(&self, instance: &str, does: bool) {
        let mut m = self.machine.lock().unwrap();
        match does {
            true => m.unclear.insert(instance.to_string()),
            false => m.unclear.remove(instance),
        };
    }

    /// Whether the storage of this guest's root disk answers.
    pub fn disk_answers(&self, instance: &str, does: bool) {
        let mut m = self.machine.lock().unwrap();
        if does {
            m.stuck_disks.remove(instance);
        } else {
            m.stuck_disks.insert(instance.to_string());
        }
    }

    /// The kernel has no way to kill a guest at once.
    pub fn has_an_old_kernel(&self, has: bool) {
        self.machine.lock().unwrap().old_kernel = has;
    }

    /// The guests run where nobody looks for them at the deadline.
    pub fn hide_guests(&self, are: bool) {
        self.machine.lock().unwrap().hidden = are;
    }

    /// Looking at this machine takes this long, as with many guests that do not
    /// answer.
    pub fn observing_takes(&self, long: std::time::Duration) {
        self.machine.lock().unwrap().observing_takes = long;
    }

    /// This machine cannot be looked at, as when the directory of the images does
    /// not answer.
    pub fn observing_fails(&self, does: bool) {
        self.machine.lock().unwrap().observing_fails = does;
    }

    /// Looking at this machine waits in the kernel for this long, as a call on
    /// storage that hangs does.
    pub fn observing_blocks(&self, long: std::time::Duration) {
        self.machine.lock().unwrap().observing_blocks = long;
    }

    /// The first question about a disk that does not answer takes this long. Those
    /// after it do not wait for one that is still open.
    pub fn a_stuck_disk_takes(&self, long: std::time::Duration) {
        self.machine.lock().unwrap().stuck_disk_takes = long;
    }

    /// Whether anybody has asked about this guest's root disk.
    pub fn was_disk_looked_at(&self, instance: &str) -> bool {
        self.machine
            .lock()
            .unwrap()
            .disks_looked_at
            .contains(instance)
    }

    /// Making a disk takes this long, as copying a large image does.
    pub fn making_a_disk_takes(&self, long: std::time::Duration) {
        self.machine.lock().unwrap().disk_takes = long;
    }

    /// Every hypervisor here hangs for so long when it is to end.
    pub fn ending_takes(&self, long: std::time::Duration) {
        self.machine.lock().unwrap().ending_takes = long;
    }

    /// Everything that runs here was started this much longer ago.
    pub fn pretend_time_passed(&self, by: std::time::Duration) {
        let mut m = self.machine.lock().unwrap();
        for vm in m.vms.values_mut() {
            if let Some(at) = &mut vm.started_at {
                at.0 = at.0.saturating_sub(by.as_millis() as u64);
            }
        }
    }

    /// How often this guest was booted here. Asking for it and being refused
    /// does not count.
    pub fn boots(&self, instance: &str) -> usize {
        let m = self.machine.lock().unwrap();
        m.boots.get(instance).copied().unwrap_or_default()
    }

    pub fn hear(&self, instance: &str) {
        self.machine.lock().unwrap().silent.remove(instance);
    }

    /// The next receiver for this guest comes up halfway: its process is there,
    /// it does not listen, and whoever was setting it up has gone.
    pub fn half_make_the_receiver(&self, instance: &str) {
        self.machine
            .lock()
            .unwrap()
            .half_made
            .insert(instance.to_string());
    }

    /// The receiver of this guest ends while it waits, and leaves its monitor
    /// behind: what is seen then is a VMM that has failed.
    pub fn kill_receiver(&self, instance: &str) {
        let mut m = self.machine.lock().unwrap();
        let Some(receiver) = m.receivers.remove(instance) else {
            return;
        };
        let left = VmObservation {
            size: None,
            console_tail: String::new(),
            console_bytes: 0,
            devices: Vec::new(),
            state: InstanceState::Failed,
            pid: None,
            started_at: None,
        };
        m.vms.insert(instance.to_string(), left);
        m.dead_receivers.insert(instance.to_string());
        let network = m.network.clone();
        drop(m);
        network.hang_up(&receiver.url);
    }

    /// The guest arrives here in the moment its receiver is being closed: after
    /// anybody has looked, and in a hypervisor that does not answer yet.
    pub fn arrive_while_it_is_closed(&self, instance: &str) {
        self.machine
            .lock()
            .unwrap()
            .arriving_unheard
            .insert(instance.to_string());
    }

    /// Cancelling is answered with success and changes nothing.
    pub fn cancel_in_vain(&self, instance: &str) {
        self.machine
            .lock()
            .unwrap()
            .unstoppable
            .insert(instance.to_string());
    }

    fn in_flight(&self, instance: &str) -> Result<(String, VmObservation)> {
        let m = self.machine.lock().unwrap();
        let Some(url) = m.sending.get(instance).cloned() else {
            return Err(HostError::failed(format!("no transfer of {instance} here")));
        };
        let Some(guest) = m.vms.get(instance).cloned() else {
            return Err(HostError::failed(format!("no guest {instance} here")));
        };
        Ok((url, guest))
    }

    /// Move the guest to whatever is listening at `url`, then let go of it
    /// here. The two halves are done under separate locks and in this order:
    /// a guest that exists on neither machine for an instant is an outage, and
    /// one that exists on both is worse.
    fn hand_over(&self, instance: &str, url: &str, guest: VmObservation) -> Result<()> {
        self.resume_far_away(instance, url, &guest)?;
        self.acknowledge(instance);
        Ok(())
    }

    fn resume_far_away(&self, instance: &str, url: &str, guest: &VmObservation) -> Result<()> {
        let far = self
            .far_end(url)
            .ok_or_else(|| HostError::failed(format!("nothing is listening at {url}")))?;
        let (disks, options, throttled) = {
            let m = self.machine.lock().unwrap();
            let disks = m.open_disks.get(instance).cloned().unwrap_or_default();
            let options = m.device_options.clone();
            (disks, options, m.throttled.clone())
        };
        let mut d = far.lock().unwrap();
        if d.receivers.remove(instance).is_none() {
            return Err(HostError::failed(format!(
                "{url} is not waiting for {instance}"
            )));
        }
        let started_with = d.received.remove(instance).unwrap_or_default();
        if d.receives_with_volumes {
            // What QEMU finds out once the guest has stopped on the source.
            let its: BTreeMap<_, _> = disks
                .iter()
                .filter_map(|disk| disk.volume.as_ref())
                .map(|volume| (volume, options.get(volume)))
                .collect();
            let there: BTreeMap<_, _> = started_with
                .iter()
                .map(|(volume, it)| (volume, Some(&it.device_options)))
                .collect();
            assert_eq!(
                its, there,
                "{instance} is lost: it was sent to another machine"
            );
        }
        for (at, disk) in disks.iter().enumerate() {
            let Some(volume) = &disk.volume else {
                continue;
            };
            let device = format!("/dev/vd{}", (b'b' + at as u8) as char);
            d.volumes.insert(volume.clone(), device);
            if let Some(options) = options.get(volume) {
                d.device_options.insert(volume.clone(), options.clone());
            }
            let limits = match d.receives_with_volumes {
                true => started_with.get(volume).map(|it| it.limits),
                false => throttled.get(volume).copied(),
            };
            d.throttled
                .insert(volume.clone(), limits.unwrap_or_default());
        }
        d.open_disks.insert(instance.to_string(), disks);
        let pid = {
            d.next_pid += 1;
            d.next_pid
        };
        // The guest keeps the uptime it had. It is the same guest: a
        // migration a tenant can see in their own `uptime` is a migration
        // that was not live.
        d.vms.insert(
            instance.to_string(),
            VmObservation {
                size: None,
                console_tail: String::new(),
                console_bytes: 0,
                devices: Vec::new(),
                state: InstanceState::Running,
                pid: Some(pid),
                started_at: guest.started_at,
            },
        );
        d.arrived.insert(instance.to_string());
        d.network.hang_up(url);
        Ok(())
    }

    fn far_end(&self, url: &str) -> Option<Arc<Mutex<Machine>>> {
        let network = self.machine.lock().unwrap().network.clone();
        network.dial(url)
    }
}

impl Machine {
    fn let_go_of_disks(&mut self, instance: &str) {
        for disk in self.open_disks.remove(instance).into_iter().flatten() {
            if let Some(volume) = disk.volume {
                self.volumes.remove(&volume);
                self.throttled.remove(&volume);
                self.device_options.remove(&volume);
            }
        }
    }

    /// The first slot no other volume of this guest has.
    fn free_slot(&self, instance: &str) -> String {
        let open = self.open_disks.get(instance).into_iter().flatten();
        let taken: BTreeSet<&String> = open
            .filter_map(|disk| self.device_options.get(disk.volume.as_ref()?))
            .filter_map(|options| options.get("addr"))
            .collect();
        let slots = (6..32).map(|slot| format!("{slot:02x}.0"));
        slots
            .into_iter()
            .find(|slot| !taken.contains(slot))
            .unwrap()
    }

    /// The source hung up before the guest was here. The receiver is still a
    /// process and will never take anything again, which is what both real ones
    /// come to.
    fn break_reception(&mut self, instance: &str) {
        if let Some(receiver) = self.receivers.get_mut(instance) {
            receiver.phase = ReceiverPhase::Failed;
            let url = receiver.url.clone();
            self.network.hang_up(&url);
        }
    }
}

fn is_up(vm: &VmObservation) -> bool {
    vm.state == InstanceState::Running
}

/// Take from what is shown what these guests do not show. Returns those of which nobody
/// can say what they hold. One that has ended hides nothing.
fn hide_devices(
    vms: &mut BTreeMap<String, VmObservation>,
    shown: &BTreeMap<String, DevicesShown>,
) -> BTreeSet<String> {
    let mut silent = BTreeSet::new();
    for (guest, how) in shown {
        let Some(vm) = vms.get_mut(guest).filter(|vm| is_up(vm)) else {
            continue;
        };
        vm.devices.clear();
        match how {
            DevicesShown::Late => continue,
            DevicesShown::Silent => {
                vm.state = InstanceState::Failed;
            }
            DevicesShown::Unlisted => {
                vms.remove(guest);
            }
        }
        silent.insert(guest.clone());
    }
    silent
}

/// Count the request, and fail it if a test asked for that.
fn check(machine: &mut Machine, what: Fault, target: &str) -> Result<()> {
    count(machine, what, target);
    match machine.faults.get(&(what, target.to_string())) {
        Some(why) => Err(HostError::failed(why)),
        None => Ok(()),
    }
}

fn count(machine: &mut Machine, what: Fault, target: &str) {
    *machine
        .counts
        .entry((what, target.to_string()))
        .or_default() += 1;
}

#[async_trait]
impl Vmm for FakeVmm {
    fn disk_path(&self, instance: &str) -> Option<std::path::PathBuf> {
        let m = self.machine.lock().unwrap();
        let does_not_say = m.is_unmounted || m.stuck_disks.contains(instance);
        drop(m);
        let disks = self.disks_on_disk.lock().unwrap();
        disks.get(instance).filter(|_| !does_not_say).cloned()
    }

    fn guest_dir(&self, instance: &str) -> Option<std::path::PathBuf> {
        let disks = self.disks_on_disk.lock().unwrap();
        disks.get(instance)?.parent().map(Into::into)
    }

    async fn state_dir_id(&self) -> Result<String> {
        Ok(self.machine.lock().unwrap().state_dir_id.clone())
    }

    async fn expect_guest(&self, instance: &str, migration: &str) -> Result<()> {
        if self.disk_in_reach(instance).is_none() {
            return Err(HostError::failed(format!(
                "no root disk of {instance} here"
            )));
        }
        // One place for all that share it: what was written there before is gone.
        for host in self.sharing() {
            host.lock().unwrap().expects.remove(instance);
        }
        let mut m = self.machine.lock().unwrap();
        m.expects.insert(instance.into(), migration.into());
        Ok(())
    }

    async fn guest_expected(&self, instance: &str) -> Result<Option<String>> {
        let hosts = self.sharing();
        let mut said = hosts
            .iter()
            .filter_map(|host| host.lock().unwrap().expects.get(instance).cloned());
        Ok(said.next())
    }

    fn receives_with_volumes(&self) -> bool {
        self.machine.lock().unwrap().receives_with_volumes
    }

    fn leaves_ports_down(&self) -> bool {
        self.machine.lock().unwrap().leaves_ports_down
    }

    fn vmm_name(&self) -> &'static str {
        "fake"
    }

    async fn observe(&self) -> Result<HostState> {
        let blocks = self.machine.lock().unwrap().observing_blocks;
        std::thread::sleep(blocks);
        let takes = self.machine.lock().unwrap().observing_takes;
        if !takes.is_zero() {
            tokio::time::sleep(takes).await;
        }
        let m = self.machine.lock().unwrap();
        if m.observing_fails {
            return Err(HostError::failed("the storage does not answer"));
        }
        // What the real ones show of a process that does not answer: a guest
        // that looks broken, no receiver, no transfer, and that it is there.
        let mut vms = m.vms.clone();
        let mut receivers = m.receivers.clone();
        if m.receives_with_volumes {
            for (name, receiver) in &mut receivers {
                receiver.volumes = Some(m.received.get(name).cloned().unwrap_or_default());
            }
        }
        let mut unanswered = BTreeSet::new();
        for name in &m.silent {
            let there = receivers.remove(name).is_some() || vms.contains_key(name);
            if there {
                unanswered.insert(name.clone());
            }
            if let Some(vm) = vms.get_mut(name) {
                vm.state = InstanceState::Failed;
                vm.pid = None;
            }
        }
        for name in &m.unclear {
            if let Some(vm) = vms.get_mut(name) {
                vm.state = InstanceState::Stopped;
                vm.pid = None;
                unanswered.insert(name.clone());
            }
        }
        let silent_on_devices = hide_devices(&mut vms, &m.devices_shown);
        Ok(HostState {
            arrived: m
                .arrived
                .iter()
                .filter(|name| m.vms.contains_key(*name))
                .cloned()
                .collect(),
            unanswered,
            silent_on_devices,
            also_held: BTreeMap::new(),
            may_run_others: m.may_run_others,
            // A fake machine was installed no way at all, and says so.
            installed: Default::default(),
            vms,
            images: m.images.clone(),
            fetching: m.fetching.clone(),
            volumes: {
                // One that does not say its disks names no volume either.
                let unsaid = |volume: &String| {
                    let has = |disks: &Vec<OpenDisk>| {
                        disks.iter().any(|d| d.volume.as_ref() == Some(volume))
                    };
                    m.silent_on_disks
                        .iter()
                        .any(|guest| m.open_disks.get(guest).is_some_and(has))
                };
                let said = m.volumes.iter().filter(|(volume, _)| !unsaid(volume));
                said.map(|(volume, device)| (volume.clone(), device.clone()))
                    .collect()
            },
            device_options: match m.receives_with_volumes {
                true => m.device_options.clone(),
                false => BTreeMap::new(),
            },
            limits: m.throttled.clone(),
            silent_on_disks: m.silent_on_disks.clone(),
            open_disks: {
                let says =
                    |(guest, _): &(&String, &Vec<OpenDisk>)| !m.silent_on_disks.contains(*guest);
                let open = m.open_disks.iter().filter(says);
                open.map(|(guest, disks)| (guest.clone(), disks.clone()))
                    .collect()
            },
            receivers,
            sending: m
                .sending
                .keys()
                .filter(|name| !m.silent.contains(*name))
                .cloned()
                .collect(),
            migration_failures: BTreeMap::new(),
            devices: m.devices.clone(),
            ceph: m.ceph.clone(),
            cpu: m.cpu.clone(),
            // It has none, so there is nothing to compare when a guest moves.
            hypervisor: None,
            hypervisors: BTreeMap::new(),
            pci_devices: m.pci_devices.clone(),
        })
    }

    async fn pull_image(&self, image: &str, digest: &str, source: ImageSource<'_>) -> Result<()> {
        {
            // Recorded, so a test can assert the node was told *where* to fetch
            // from and not merely that it tried: passing the wrong source is the
            // failure this whole path exists to make impossible.
            let mut m = self.machine.lock().unwrap();
            m.pulled_from
                .insert(image.to_string(), source.url.to_string());
            m.pulled_with_roots
                .insert(image.to_string(), source.local_roots.to_vec());
            check(&mut m, Fault::Pull, image)?;
            if m.slow_images.contains(image) {
                return Err(HostError::Waiting(format!("{image} is on its way")));
            }
        }
        if let Some(layout) = &self.fetches_to {
            crate::image_fetch::fetch_image(layout, image, digest, source).await?;
        }
        let mut m = self.machine.lock().unwrap();
        // Filed the way a real backend files it — under the digest — so a test
        // cell answers the same question the same way as a machine does.
        m.images
            .insert(crate::hostfs::stored_as(digest).unwrap_or_else(|| digest.to_string()));
        Ok(())
    }

    async fn create_disk(
        &self,
        instance: &str,
        gib: u64,
        _image: &str,
        _format: velstra_cloud_model::resources::ImageFormat,
    ) -> Result<()> {
        let takes = self.machine.lock().unwrap().disk_takes;
        if !takes.is_zero() {
            tokio::time::sleep(takes).await;
        }
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::Disk, instance)?;
        m.disks.insert(instance.to_string());
        m.disk_gib.insert(instance.to_string(), gib);
        Ok(())
    }

    async fn forget_image(&self, stored_as: &str) -> Result<()> {
        self.machine.lock().unwrap().images.remove(stored_as);
        Ok(())
    }

    /// Just fetched, unless a test says otherwise. The same answer a real node
    /// gives about an image it pulled a moment ago, so a pass in a test sweeps
    /// nothing by age — which is what production does too, and a fake that
    /// aged everything to a month would make every test a cache test.
    async fn image_age_seconds(&self, stored_as: &str) -> Option<u64> {
        let m = self.machine.lock().unwrap();
        if !m.images.contains(stored_as) {
            return None;
        }
        Some(m.image_ages.get(stored_as).copied().unwrap_or(0))
    }

    async fn grow_disk(&self, instance: &str, gib: u64) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::Disk, instance)?;
        // Never shrinks, like the real one: a smaller number is a mistake, and
        // acting on it destroys a filesystem.
        let at = m.disk_gib.entry(instance.to_string()).or_insert(0);
        *at = (*at).max(gib);
        Ok(())
    }

    async fn refuses_to_start(&self) -> Option<String> {
        self.refusing.lock().expect("never poisoned").clone()
    }

    async fn start(&self, request: &VmRequest) -> Result<()> {
        if let Some(why) = self.refuses_to_start().await {
            return Err(HostError::failed(why));
        }
        let has_disk =
            request.boot_disk.is_some() || self.disk_in_reach(&request.instance).is_some();
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::Start, &request.instance)?;
        // One that does not answer is waited for, and not started a second time.
        let is_there = m.vms.get(&request.instance).is_some_and(is_up);
        let is_hidden = matches!(
            m.devices_shown.get(&request.instance),
            Some(DevicesShown::Silent | DevicesShown::Unlisted)
        );
        if is_there && is_hidden {
            return Ok(());
        }
        // A real VMM refuses these too, and it matters that this one does: an
        // agent that got the order wrong must fail loudly here rather than
        // produce a guest with no disk and no network for somebody to find
        // later. The image is not among them: it was for making the disk.
        if !has_disk {
            return Err(HostError::failed("no root disk"));
        }
        if m.vms
            .get(&request.instance)
            .map(|v| v.state == InstanceState::Running)
            .unwrap_or(false)
        {
            return Err(if m.silent.contains(&request.instance) {
                HostError::NoAnswer("its hypervisor is here and does not answer".into())
            } else {
                HostError::failed("already running")
            });
        }
        let holds = |vm: &VmObservation| vm.devices.iter().any(|d| request.devices.contains(d));
        if m.vms.values().any(holds) {
            return Err(HostError::failed("the device is held by another guest"));
        }
        m.arrived.remove(&request.instance);
        // It writes to its disk from here on.
        m.sent.remove(&request.instance);
        *m.boots.entry(request.instance.clone()).or_default() += 1;
        m.next_pid += 1;
        let pid = m.next_pid;
        m.vms.insert(
            request.instance.clone(),
            VmObservation {
                size: None,
                console_tail: String::new(),
                console_bytes: 0,
                devices: request.devices.clone(),
                state: InstanceState::Running,
                pid: Some(pid),
                started_at: Some(Timestamp::now()),
            },
        );
        Ok(())
    }

    async fn stop(&self, instance: &str) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::Stop, instance)?;
        if m.deaf.contains(instance) {
            // Asked, and ignored. Not an error: a power button that was pressed
            // and not acted on is exactly what this reports on a real machine.
            return Ok(());
        }
        if let Some(vm) = m.vms.get_mut(instance) {
            vm.state = InstanceState::Stopped;
            vm.pid = None;
            vm.devices.clear();
        }
        Ok(())
    }

    async fn kill(&self, instance: &str) -> Result<()> {
        let hangs = self.machine.lock().unwrap().ending_takes;
        if !hangs.is_zero() {
            tokio::time::sleep(hangs).await;
        }
        self.pull_the_plug(instance)
    }

    fn guests_out_of_reach(&self) -> Vec<String> {
        let has_an_old_kernel = self.machine.lock().unwrap().old_kernel;
        match has_an_old_kernel {
            true => self.guests_alive(),
            false => Vec::new(),
        }
    }

    fn guests_alive(&self) -> Vec<String> {
        let m = self.machine.lock().unwrap();
        if m.hidden {
            return Vec::new();
        }
        let runs = m
            .vms
            .iter()
            .filter(|(guest, vm)| vm.state == InstanceState::Running || m.silent.contains(*guest));
        let guests: BTreeSet<&String> = runs
            .map(|(guest, _)| guest)
            .chain(m.receivers.keys())
            .collect();
        guests.into_iter().cloned().collect()
    }

    async fn root_disk_gib(&self, instance: &str) -> Result<Option<u64>> {
        let waits = {
            let mut m = self.machine.lock().unwrap();
            let is_first = m.disks_looked_at.insert(instance.to_string());
            let waits = is_first && m.stuck_disks.contains(instance);
            waits.then_some(m.stuck_disk_takes)
        };
        if let Some(long) = waits {
            tokio::time::sleep(long).await;
        }
        if self.machine.lock().unwrap().stuck_disks.contains(instance) {
            return Err(HostError::NoAnswer(format!(
                "the storage of {instance} does not answer"
            )));
        }
        Ok(self.disk_in_reach(instance))
    }

    async fn root_disk_id(&self, instance: &str) -> Result<Option<String>> {
        if self.machine.lock().unwrap().stuck_ids.contains(instance) {
            return Err(HostError::failed("input/output error"));
        }
        let of = |host: &Arc<Mutex<Machine>>| host.lock().unwrap().disk_ids.get(instance).cloned();
        Ok(of(&self.machine).or_else(|| self.sharing().iter().find_map(of)))
    }

    async fn write_root_disk_id(&self, instance: &str, id: &str) -> Result<()> {
        if self.machine.lock().unwrap().stuck_ids.contains(instance) {
            return Err(HostError::failed("input/output error"));
        }
        if self.machine.lock().unwrap().writes_no_ids {
            return Err(HostError::failed("no space left on device"));
        }
        self.has_the_id(instance, Some(id));
        Ok(())
    }

    async fn note_deleted(&self, id: &str) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        if m.writes_no_ids {
            return Err(HostError::failed("no space left on device"));
        }
        m.deleted.insert(id.to_string());
        Ok(())
    }

    async fn has_deleted(&self, id: &str) -> Result<bool> {
        let m = self.machine.lock().unwrap();
        Ok(!m.is_unmounted && m.deleted.contains(id))
    }

    async fn forget_deleted(&self, node: &str, except: BTreeSet<String>) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        m.deleted.retain(|id| {
            id.split_once('.')
                .is_none_or(|(guest, by)| by != node || except.contains(guest))
        });
        Ok(())
    }

    /// In the directories of the files it was given.
    async fn set_aside(&self) -> Result<Vec<String>> {
        let files = self.disks_on_disk.lock().unwrap().clone();
        let dirs = files.values().filter_map(|file| file.parent()?.parent());
        let mut found = Vec::new();
        for dir in dirs.collect::<BTreeSet<_>>() {
            found.extend(crate::hostfs::set_aside(dir).await?);
        }
        Ok(found)
    }

    async fn disk_here(&self, instance: &str) -> Result<Option<DiskHere>> {
        let is_whole = self.root_disk_gib(instance).await?.is_some();
        let m = self.machine.lock().unwrap();
        let by = |moves: &BTreeMap<String, String>| moves.get(instance).cloned().into_iter();
        Ok(is_whole.then(|| DiskHere {
            is_whole,
            copied_by: by(&m.copied).collect(),
            sent_by: by(&m.sent).collect(),
        }))
    }

    fn pull_the_plug(&self, instance: &str) -> Result<()> {
        // The plug, not the button: a fake that asked politely would let a
        // test about escalation pass while the escalation did nothing.
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::Stop, instance)?;
        if let Some(vm) = m.vms.get_mut(instance) {
            vm.state = InstanceState::Stopped;
            vm.pid = None;
            vm.devices.clear();
        }
        m.let_go_of_disks(instance);
        m.silent.remove(instance);
        let to = m.sending.remove(instance);
        let landed = m.landed.remove(instance);
        let listening = m.receivers.remove(instance).map(|r| r.url);
        m.killed.push(instance.to_string());
        let network = m.network.clone();
        drop(m);
        if let Some(far) = to.filter(|_| !landed).and_then(|url| network.dial(&url)) {
            far.lock().unwrap().break_reception(instance);
        }
        if let Some(url) = listening {
            network.hang_up(&url);
            network.break_off(instance, &url);
        }
        Ok(())
    }

    async fn holds_process(&self, instance: &str) -> Result<bool> {
        let m = self.machine.lock().unwrap();
        Ok(m.receivers.contains_key(instance)
            || m.vms.get(instance).is_some_and(|vm| vm.pid.is_some()))
    }

    async fn delete(&self, instance: &str) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::Delete, instance)?;
        if m.ends_halfway.remove(instance) {
            m.disks.remove(instance);
            m.disk_gib.remove(instance);
            m.writes_no_ids = false;
            return Err(HostError::failed("input/output error"));
        }
        m.vms.remove(instance);
        m.let_go_of_disks(instance);
        let (network, id) = (m.network.clone(), m.state_dir_id.clone());
        m.disks.remove(instance);
        m.disk_gib.remove(instance);
        m.copied.remove(instance);
        m.sent.remove(instance);
        m.disk_ids.remove(instance);
        drop(m);
        for host in network.sharing(&id) {
            let mut host = host.lock().unwrap();
            host.disks.remove(instance);
            host.disk_ids.remove(instance);
        }
        Ok(())
    }

    async fn open_volume(
        &self,
        instance: &str,
        volume: &str,
        at: &str,
        read_only: bool,
        limits: velstra_cloud_model::throttle::Limits,
    ) -> Result<String> {
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::OpenVolume, volume)?;
        // Kept so a test can say what the guest was actually given. The
        // ceiling travels from a pool through a controller onto the
        // attachment and into the VMM, and each hop is a place it can be
        // dropped silently.
        m.throttled.insert(volume.to_string(), limits);
        // Device names are handed out in open order, which is what a guest
        // sees; re-opening one already open returns the same device rather
        // than a second one.
        if let Some(device) = m.volumes.get(volume) {
            return Ok(device.clone());
        }
        let device = format!("/dev/vd{}", (b'b' + m.volumes.len() as u8) as char);
        m.volumes.insert(volume.to_string(), device.clone());
        let mut options = crate::volume_device::when_attached(read_only);
        options.insert("addr".into(), m.free_slot(instance));
        m.device_options.insert(volume.to_string(), options);
        m.open_disks
            .entry(instance.to_string())
            .or_default()
            .push(OpenDisk {
                volume: Some(volume.to_string()),
                place: at.to_string(),
            });
        Ok(device)
    }

    async fn limit_volume(
        &self,
        _instance: &str,
        volume: &str,
        limits: velstra_cloud_model::throttle::Limits,
    ) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::LimitVolume, volume)?;
        m.throttled.insert(volume.to_string(), limits);
        Ok(())
    }

    async fn close_volume(&self, instance: &str, volume: &str) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::CloseVolume, volume)?;
        if let Some(open) = m.open_disks.get_mut(instance) {
            open.retain(|disk| disk.volume.as_deref() != Some(volume));
        }
        m.volumes.remove(volume);
        m.throttled.remove(volume);
        m.device_options.remove(volume);
        Ok(())
    }

    async fn capacity(&self) -> Result<Capacity> {
        Ok(self.machine.lock().unwrap().capacity.clone())
    }

    async fn prepare_receiver(
        &self,
        request: &VmRequest,
        volumes: &[Arriving],
        _mode: MigrationMode,
    ) -> Result<String> {
        let has_disk =
            request.boot_disk.is_some() || self.disk_in_reach(&request.instance).is_some();
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::PrepareReceiver, &request.instance)?;
        if let Some(receiver) = m.receivers.get(&request.instance) {
            // Asking twice is asking once, and the answer is the URL that is
            // already listening rather than a second one.
            return Ok(receiver.url.clone());
        }
        // A real receiver refuses this too. The guest resumes into its own disk,
        // and a destination without it takes delivery of a guest it cannot run.
        if !has_disk {
            return Err(HostError::failed("no root disk"));
        }
        // One that was ended leaves its directory behind and nothing that runs.
        if m.vms
            .get(&request.instance)
            .is_some_and(|vm| vm.pid.is_some())
        {
            return Err(HostError::failed(
                "this node already has that guest; receiving it would be the second copy",
            ));
        }
        if m.receives_with_volumes {
            // Without the limits, which a hypervisor has to be told apart.
            let received = volumes.iter().map(|arriving| {
                let volume = ReceivedVolume {
                    attachment: arriving.attachment.clone(),
                    at: arriving.at.clone(),
                    limits: Default::default(),
                    device_options: arriving.device_options.clone(),
                };
                (arriving.volume.clone(), volume)
            });
            let received = received.collect();
            m.received.insert(request.instance.clone(), received);
        }
        m.next_port += 1;
        let url = format!("tcp:{}:{}", m.id, m.next_port);
        m.receivers.insert(
            request.instance.clone(),
            Receiver {
                url: url.clone(),
                received_mib: 0,
                phase: ReceiverPhase::Waiting,
                volumes: None,
            },
        );
        if m.half_made.remove(&request.instance) {
            if let Some(receiver) = m.receivers.get_mut(&request.instance) {
                receiver.phase = ReceiverPhase::Failed;
            }
            return Err(HostError::failed("the receiver never began to listen"));
        }
        m.network.listen(&url, &self.machine);
        Ok(url)
    }

    async fn limit_received(
        &self,
        instance: &str,
        volume: &str,
        limits: velstra_cloud_model::throttle::Limits,
    ) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::LimitReceived, volume)?;
        let received = m.received.get_mut(instance);
        let volume = received.and_then(|volumes| volumes.get_mut(volume));
        volume
            .ok_or_else(|| HostError::failed("no such volume"))?
            .limits = limits;
        Ok(())
    }

    async fn tear_down_receiver(&self, instance: &str) -> Result<()> {
        let ended = {
            let mut m = self.machine.lock().unwrap();
            check(&mut m, Fault::TearDownReceiver, instance)?;
            if m.arriving_unheard.remove(instance) {
                m.receivers.remove(instance);
                m.next_pid += 1;
                let arrived = VmObservation {
                    size: None,
                    console_tail: String::new(),
                    console_bytes: 0,
                    devices: Vec::new(),
                    state: InstanceState::Running,
                    pid: Some(m.next_pid),
                    started_at: None,
                };
                m.vms.insert(instance.to_string(), arrived);
                m.arrived.insert(instance.to_string());
                m.silent.insert(instance.to_string());
                return Ok(());
            }
            if m.silent.contains(instance) && m.receivers.contains_key(instance) {
                return Err(HostError::NoAnswer(
                    "the receiver does not say whether a guest is in it".into(),
                ));
            }
            if m.receivers
                .get(instance)
                .is_some_and(|r| r.phase == ReceiverPhase::Receiving)
            {
                return Err(HostError::failed("a guest is on its way in"));
            }
            if m.dead_receivers.remove(instance) {
                m.vms.remove(instance);
            }
            m.receivers
                .remove(instance)
                .map(|receiver| (m.network.clone(), receiver.url))
        };
        if let Some((network, url)) = ended {
            network.hang_up(&url);
            network.break_off(instance, &url);
        }
        // Note what this does *not* do: a guest that has arrived is in `vms`
        // and is left alone. The receiver became the guest's VMM the moment the
        // transfer landed, and tearing that down is the same command as killing
        // the guest.
        Ok(())
    }

    async fn send(&self, transfer: &Transfer) -> Result<()> {
        let (fault, guest, stall) = {
            let mut m = self.machine.lock().unwrap();
            count(&mut m, Fault::Send, &transfer.instance);
            if m.sending.contains_key(&transfer.instance) {
                return Err(HostError::failed(format!(
                    "{} is already being sent from this node",
                    transfer.instance
                )));
            }
            let Some(guest) = m.vms.get(&transfer.instance).cloned() else {
                return Err(HostError::failed(format!(
                    "{} is not on this node",
                    transfer.instance
                )));
            };
            if transfer.connections > 1 && transfer.url.starts_with("unix:") {
                return Err(HostError::failed(
                    "more than one connection is unsupported over a unix socket",
                ));
            }
            m.sending
                .insert(transfer.instance.clone(), transfer.url.clone());
            m.noted_as_sent.insert(transfer.instance.clone());
            (
                m.faults
                    .get(&(Fault::Send, transfer.instance.clone()))
                    .cloned(),
                guest,
                m.driven || m.stalled.contains(&transfer.instance),
            )
        };

        // Copy something before anything can go wrong, because that is what a
        // pre-copy transfer does and what makes a failure legible afterwards.
        if let Some(far) = self.far_end(&transfer.url) {
            let mut d = far.lock().unwrap();
            if let Some(receiver) = d.receivers.get_mut(&transfer.instance) {
                receiver.received_mib += PROGRESS_MIB;
                receiver.phase = ReceiverPhase::Receiving;
            }
        }

        if let Some(why) = fault {
            // The guest is untouched and still running here. That is pre-copy's
            // whole point, and the thing this fake exists to let a test assert.
            if let Some(far) = self.far_end(&transfer.url) {
                far.lock().unwrap().break_reception(&transfer.instance);
            }
            let mut m = self.machine.lock().unwrap();
            m.sending.remove(&transfer.instance);
            return Err(HostError::failed(why));
        }
        if stall && self.far_end(&transfer.url).is_none() {
            self.machine
                .lock()
                .unwrap()
                .sending
                .remove(&transfer.instance);
            return Err(HostError::failed(format!(
                "nothing is listening at {}",
                transfer.url
            )));
        }
        if stall {
            // Under way and not finished. The agent must be able to tell.
            return Ok(());
        }
        self.hand_over(&transfer.instance, &transfer.url, guest)
            .inspect_err(|_| {
                self.machine
                    .lock()
                    .unwrap()
                    .sending
                    .remove(&transfer.instance);
            })
    }

    fn has_stayed(&self, instance: &str) {
        self.machine.lock().unwrap().noted_as_sent.remove(instance);
    }

    async fn cancel_send(&self, instance: &str) -> Result<()> {
        let mut m = self.machine.lock().unwrap();
        check(&mut m, Fault::CancelSend, instance)?;
        if m.landed.contains(instance) {
            // Too late, and it must not resume here.
            return Ok(());
        }
        if m.unstoppable.contains(instance) || m.silent.contains(instance) {
            return Ok(());
        }
        let to = m.sending.remove(instance);
        m.stalled.remove(instance);
        drop(m);
        if let Some(far) = to.and_then(|url| self.far_end(&url)) {
            far.lock().unwrap().break_reception(instance);
        }
        // The guest stays. Cancelling a pre-copy transfer costs the memory that
        // was copied and nothing else.
        Ok(())
    }
}

#[derive(Default)]
struct Fabric {
    /// Port resource name to tap device — the same thing a real datapath is
    /// asked for, and the only state a datapath has.
    taps: BTreeMap<String, String>,
    /// What each port was last programmed with. Kept so a test can assert on
    /// the allowances that actually reached the datapath: whether a security
    /// group *resolved* correctly is provable in the model, but whether the
    /// result ever arrives here is not, and that is exactly the gap this
    /// feature existed in for as long as it did.
    rules: BTreeMap<String, Vec<ResolvedRule>>,
    faults: BTreeMap<String, String>,
    /// The ports whose filter nobody confirms, and what is said of it.
    closed: BTreeMap<String, String>,
    /// Make reading the datapath fail, the way an unreachable one does. The
    /// pass gives up when this happens, which is the shape self-fencing exists
    /// for and the only way a test can reach it.
    observe_fails: Option<String>,
    /// Make tearing this port down fail — *after* the tap has gone, which is
    /// what a real half-finished teardown looks like. The fabric datapath
    /// removes the device first and then talks to the orchestrator, so the
    /// interesting failure is exactly the one where the machine looks clean and
    /// the fabric is still holding an address.
    teardown_faults: BTreeMap<String, String>,
    /// How many times each port was asked to be torn down, so a test can say
    /// "and it asked again" rather than only "it failed".
    unprograms: BTreeMap<String, usize>,
    /// Behave like the fabric datapath: report no rules from `observe`, and
    /// answer `agrees` from what the datapath is actually holding.
    ///
    /// Not a quirk to be tolerated but the shape of the real thing. The fabric
    /// keeps the rules, in its own vocabulary, and the tap layer this observes
    /// through is deliberately programmed with none — so a datapath that could
    /// only be asked "what are your rules" would answer "none" for ever, every
    /// port would read as out of date on every pass, and an instance whose
    /// start is gated on its ports being current would never start.
    holds_rules_elsewhere: bool,
}

/// The fabric, in a process. Same rule: cloning shares the datapath.
#[derive(Clone, Default)]
pub struct FakeDatapath {
    fabric: Arc<Mutex<Fabric>>,
    /// What this machine shares with the others, and its name there.
    cell: Option<(FakeFabric, String)>,
}

/// What the machines of one cell have in common when they are on a fabric: a
/// port has one address, so it is on one of them at a time. It has to go from
/// one before another one can make it, or be moved.
#[derive(Clone, Default)]
pub struct FakeFabric {
    ports: Arc<Mutex<BTreeMap<String, Bound>>>,
}

struct Bound {
    host: String,
    rules: Vec<ResolvedRule>,
}

impl FakeFabric {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn datapath(&self, host: &str) -> FakeDatapath {
        FakeDatapath {
            cell: Some((self.clone(), host.to_string())),
            ..Default::default()
        }
    }

    /// Where this port's traffic goes.
    pub fn host_of(&self, port: &str) -> Option<String> {
        self.ports.lock().unwrap().get(port).map(|p| p.host.clone())
    }

    /// The rules it is in force with there.
    pub fn rules_of(&self, port: &str) -> Option<Vec<ResolvedRule>> {
        self.ports
            .lock()
            .unwrap()
            .get(port)
            .map(|p| p.rules.clone())
    }

    fn make(&self, host: &str, port: &str, rules: &[ResolvedRule]) -> Result<()> {
        let mut ports = self.ports.lock().unwrap();
        if let Some(there) = ports.get(port).filter(|p| p.host != host) {
            return Err(HostError::failed(format!(
                "the address of {port} is already allocated on {}",
                there.host
            )));
        }
        let bound = Bound {
            host: host.to_string(),
            rules: rules.to_vec(),
        };
        ports.insert(port.to_string(), bound);
        Ok(())
    }
}

fn tap_of(port: &str) -> String {
    format!("vt-{}", port.rsplit('/').next().unwrap_or(port))
}

impl FakeDatapath {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this port is on this machine, which a tap alone does not say.
    fn is_mine(&self, port: &str) -> bool {
        self.cell
            .as_ref()
            .is_none_or(|(fabric, host)| fabric.host_of(port).as_ref() == Some(host))
    }

    /// Make reading the whole datapath fail, until healed.
    pub fn fail_observe(&self, why: &str) {
        self.fabric.lock().unwrap().observe_fails = Some(why.to_string());
    }

    pub fn heal_observe(&self) {
        self.fabric.lock().unwrap().observe_fails = None;
    }

    /// Make programming this port fail, until healed.
    pub fn fail(&self, port: &str, why: &str) {
        self.fabric
            .lock()
            .unwrap()
            .faults
            .insert(port.to_string(), why.to_string());
    }

    pub fn heal(&self, port: &str) {
        self.fabric.lock().unwrap().faults.remove(port);
    }

    /// Do not confirm the filter of this port, until it is opened.
    pub fn leave_closed(&self, port: &str, why: &str) {
        let mut fabric = self.fabric.lock().unwrap();
        fabric.closed.insert(port.to_string(), why.to_string());
    }

    pub fn open(&self, port: &str) {
        self.fabric.lock().unwrap().closed.remove(port);
    }

    /// The machine was switched off: no wire is left, and nobody gave the ports
    /// back.
    pub fn lose_the_wires(&self) {
        let mut f = self.fabric.lock().unwrap();
        f.taps.clear();
        f.rules.clear();
    }

    pub fn is_programmed(&self, port: &str) -> bool {
        self.fabric.lock().unwrap().taps.contains_key(port)
    }

    /// Make tearing this port down fail after the tap is already gone. See
    /// [`Fabric::teardown_faults`].
    pub fn fail_teardown(&self, port: &str, why: &str) {
        self.fabric
            .lock()
            .unwrap()
            .teardown_faults
            .insert(port.to_string(), why.to_string());
    }

    pub fn heal_teardown(&self, port: &str) {
        self.fabric.lock().unwrap().teardown_faults.remove(port);
    }

    /// How many times this port was asked to be torn down.
    pub fn unprograms(&self, port: &str) -> usize {
        self.fabric
            .lock()
            .unwrap()
            .unprograms
            .get(port)
            .copied()
            .unwrap_or(0)
    }

    /// Make this datapath behave like the fabric one: rules kept somewhere this
    /// process cannot read back, and the "is it current" question answered by
    /// the datapath itself. See [`Fabric::holds_rules_elsewhere`].
    pub fn holding_rules_elsewhere(self) -> Self {
        self.fabric.lock().unwrap().holds_rules_elsewhere = true;
        self
    }

    /// The allowances this port was last programmed with, or `None` if it was
    /// never programmed at all — which is a different thing from being
    /// programmed with none, and a test that could not tell them apart would
    /// pass on a datapath that was never called.
    pub fn rules_programmed(&self, port: &str) -> Option<Vec<ResolvedRule>> {
        self.fabric.lock().unwrap().rules.get(port).cloned()
    }
}

#[async_trait]
impl Datapath for FakeDatapath {
    fn datapath_name(&self) -> &'static str {
        "fake"
    }

    async fn observe(&self) -> Result<BTreeMap<String, ProgrammedPort>> {
        let f = self.fabric.lock().unwrap();
        if let Some(why) = &f.observe_fails {
            return Err(crate::host::HostError::failed(why.clone()));
        }
        let hidden = f.holds_rules_elsewhere;
        Ok(f.taps
            .iter()
            .filter(|(port, _)| self.is_mine(port))
            .map(|(port, tap)| {
                (
                    port.clone(),
                    ProgrammedPort {
                        tap: tap.clone(),
                        rules: if hidden {
                            Vec::new()
                        } else {
                            f.rules.get(port).cloned().unwrap_or_default()
                        },
                    },
                )
            })
            .collect())
    }

    fn agrees(&self, port: &str, have: &ProgrammedPort, want: &[ResolvedRule]) -> bool {
        let f = self.fabric.lock().unwrap();
        if !f.holds_rules_elsewhere {
            return have.rules == want;
        }
        f.rules.get(port).map(Vec::as_slice).unwrap_or_default() == want
    }

    async fn program(
        &self,
        port: &str,
        _spec: &PortSpec,
        _network: &NetworkSpec,
        rules: &[ResolvedRule],
    ) -> Result<String> {
        let mut f = self.fabric.lock().unwrap();
        if let Some(why) = f.faults.get(port) {
            return Err(HostError::failed(why));
        }
        if let Some((fabric, host)) = &self.cell {
            fabric.make(host, port, rules)?;
        }
        let tap = tap_of(port);
        if let Some(why) = f.closed.get(port).cloned() {
            return Err(HostError::Unfiltered { tap, why });
        }
        f.taps.insert(port.to_string(), tap.clone());
        f.rules.insert(port.to_string(), rules.to_vec());
        Ok(tap)
    }

    async fn prepare_incoming(
        &self,
        port: &str,
        spec: &PortSpec,
        network: &NetworkSpec,
        rules: &[ResolvedRule],
    ) -> Result<String> {
        if self.cell.is_none() {
            return self.program(port, spec, network, rules).await;
        }
        let tap = tap_of(port);
        let mut f = self.fabric.lock().unwrap();
        f.taps.insert(port.to_string(), tap.clone());
        Ok(tap)
    }

    async fn take_over(
        &self,
        port: &str,
        _spec: &PortSpec,
        _network: &NetworkSpec,
        from: &[&str],
    ) -> Result<bool> {
        let Some((fabric, host)) = &self.cell else {
            return Ok(true);
        };
        let mut f = self.fabric.lock().unwrap();
        if let Some(why) = f.faults.get(port) {
            return Err(HostError::failed(why));
        }
        let mut ports = fabric.ports.lock().unwrap();
        let Some(bound) = ports.get_mut(port) else {
            return Ok(false);
        };
        if bound.host != *host && !from.contains(&bound.host.as_str()) {
            return Ok(false);
        }
        bound.host = host.clone();
        f.rules.insert(port.to_string(), bound.rules.clone());
        Ok(true)
    }

    async fn unprogram(&self, port: &str) -> Result<()> {
        let mut f = self.fabric.lock().unwrap();
        *f.unprograms.entry(port.to_string()).or_default() += 1;
        if let Some((fabric, _)) = &self.cell
            && self.is_mine(port)
        {
            fabric.ports.lock().unwrap().remove(port);
        }
        f.taps.remove(port);
        f.rules.remove(port);
        // After the tap, deliberately: a real teardown removes the device first
        // and then the fabric's port, so the failure worth modelling is the one
        // that leaves nothing on the machine and everything on the fabric.
        if let Some(why) = f.teardown_faults.get(port) {
            return Err(HostError::failed(why));
        }
        Ok(())
    }

    fn left_over(&self) -> BTreeSet<String> {
        let f = self.fabric.lock().unwrap();
        let elsewhere = f.taps.keys().filter(|port| !self.is_mine(port));
        elsewhere.cloned().collect()
    }
}

// ---- bgp -------------------------------------------------------------------

/// A routing daemon that remembers what it was told and says what a test set.
#[derive(Clone, Default)]
pub struct FakeBgp {
    inner: Arc<Mutex<FakeBgpState>>,
}

#[derive(Default)]
struct FakeBgpState {
    applied: Option<crate::bgp::BgpDesired>,
    applies: usize,
    peers: BTreeMap<String, crate::bgp::PeerObservation>,
}

impl FakeBgp {
    pub fn new() -> Self {
        Self::default()
    }
    /// What the daemon was last asked to say.
    pub fn applied(&self) -> Option<crate::bgp::BgpDesired> {
        self.inner.lock().unwrap().applied.clone()
    }
    pub fn applies(&self) -> usize {
        self.inner.lock().unwrap().applies
    }
    /// Make a neighbour answer.
    pub fn answer(&self, peer: &str, state: &str, announced: u32) {
        self.inner.lock().unwrap().peers.insert(
            peer.to_string(),
            crate::bgp::PeerObservation {
                state: state.to_string(),
                announced,
            },
        );
    }
}

#[async_trait]
impl crate::bgp::BgpSpeaker for FakeBgp {
    async fn apply(&self, desired: &crate::bgp::BgpDesired) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        inner.applied = Some(desired.clone());
        inner.applies += 1;
        Ok(())
    }
    async fn observe(&self) -> Result<BTreeMap<String, crate::bgp::PeerObservation>> {
        Ok(self.inner.lock().unwrap().peers.clone())
    }
    async fn is_speaking(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .applied
            .as_ref()
            .is_some_and(|d| !d.sessions.is_empty())
    }
}

/// Put a script a test is about to run where it is looked for.
///
/// Written by another process. A file this one has open for writing is
/// inherited by whatever another test starts in that moment, and until that is
/// through its own `exec`, running the file fails with "Text file busy".
pub fn write_script(path: &std::path::Path, script: impl AsRef<[u8]>) {
    use std::io::Write;
    let mut writer = std::process::Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .expect("a shell");
    let mut into = writer.stdin.take().expect("it was asked for");
    into.write_all(script.as_ref()).expect("the shell reads it");
    drop(into);
    assert!(writer.wait().expect("the shell ends").success());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_url(url: &str) -> ImageSource<'_> {
        ImageSource {
            url,
            size_bytes: 1 << 20,
            local_roots: &[],
            fetching: Box::leak(Box::default()),
        }
    }

    fn request() -> VmRequest {
        VmRequest {
            devices: Vec::new(),
            instance: "projects/p1/instances/i1".into(),
            vcpus: 2,
            memory_mib: 2048,
            image: "sha256:abc".into(),
            root_disk_gib: 10,
            boot_disk: None,
            boot_volume: None,
            nics: vec![],
            cpu_baseline: None,
            machine_type: None,
            cloud_init: None,
        }
    }

    #[tokio::test]
    async fn a_guest_will_not_start_without_its_image_and_disk() {
        let vmm = FakeVmm::new();
        assert!(vmm.start(&request()).await.is_err());
        vmm.pull_image(
            "sha256:abc",
            "sha256:abc",
            from_url("http://images.invalid/x"),
        )
        .await
        .unwrap();
        assert!(
            vmm.start(&request()).await.is_err(),
            "started without a disk"
        );
        vmm.create_disk(
            "projects/p1/instances/i1",
            10,
            "projects/p1/images/sha256-abc",
            velstra_cloud_model::resources::ImageFormat::Raw,
        )
        .await
        .unwrap();
        vmm.start(&request()).await.unwrap();
        assert!(vmm.is_running("projects/p1/instances/i1"));
    }

    #[tokio::test]
    async fn a_second_handle_is_the_same_machine() {
        // The property the restart tests rest on: another handle sees the same
        // guests, because a node has one machine and not one per process.
        let vmm = FakeVmm::new();
        vmm.pull_image(
            "sha256:abc",
            "sha256:abc",
            from_url("http://images.invalid/x"),
        )
        .await
        .unwrap();
        vmm.create_disk(
            "projects/p1/instances/i1",
            10,
            "projects/p1/images/sha256-abc",
            velstra_cloud_model::resources::ImageFormat::Raw,
        )
        .await
        .unwrap();
        vmm.start(&request()).await.unwrap();

        let other = vmm.clone();
        drop(vmm);
        assert!(other.is_running("projects/p1/instances/i1"));
    }

    #[tokio::test]
    async fn a_crashed_guest_is_visible_as_failed_rather_than_absent() {
        let vmm = FakeVmm::new();
        vmm.pull_image(
            "sha256:abc",
            "sha256:abc",
            from_url("http://images.invalid/x"),
        )
        .await
        .unwrap();
        vmm.create_disk(
            "projects/p1/instances/i1",
            10,
            "projects/p1/images/sha256-abc",
            velstra_cloud_model::resources::ImageFormat::Raw,
        )
        .await
        .unwrap();
        vmm.start(&request()).await.unwrap();
        vmm.crash("projects/p1/instances/i1");

        let host = vmm.observe().await.unwrap();
        let vm = &host.vms["projects/p1/instances/i1"];
        assert_eq!(vm.state, InstanceState::Failed);
        assert!(vm.pid.is_none(), "a crashed VMM still had a process");
    }

    #[tokio::test]
    async fn an_injected_fault_is_what_the_operator_will_read() {
        let vmm = FakeVmm::new();
        vmm.cache_image("sha256:abc");
        vmm.create_disk(
            "projects/p1/instances/i1",
            10,
            "projects/p1/images/sha256-abc",
            velstra_cloud_model::resources::ImageFormat::Raw,
        )
        .await
        .unwrap();
        vmm.fail(
            Fault::Start,
            "projects/p1/instances/i1",
            "no hugepages left",
        );
        let err = vmm.start(&request()).await.unwrap_err();
        assert!(err.to_string().contains("hugepages"));
        vmm.heal(Fault::Start, "projects/p1/instances/i1");
        vmm.start(&request()).await.unwrap();
    }

    /// A machine with the guest's image and disk already on it, ready to
    /// receive.
    async fn ready(network: &FakeNetwork, id: &str) -> FakeVmm {
        let vmm = network.host(id);
        vmm.cache_image("sha256:abc");
        vmm.create_disk(
            "projects/p1/instances/i1",
            10,
            "projects/p1/images/sha256-abc",
            velstra_cloud_model::resources::ImageFormat::Raw,
        )
        .await
        .unwrap();
        vmm
    }

    #[tokio::test]
    async fn a_guest_moves_to_whatever_is_listening_at_the_url_and_stays_the_same_guest() {
        let wire = FakeNetwork::new();
        let source = ready(&wire, "node-a").await;
        let destination = ready(&wire, "node-b").await;
        source.start(&request()).await.unwrap();
        let uptime = source.started_at("projects/p1/instances/i1");

        let url = destination
            .prepare_receiver(&request(), &[], MigrationMode::Live)
            .await
            .unwrap();
        assert!(url.contains("node-b"), "{url}");
        source
            .send(&Transfer {
                instance: "projects/p1/instances/i1".into(),
                url: url.clone(),
                mode: MigrationMode::Live,
                downtime_ms: 300,
                timeout_s: 3600,
                connections: 1,
            })
            .await
            .unwrap();

        assert!(!source.is_running("projects/p1/instances/i1"));
        assert!(destination.is_running("projects/p1/instances/i1"));
        // The same guest, not a new one: a migration a tenant can see in their
        // own `uptime` is a migration that was not live.
        assert_eq!(destination.started_at("projects/p1/instances/i1"), uptime);
        // And nothing is listening at that URL any more — the receiver was what
        // took delivery, and having taken it, it is a running VMM.
        assert!(!destination.is_receiving("projects/p1/instances/i1"));
    }

    #[tokio::test]
    async fn a_transfer_that_fails_leaves_the_guest_where_it_was_and_says_what_it_copied() {
        // Pre-copy's whole point, in the one place every test of it rests on.
        let wire = FakeNetwork::new();
        let source = ready(&wire, "node-a").await;
        let destination = ready(&wire, "node-b").await;
        source.start(&request()).await.unwrap();
        let url = destination
            .prepare_receiver(&request(), &[], MigrationMode::Live)
            .await
            .unwrap();
        source.fail(
            Fault::Send,
            "projects/p1/instances/i1",
            "the far end stopped answering",
        );

        let err = source
            .send(&Transfer {
                instance: "projects/p1/instances/i1".into(),
                url,
                mode: MigrationMode::Live,
                downtime_ms: 300,
                timeout_s: 3600,
                connections: 1,
            })
            .await
            .unwrap_err();

        assert!(err.to_string().contains("stopped answering"));
        assert!(
            source.is_running("projects/p1/instances/i1"),
            "a failed transfer took the guest with it"
        );
        assert!(!source.is_sending("projects/p1/instances/i1"));
        assert!(!destination.is_running("projects/p1/instances/i1"));
        // It got some of the way, and the destination can say how far.
        assert!(destination.received_mib("projects/p1/instances/i1") > 0);
        assert!(destination.is_receiving("projects/p1/instances/i1"));
    }

    #[tokio::test]
    async fn a_receiver_is_asked_for_twice_and_answers_with_the_one_it_has() {
        let wire = FakeNetwork::new();
        let destination = ready(&wire, "node-b").await;
        let first = destination
            .prepare_receiver(&request(), &[], MigrationMode::Live)
            .await
            .unwrap();
        let again = destination
            .prepare_receiver(&request(), &[], MigrationMode::Live)
            .await
            .unwrap();
        assert_eq!(first, again, "a second receiver bound a second port");

        // A receiver that cannot bind is a failure with a sentence on it, and
        // the machine is left with nothing listening rather than with something
        // half-started.
        let other = wire.host("node-c");
        other.fail(
            Fault::PrepareReceiver,
            "projects/p1/instances/i1",
            "no hugepages left",
        );
        assert!(
            other
                .prepare_receiver(&request(), &[], MigrationMode::Live)
                .await
                .is_err()
        );
        assert!(!other.is_receiving("projects/p1/instances/i1"));
    }

    #[tokio::test]
    async fn sending_to_a_node_that_is_gone_fails_and_keeps_the_guest() {
        let wire = FakeNetwork::new();
        let source = ready(&wire, "node-a").await;
        let url = {
            let destination = ready(&wire, "node-b").await;
            destination
                .prepare_receiver(&request(), &[], MigrationMode::Live)
                .await
                .unwrap()
            // …and the whole machine goes away, the way a node does.
        };
        source.start(&request()).await.unwrap();

        let err = source
            .send(&Transfer {
                instance: "projects/p1/instances/i1".into(),
                url,
                mode: MigrationMode::Live,
                downtime_ms: 300,
                timeout_s: 3600,
                connections: 1,
            })
            .await
            .unwrap_err();

        assert!(err.to_string().contains("nothing is listening"), "{err}");
        assert!(source.is_running("projects/p1/instances/i1"));
        assert!(!source.is_sending("projects/p1/instances/i1"));
    }

    #[tokio::test]
    async fn reopening_a_volume_returns_the_device_it_already_has() {
        // Idempotence where it is dangerous to get wrong: a second device for
        // one volume is a guest with two views of the same bytes.
        let vmm = FakeVmm::new();
        let first = vmm
            .open_volume(
                "i1",
                "projects/p1/volumes/v1",
                "/fake/projects~p1~volumes~v1",
                false,
                Default::default(),
            )
            .await
            .unwrap();
        let again = vmm
            .open_volume(
                "i1",
                "projects/p1/volumes/v1",
                "/fake/projects~p1~volumes~v1",
                false,
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(first, again);
    }
}
