//! What a node can be asked to do to itself, and what it can be asked about.
//!
//! Two traits, and the split between them is deliberate. [`Vmm`] owns
//! everything with a lifetime on this machine — image bytes, root disks, guest
//! processes, open volumes. [`Datapath`] owns ports, because programming a port
//! is the fabric's job and the fabric is a different piece of software with a
//! different failure mode; a hypervisor that cannot reach its network is a
//! different incident from a hypervisor that cannot start a guest, and folding
//! them into one trait would make the two indistinguishable in a report.
//!
//! The important method on both is `observe`. Every other method changes the
//! machine; `observe` is the *only* source of what is true on it. Nothing in
//! this crate remembers what it did — see [`crate::agent`] for why that is the
//! whole recovery model rather than an optimisation.

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use velstra_cloud_model::{
    carried::{Arriving, DeviceOptions},
    meta::Timestamp,
    migration::MigrationMode,
    resources::{Capacity, InstanceState, NetworkSpec, PortSpec},
    security::ResolvedRule,
    throttle::Limits,
};

use crate::{disk_transfer::DiskHere, image_fetch::ImageSource};

#[derive(Debug, thiserror::Error)]
pub enum HostError {
    /// The machine refused, and this sentence is what an operator will read on
    /// the object. It is written for them, not for a log parser.
    #[error("{0}")]
    Failed(String),
    /// Something that is there did not answer in time. Kept apart where silence
    /// means more than a refusal does.
    #[error("{0}")]
    NoAnswer(String),
    /// Nothing is wrong, and it is not there yet: something was begun that ends by
    /// itself. Asking again later is how to go on.
    #[error("{0}")]
    Waiting(String),
    /// Everything else about the port is done. It stays closed because nobody has
    /// confirmed its filter, and its tap is left down.
    #[error("{why}")]
    Unfiltered { tap: String, why: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl HostError {
    pub fn failed(what: impl std::fmt::Display) -> Self {
        Self::Failed(what.to_string())
    }
}

pub type Result<T> = std::result::Result<T, HostError>;

/// One guest, as seen on the host right now.
///
/// There is no `Booting` here for the same reason there is none in the model:
/// a value that means "in progress" outlives whatever wrote it, and then it is
/// a lie nobody owns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmObservation {
    /// The size this guest is actually running with.
    ///
    /// Read back off the running VMM rather than remembered, the same way its
    /// devices are: a restarted agent has to recover what a machine *is* from
    /// the machine, not from a table.
    pub size: Option<velstra_cloud_model::resources::RunningSize>,
    /// The last of what this guest wrote to its console, and how much it wrote
    /// in total.
    ///
    /// Read on every pass because a guest's last words arrive at whatever
    /// moment it stops being able to speak, and a tail fetched only when
    /// somebody asks is a tail fetched after the VMM has been torn down.
    /// Whether it is *published* is the agent's decision, not this one — see
    /// `Agent::publish_console`.
    pub console_tail: String,
    pub console_bytes: u64,
    /// PCI addresses this guest currently holds, as the VMM was told to give
    /// it. Observed rather than remembered, so a restarted agent recovers it
    /// from the machine like everything else here.
    pub devices: Vec<String>,
    pub state: InstanceState,
    /// The host process, for the console and for an operator with `ps`. Absent
    /// once the VMM is gone, which is exactly how a crash becomes visible.
    pub pid: Option<u32>,
    pub started_at: Option<Timestamp>,
}

/// A receiver waiting for a guest that is being moved here.
///
/// Everything in it is read off the machine on every scan, which is the point:
/// a receiver is a process, and a process that died has to stop being ready or
/// the source sends into nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receiver {
    /// Where the source must send — read back from what is actually listening,
    /// never the URL this node asked for. The two differ exactly when it
    /// matters: a port that could not be bound, a receiver started by an
    /// earlier agent, a socket that was cleaned up underneath us.
    pub url: String,
    /// What has arrived so far. Progress for an operator watching a large guest
    /// move, and zero from a VMM that will not say — a backend that cannot
    /// count reports nothing rather than an invention.
    pub received_mib: u64,
    /// How far it has got. A receiver whose transfer failed is of no more use
    /// and must not go on being offered to the source.
    pub phase: velstra_cloud_model::handover::ReceiverPhase,
    /// The volumes it was started with, by name. `None` where it did not say, and
    /// where that is not how volumes get here: see [`Vmm::receives_with_volumes`].
    pub volumes: Option<BTreeMap<String, ReceivedVolume>>,
}

/// A volume a receiver was started with. It may not be written to before the guest
/// is there.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReceivedVolume {
    /// The uid of the attachment it was opened for.
    pub attachment: String,
    pub at: String,
    pub limits: Limits,
    pub device_options: DeviceOptions,
}

/// What one guest's disks have moved since it started.
///
/// Summed over every disk it holds: a guest with a root disk and two volumes
/// is one guest, and "is this thing hammering the pool" is not a question with
/// three answers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskTraffic {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_ops: u64,
    pub write_ops: u64,
}

/// A disk a guest has open that is not the one this agent keeps for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenDisk {
    /// The volume it was opened as, where the hypervisor keeps that beside it.
    pub volume: Option<String>,
    /// Where it is, spelled as an attachment spells it.
    pub place: String,
}

/// Everything the reconcile functions need to know about this machine, gathered
/// in one scan so a single pass sees one consistent picture of the host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostState {
    /// Keyed by instance resource name.
    pub vms: BTreeMap<String, VmObservation>,
    /// Image digests present *and verified*. An unverified copy is not in here,
    /// because "cached" is what the agent boots from without asking again.
    pub images: BTreeSet<String>,
    /// What is on its way in: a partial or unverified copy in the incoming
    /// directory. Observed like everything else here, so a node that died
    /// mid-download says so on its next pass without a flag to clean up.
    pub fetching: BTreeSet<String>,
    /// Block devices this machine has, and what each is being used for.
    ///
    /// Observed like everything else here, on every pass: a disk that was
    /// plugged in, or one that stopped being spare because somebody put a
    /// filesystem on it, is a change the next pass has to see. A cached list is
    /// how a console offers a disk that is no longer free.
    pub devices: Vec<velstra_cloud_model::ceph::BlockDevice>,
    /// PCI devices this machine has, and what each is being used for.
    ///
    /// Empty on a machine with no PCI bus or no readable sysfs, which is the
    /// honest answer and not an error: most nodes never pass anything through.
    pub pci_devices: Vec<velstra_cloud_model::pci::PciDevice>,
    /// How this machine was installed and which build it runs — image with
    /// slots, package, or the NixOS module. Read off the filesystem and the
    /// partition table, never from a label; see `installed`.
    pub installed: velstra_cloud_model::installed::Installed,
    /// The hypervisor on this machine, as a guest started now would get it.
    pub hypervisor: Option<velstra_cloud_model::hypervisor::NodeHypervisor>,
    /// The hypervisor process each running guest is in, keyed like `vms`. One
    /// that could not be asked is missing.
    pub hypervisors: BTreeMap<String, velstra_cloud_model::hypervisor::GuestHypervisor>,
    /// This machine's processor, and whether its VMM can present another.
    ///
    /// `None` only before the first pass. Read centrally — see
    /// `velstra_cloud_model::cpu` — never by this node to decide anything
    /// about itself.
    pub cpu: Option<velstra_cloud_model::cpu::NodeCpu>,
    /// What this machine runs of Ceph, when it runs any. `None` on the nodes
    /// that do not, which in most cells is most of them.
    pub ceph: Option<velstra_cloud_model::ceph::NodeCeph>,
    /// Volume name to the device the guest sees, for the volumes this node
    /// currently holds open.
    pub volumes: BTreeMap<String, String>,
    /// What each open volume may take, as its hypervisor says. One that is in
    /// `volumes` and not here has a hypervisor that does not say.
    pub limits: BTreeMap<String, velstra_cloud_model::throttle::Limits>,
    /// The disks each guest has open beside the one this agent keeps for it, and
    /// where they are. As the hypervisor says it, whatever they were opened for.
    pub open_disks: BTreeMap<String, Vec<OpenDisk>>,
    /// How each volume that was attached to a running guest is plugged in, by the
    /// name of the volume. As the hypervisor says it, where it is needed at all.
    pub device_options: BTreeMap<String, DeviceOptions>,
    /// Guests here whose hypervisor runs, or may run, and did not answer that
    /// question. That they are not in `open_disks` says nothing, and neither does it
    /// that a volume of theirs is not in `volumes`. One that has ended is not here:
    /// it has nothing open.
    pub silent_on_disks: BTreeSet<String>,
    /// Guests whose hypervisor runs, or may run, and of which nobody can say which PCI
    /// devices they hold.
    pub silent_on_devices: BTreeSet<String>,
    /// PCI devices that are a guest's although its entry in `vms` does not say so, or it
    /// has none: its hypervisor may run and does not show it, or this node has just
    /// given them.
    pub also_held: BTreeMap<String, Vec<String>>,
    /// Whether the machine did not say who runs on it. A guest that is not in `vms`
    /// may run all the same.
    pub may_run_others: bool,
    /// Receivers listening on this machine right now, keyed by the instance
    /// each one is waiting for. A guest that has arrived is in `vms` and no
    /// longer here: the receiver was the thing that took delivery, and once it
    /// has, it is a running VMM rather than a receiver.
    pub receivers: BTreeMap<String, Receiver>,
    /// Instances this machine is sending away right now.
    ///
    /// Observed, like everything else, because a transfer outlives the pass
    /// that started it: without this an agent would start a second send on top
    /// of the first on every resync while a large guest copies.
    pub sending: BTreeSet<String>,
    /// Asynchronous transfer failures reported by the running VMM. These do
    /// not mean the source guest failed or that ownership may be released.
    pub migration_failures: BTreeMap<String, String>,
    /// Guests with a hypervisor process here that gave no answer, or that could
    /// not be asked. Whatever else is said about them is a guess: nothing that
    /// another node depends on may be concluded from it.
    pub unanswered: BTreeSet<String>,
    /// Guests that still run in the process they arrived in. One that was moved
    /// here and is not among them has been started from its disk since.
    pub arrived: BTreeSet<String>,
}

impl HostState {
    /// Whether this guest's hypervisor has said that it is running it.
    pub fn runs(&self, instance: &str) -> bool {
        !self.unanswered.contains(instance)
            && self.vms.get(instance).is_some_and(|vm| {
                vm.state == velstra_cloud_model::resources::InstanceState::Running
            })
    }

    /// Whether it runs here as far as anybody can tell: also one whose hypervisor is there
    /// and does not answer.
    pub fn may_run(&self, instance: &str) -> bool {
        self.unanswered.contains(instance) || self.runs(instance)
    }
}

impl HostState {
    /// The PCI devices of this guest, as far as anything here says so.
    pub fn devices_of(&self, guest: &str) -> Vec<String> {
        let running = self.vms.get(guest).map(|vm| &vm.devices);
        let mut held: Vec<String> = Vec::new();
        for address in running
            .into_iter()
            .chain(self.also_held.get(guest))
            .flatten()
        {
            if !held.contains(address) {
                held.push(address.clone());
            }
        }
        held
    }

    /// Whether this guest may hold devices that nothing here names.
    pub fn is_silent_on_devices(&self, guest: &str) -> bool {
        self.silent_on_devices.contains(guest)
            || (self.may_run_others && !self.vms.contains_key(guest))
    }
}

/// What a guest needs to exist. Assembled by the agent from the instance's
/// spec plus what the datapath handed back, so a `Vmm` never reads a resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmRequest {
    /// The instance resource name — the identity everything on the host is
    /// keyed by, so a restarted agent can match a running process back to an
    /// object without a local table.
    pub instance: String,
    pub vcpus: u32,
    pub memory_mib: u64,
    pub image: String,
    pub root_disk_gib: u64,
    /// Where the root disk is, when the guest boots from a volume.
    ///
    /// `None` — every guest before this — means the VMM is to use the file
    /// this agent keeps for it, sized by `root_disk_gib`. `Some` is the place
    /// an attached disk would be opened by: a path, or an `rbd:` image. A guest
    /// that boots from one is not tied to this machine's filesystem, which is
    /// the whole reason to do it.
    pub boot_disk: Option<String>,
    /// Resource identity for observing the boot volume without hot-plugging it again.
    pub boot_volume: Option<String>,
    /// The guest's NICs, in the order the instance's ports are declared. The
    /// order is the guest's NIC order, and a guest that finds its addresses on
    /// the wrong NIC after a restart is an outage with no error message.
    pub nics: Vec<Nic>,
    /// The CPU this guest is to be given. `None` is the host's own.
    ///
    /// Carried on the request rather than in the node's local layout, and that
    /// placement is load-bearing twice over. It is a per-start decision, so a
    /// baseline declared while a guest runs governs it only at its next start
    /// — which is the whole adoption model. And a migration receiver rebuilds
    /// this same request, so both ends of a transfer describe the same machine
    /// without either side reading configuration the other cannot see.
    pub cpu_baseline: Option<velstra_cloud_model::cpu::CpuLevel>,
    /// The QEMU machine type this guest is meant to have. A start takes this
    /// node's newest where it does not have that one; a receiver has to have it,
    /// because the guest that arrives runs with it already.
    pub machine_type: Option<String>,
    /// PCI addresses to pass into the guest, chosen by the agent from what its
    /// node has free.
    ///
    /// Addresses rather than classes, because by this point the choice has
    /// been made: a class is what an instance asks for and what the scheduler
    /// places on, and a VMM needs the one device it is to attach.
    pub devices: Vec<String>,
    /// A local NoCloud seed, attached as a read-only configuration drive.
    /// Networking lives here so a guest does not need networking in order to
    /// fetch the configuration that gives it networking.
    pub cloud_init: Option<CloudInitSeed>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloudInitSeed {
    pub meta_data: String,
    pub user_data: String,
    pub network_config: String,
}

/// One NIC, as the host has to build it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Nic {
    /// The host tap device the datapath handed back for this port.
    pub tap: String,
    /// The hardware address the guest must come up with — the port's, so that
    /// the platform and the guest agree about which NIC this is.
    ///
    /// Everything downstream of a NIC is keyed by it: DHCP finds the guest's
    /// binding by it, the metadata service's network document matches on it,
    /// and the fabric's filters are written against it. A VMM left to invent
    /// one gives the guest an identity nothing else in the system has heard of,
    /// and a guest that is migrated comes back as a different machine.
    ///
    /// `None` only for a port that has no MAC of its own, where letting the
    /// VMM choose is still better than refusing to start the guest.
    pub mac: Option<String>,
}

/// What a transfer needs. Assembled by the agent from the migration's spec, so
/// a `Vmm` never reads a resource — the same rule [`VmRequest`] follows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transfer {
    pub instance: String,
    /// `unix:/path` on one machine or `tcp:host:port` between two, exactly as
    /// the destination published it.
    pub url: String,
    pub mode: MigrationMode,
    pub downtime_ms: u32,
    pub timeout_s: u32,
    /// Parallel streams. More than one is unsupported over a unix socket, and a
    /// backend that is handed both must refuse rather than half-obey.
    pub connections: u8,
}

#[async_trait]
pub trait Vmm: Send + Sync + 'static {
    /// Read the machine. Never a cache, never a file this process wrote.
    async fn observe(&self) -> Result<HostState>;

    /// What this backend is called, for the node to report.
    ///
    /// An operator could choose between QEMU and Cloud Hypervisor with `--vmm`
    /// and then had no way to find out which a machine was running — not in the
    /// console, not over the API. A fleet where half the nodes do passthrough
    /// and half do not is one you have to be able to look at.
    fn vmm_name(&self) -> &'static str;

    /// Fetch and verify an image. Must be idempotent: an image already present
    /// and verified is a success, not an error.
    ///
    /// `source` is where the bytes come from — the registered image's
    /// `spec.source_url`. It is a parameter rather than something this node
    /// derives because a node has no way to invent it: the digest in the name
    /// says what the bytes must hash to, and says nothing about where they are.
    /// Passing only the digest is what left this agent able to *verify* an image
    /// and unable to *obtain* one.
    async fn pull_image(&self, image: &str, digest: &str, source: ImageSource<'_>) -> Result<()>;

    /// Make the guest's root disk: a copy of `image`, grown to `gib`.
    ///
    /// The copy is not a step afterwards. A disk that exists empty for even one
    /// pass is a disk a guest can be started from, and a guest booted off an
    /// empty disk fails in the least legible way there is.
    async fn create_disk(
        &self,
        instance: &str,
        gib: u64,
        image: &str,
        format: velstra_cloud_model::resources::ImageFormat,
    ) -> Result<()>;

    /// Make an existing root disk bigger.
    ///
    /// Only bigger. Shrinking a disk a filesystem is living on destroys it,
    /// and the platform's answer to a smaller number is to refuse the change,
    /// not to act on it.
    ///
    /// The guest is not running when this is called — growing under a running
    /// guest needs the VMM to be told, and until it is, the platform's answer
    /// to a resize is the same as for vCPUs and memory: it takes effect on the
    /// next start, and the object says so.
    async fn grow_disk(&self, instance: &str, gib: u64) -> Result<()>;

    /// How large this guest's root disk is, in whole gibibytes, or `None` if it
    /// has none here.
    ///
    /// Asked about one guest and not read for all of them: the directory can be
    /// every machine's, and a file another one had open when it was lost answers
    /// nobody for a minute and a half. One that says nothing in time is an error
    /// and not a guest without a disk.
    async fn root_disk_gib(&self, instance: &str) -> Result<Option<u64>>;

    /// The id that is written down beside this guest's root disk, if one can be made out.
    /// See [`velstra_cloud_model::disk_id`].
    async fn root_disk_id(&self, instance: &str) -> Result<Option<String>>;

    /// Write it down, so that it is there after a power failure as well.
    async fn write_root_disk_id(&self, instance: &str, id: &str) -> Result<()>;

    /// What is here of a root disk of this guest: the disk itself, or a copy that has not
    /// come to its end. Nobody has copied it, as long as nothing says so.
    async fn disk_here(&self, instance: &str) -> Result<Option<DiskHere>> {
        let is_whole = self.root_disk_gib(instance).await?.is_some();
        Ok(is_whole.then(|| DiskHere {
            is_whole,
            ..Default::default()
        }))
    }

    /// Write down that this node deletes the disk with this id. The note is where the disks
    /// are, and outlives the directory of the guest.
    async fn note_deleted(&self, id: &str) -> Result<()>;

    /// Whether that was written down. An error when the storage does not say.
    async fn has_deleted(&self, id: &str) -> Result<bool>;

    /// Forget what this node has noted of guests other than these, which are uids.
    async fn forget_deleted(&self, node: &str, except: BTreeSet<String>) -> Result<()>;

    /// The disks that a copy found in its place and did not replace, each with the guest
    /// whose directory it is in.
    async fn set_aside(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// The name of the directory the guests are in. Every node that reaches the same
    /// one is told the same. An error when its storage does not say.
    async fn state_dir_id(&self) -> Result<String>;

    /// Write down beside this guest's root disk that this node takes it with
    /// `migration`. An error when the disk is not here.
    async fn expect_guest(&self, instance: &str, migration: &str) -> Result<()>;

    /// The move that is written down beside this guest's root disk. The source of it
    /// asks: finding its own move there, it knows that the destination has the same disk.
    async fn guest_expected(&self, instance: &str) -> Result<Option<String>>;

    /// Whether a receiver has to be started with the volumes that were attached to
    /// the guest. Otherwise the sender tells it about them.
    fn receives_with_volumes(&self) -> bool {
        false
    }

    /// Whether a tap that is down stays down when a guest starts on it. One that sets it
    /// up itself would open a port whose filter is not confirmed.
    fn leaves_ports_down(&self) -> bool {
        false
    }

    /// Every guest that has a hypervisor process on this machine, arrived or
    /// not. From the kernel, and without waiting for anything.
    fn guests_alive(&self) -> Vec<String>;

    /// Those of them that [`Self::pull_the_plug`] could not end, because this
    /// kernel does not offer it.
    fn guests_out_of_reach(&self) -> Vec<String>;

    /// Kill whatever process this guest has here, without asking it and without
    /// waiting for the end or for anything else. What it leaves behind is for
    /// [`Self::kill`].
    fn pull_the_plug(&self, instance: &str) -> Result<()>;

    /// Remove a cached image from this machine, by the name its bytes are
    /// filed under. Already gone is not a failure.
    ///
    /// On the backend rather than derived by the agent, for the reason
    /// `disk_path` gives: where a backend keeps its files is the backend's.
    async fn forget_image(&self, stored_as: &str) -> Result<()>;

    /// What this guest's disks have moved, summed across every one of them.
    ///
    /// Asked of the VMM rather than worked out from the host, because the host
    /// sees a file being written and not which guest disk it was — and a
    /// number derived from something else is one an operator would size
    /// storage from.
    ///
    /// `None` for a guest that is not running here, and for a backend that
    /// cannot answer. Absence, never a zero: a zero reads as "this guest
    /// touches no disk", which is something people act on.
    ///
    /// Default `None`, so a backend that has nothing to say — the fake, and
    /// anything written later — does not have to pretend.
    async fn disk_traffic(&self, _instance: &str) -> Option<DiskTraffic> {
        None
    }

    /// Reclaim bytes under `incoming` that nobody is coming back for.
    ///
    /// Rejected copies, stalled `.partial` files, and bare copies of a fetch
    /// that died between finishing and verifying. Nothing under `incoming` was
    /// ever deleted, so a bad mirror left a file on every node for the life of
    /// the machine — and, until `arriving` learned to skip it, that node
    /// reported the image it had refused as one it was fetching.
    ///
    /// Default zero, so the fake and anything written later need not pretend.
    /// Called only from the sweep that already has a retention knob, never from
    /// the fetch path: a rejection has to outlive the pass that made it.
    async fn forget_stale_arrivals(&self, _older_than_seconds: u64) -> usize {
        0
    }

    /// How long ago that image was written, in seconds, or `None` when this
    /// machine does not have it.
    ///
    /// The publish time in practice — nothing touches the file afterwards —
    /// so it answers "how long since this node fetched it" and not "how long
    /// since a guest used it". The difference is what makes the sweep safe:
    /// an image something references is never removed however old it is.
    async fn image_age_seconds(&self, stored_as: &str) -> Option<u64>;

    /// Where this guest's root disk is on this machine, for something that has
    /// to read the bytes rather than boot them.
    ///
    /// Exactly one caller: making an image out of a guest somebody built by
    /// hand. It is on this trait rather than derived by the agent because the
    /// agent has no business knowing a backend's filesystem layout — and a
    /// backend that keeps the disk somewhere unreadable (a network block
    /// device, a pool volume) answers `None` and says so rather than handing
    /// out a path that opens to nothing.
    fn disk_path(&self, instance: &str) -> Option<std::path::PathBuf> {
        let _ = instance;
        None
    }

    /// The directory of this guest, for a sentence that names it. Asks the storage nothing,
    /// which may be away or not answer.
    fn guest_dir(&self, instance: &str) -> Option<std::path::PathBuf> {
        let _ = instance;
        None
    }

    /// Why this backend starts no guest at the moment, if it does not.
    ///
    /// About the hypervisor on this machine and not about one guest, so the
    /// node can say it before anybody tries. `None` is the ordinary answer.
    /// Guests that are already running are not affected by it.
    async fn refuses_to_start(&self) -> Option<String> {
        None
    }

    async fn start(&self, request: &VmRequest) -> Result<()>;

    async fn stop(&self, instance: &str) -> Result<()>;

    /// Remove the guest and everything of it on this node.
    /// Take the power away, for a guest that was asked to shut down and did
    /// not. The disk and the object stay; only the machine stops.
    ///
    /// Separate from [`stop`] because they are different acts and a reader of
    /// this trait should be able to tell which one is happening: one asks an
    /// operating system to close its files, the other loses whatever was not
    /// written.
    ///
    /// [`stop`]: Vmm::stop
    async fn kill(&self, instance: &str) -> Result<()>;

    async fn delete(&self, instance: &str) -> Result<()>;

    /// Whether any hypervisor process of this guest exists here, whatever it is
    /// doing and whether or not it answers.
    ///
    /// The other node starts the guest because this says no, so it is asked of
    /// whatever supervises the process and never concluded from a socket.
    async fn holds_process(&self, instance: &str) -> Result<bool>;

    /// Returns once a guest that is being sent to this machine runs here.
    ///
    /// It looks every `poll`, many times a second, so an implementation asks that
    /// guest's hypervisor and nothing else. No answer is a no: it looks again.
    async fn arrival(&self, instance: &str, poll: std::time::Duration) {
        while !self.observe().await.is_ok_and(|host| host.runs(instance)) {
            tokio::time::sleep(poll).await;
        }
    }

    /// Open a volume for a guest and return the device the guest sees.
    /// Plug a volume into a running guest.
    ///
    /// `at` is where the bytes are — the pool's own answer, carried on the
    /// volume's status. It is a parameter rather than something derived here
    /// because a hypervisor has no idea whether a volume is a file, a logical
    /// volume or an RBD image, and the version that guessed built
    /// `…/instances/<guest>/<volume>`: a path nothing ever writes, so every
    /// attach failed with `No such file or directory`.
    ///
    /// `limits` is what the attachment says this disk may take, already
    /// settled against its pool's ceiling by a controller — see
    /// [`velstra_cloud_model::throttle`]. Unlimited is the ordinary case and
    /// programs nothing.
    async fn open_volume(
        &self,
        instance: &str,
        volume: &str,
        at: &str,
        read_only: bool,
        limits: velstra_cloud_model::throttle::Limits,
    ) -> Result<String>;

    /// Give a volume that is open these limits. Asked for only where
    /// [`HostState::limits`] says that it has others.
    async fn limit_volume(
        &self,
        _instance: &str,
        volume: &str,
        _limits: velstra_cloud_model::throttle::Limits,
    ) -> Result<()> {
        Err(HostError::failed(format!(
            "this hypervisor sets the limits of {volume} only when it is attached"
        )))
    }

    async fn close_volume(&self, instance: &str, volume: &str) -> Result<()>;

    /// Finish backend cleanup after the guest device has disappeared. QEMU can
    /// remove the device asynchronously while its block node still holds the
    /// storage image open; other VMMs have no second cleanup step.
    async fn cleanup_detached_volume(&self, _instance: &str, _volume: &str) -> Result<()> {
        Ok(())
    }

    /// What this machine has. Reported, never assumed by a scheduler.
    async fn capacity(&self) -> Result<Capacity>;

    // ---- moving a guest in and out ---------------------------------------
    //
    // Four methods and no fifth: whether a receiver is listening and how much
    // has arrived are *observations*, and they are in `observe` with everything
    // else this machine can say about itself. A method that answered "is it
    // ready" separately would be a second source of truth about one machine,
    // and the two would disagree on the pass where it matters.

    /// Start listening for a guest being moved here, and return the URL the
    /// source must send to.
    ///
    /// The whole request is handed over because the receiving side of a
    /// migration is not an empty box: the guest resumes into devices that have
    /// to exist here — the taps by the names its configuration carries — and
    /// one of the two backends builds its full command line up front.
    ///
    /// Idempotent. A receiver already listening is success, and the URL it
    /// answers with is the one it is listening on, not the one that was wanted.
    ///
    /// `volumes` are those that were attached while the guest ran, for a backend that
    /// [`Self::receives_with_volumes`]. They are open on the source, so nothing may
    /// be written to them here before the guest has arrived.
    async fn prepare_receiver(
        &self,
        request: &VmRequest,
        volumes: &[Arriving],
        mode: MigrationMode,
    ) -> Result<String>;

    /// Give a volume of a receiver that waits its limits. They belong to the
    /// hypervisor and do not come with the guest.
    async fn limit_received(&self, _instance: &str, _volume: &str, _limits: Limits) -> Result<()> {
        Ok(())
    }

    /// Stop listening. Must never take down a VMM that is by now holding a
    /// guest — on both backends the receiver *becomes* the guest's VMM the
    /// moment the transfer lands, so "tear down the receiver" and "kill the
    /// guest that just arrived" are one command apart.
    ///
    /// So it ends one only on a positive sign that no guest is in it or on its
    /// way into it. Without one it is left alone, and that is an error.
    async fn tear_down_receiver(&self, instance: &str) -> Result<()>;

    /// Begin sending, and return once the transfer is under way — not once it
    /// has finished.
    ///
    /// A method that blocked until the last page was copied would hold this
    /// node's whole pass for as long as a large guest takes to move, which
    /// means no heartbeat, no other instance converging, nothing. Whether it
    /// finished is `observe`'s answer: the guest is gone from here.
    async fn send(&self, transfer: &Transfer) -> Result<()>;

    /// Abandon a transfer and keep the guest. Only ever safe under pre-copy,
    /// which is why the model refuses to call it under any other mode.
    ///
    /// Once the guest is stopped here for the switch this must do nothing. The
    /// destination may have everything by then and be running it, and a source
    /// that is cancelled resumes its own copy. Whoever asked finds out from
    /// `observe` which way it ended.
    async fn cancel_send(&self, instance: &str) -> Result<()>;

    /// This guest runs here and nobody moves it any more: what was noted about
    /// sending it away is over. If it fails from now on, it has failed here.
    fn has_stayed(&self, _instance: &str) {}
}

/// A port as the datapath currently has it.
///
/// The rules are part of the observation and not merely of the request, because
/// a decision that cannot see them cannot notice when they have gone stale —
/// and they go stale without anything about the port being touched, since a
/// group's membership is a property of the cell. A datapath that reported only
/// its taps would make "programmed" mean "present", and a guest that joined a
/// group would keep the allowances it had before it joined for ever.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgrammedPort {
    pub tap: String,
    pub rules: Vec<ResolvedRule>,
}

#[async_trait]
pub trait Datapath: Send + Sync + 'static {
    /// What this is, in one word, for the node's own status.
    ///
    /// It matters because the answers are not interchangeable and one of them
    /// is a dead end: a bare `tap` gives a guest a wire that leads nowhere,
    /// which is right on a node whose fabric carries the segment and wrong on
    /// one without. Until this was reported, nothing anywhere said which of the
    /// two a node was — and the symptom was a guest with an address that could
    /// reach nothing, on a cell whose seed had simply never mentioned a
    /// datapath.
    fn datapath_name(&self) -> &'static str;

    /// Port resource name to what the datapath has for it, for the ports
    /// programmed on this node right now.
    async fn observe(&self) -> Result<BTreeMap<String, ProgrammedPort>>;

    /// Whether two networks with one number are one segment here.
    ///
    /// Not so where segments are told apart by something else, and only a
    /// datapath that knows it does that says so.
    fn goes_by_number(&self) -> bool {
        true
    }

    /// Whether what the datapath has for `port` is what `want` asks for.
    ///
    /// The default compares [`ProgrammedPort::rules`] and is right for any
    /// datapath that can report the rules it holds in the same vocabulary they
    /// were given in.
    ///
    /// It exists as a method because one implementation cannot. The fabric
    /// keeps the rules, not this process — and it keeps them in *its* shape: a
    /// cloud rule carrying a port range becomes one fabric rule per port, so
    /// even a perfect inverse of that translation would not compare equal to
    /// the range it came from. Asking the datapath the question instead of
    /// asking it for its rules and comparing them here is the difference
    /// between a check it can answer and one it always fails.
    ///
    /// Always failing is not a harmless conservatism: a port that never agrees
    /// is a port that is re-programmed on every pass, and an instance whose
    /// start is gated on its ports being programmed never starts at all.
    fn agrees(&self, port: &str, have: &ProgrammedPort, want: &[ResolvedRule]) -> bool {
        let _ = port;
        have.rules == want
    }

    /// Whether a port programmed with no rules lets nothing in.
    ///
    /// It is what an empty list means — see [`Datapath::program`] — and not
    /// every datapath is one that filters. Asked before a port is made whose
    /// rules cannot be worked out at the moment: closed is a safe way to begin,
    /// and open is not.
    fn denies_by_default(&self) -> bool {
        true
    }

    /// Whether this datapath can keep a port shut, or why not. Asked for a port
    /// whose rules come to nothing.
    fn can_close(&self, port: &str) -> Result<()> {
        let _ = port;
        Ok(())
    }

    /// Program a port and return its tap device. Idempotent: the fabric takes a
    /// desired map, not a delta, so asking twice is asking once.
    ///
    /// `rules` is what the port's security groups came to, already resolved to
    /// prefixes — no group names, nothing this implementation would have to look
    /// up. It is passed separately from the spec rather than folded into it
    /// because it is not part of what anybody declared: it is a function of the
    /// groups *and* of which ports currently hold which addresses, recomputed
    /// every pass, so a member coming or going changes it without the port
    /// having been touched.
    ///
    /// An empty list is not "unrestricted": it is the platform's own default —
    /// ingress denied, egress allowed, replies allowed — with nothing added.
    ///
    /// `network` is the segment the port is on, and it is passed rather than
    /// looked up because `spec.network` is only its *name*. A datapath that has
    /// to put a frame on a wire needs the segment's identity **on** that wire —
    /// the VNI — and its MTU, and neither is derivable from a resource name. The
    /// fake and the tap-only datapath ignore it; the one that programs an
    /// overlay cannot.
    async fn program(
        &self,
        port: &str,
        spec: &PortSpec,
        network: &NetworkSpec,
        rules: &[ResolvedRule],
    ) -> Result<String>;

    /// Prepare the receiver's wire without taking the source's network identity.
    async fn prepare_incoming(
        &self,
        port: &str,
        spec: &PortSpec,
        network: &NetworkSpec,
        rules: &[ResolvedRule],
    ) -> Result<String> {
        self.program(port, spec, network, rules).await
    }

    /// The guest that uses this port has arrived here: what is left of
    /// [`Datapath::prepare_incoming`] until its traffic comes here too.
    ///
    /// Asked for the moment the guest runs, long before the cell has written
    /// down that it moved, and while the source still has its half. The port is
    /// *moved*, never made again, so it keeps its address, its rules and its
    /// ceiling. An error leaves it where it is.
    ///
    /// Only from `from`, the nodes the guest came from. A port that is on any
    /// other one is there for a reason this node does not know.
    ///
    /// Says whether the port is here now. If not, there is none on those nodes,
    /// and asking again changes nothing by itself.
    async fn take_over(
        &self,
        _port: &str,
        _spec: &PortSpec,
        _network: &NetworkSpec,
        _from: &[&str],
    ) -> Result<bool> {
        Ok(true)
    }

    async fn unprogram(&self, port: &str) -> Result<()>;

    /// The ports that have a wire on this node and are on another one, or on none, or
    /// are not open yet, as the last [`Datapath::observe`] saw it. That one does not name them: a
    /// guest here would need its port made first.
    ///
    /// A guest that arrives has one until it runs. What is left of a guest that
    /// was started elsewhere while this node was away is in the way of the next
    /// one with its address.
    fn left_over(&self) -> BTreeSet<String> {
        BTreeSet::new()
    }
}
