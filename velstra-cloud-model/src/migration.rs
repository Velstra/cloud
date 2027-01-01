//! Moving a running guest to another node, without it becoming a state.
//!
//! A migration is the hardest test of invariant 2, and the reason it gets its
//! own file. The obvious design is `InstanceState::Migrating` — and it is
//! exactly the bug this platform exists to remove: a controller dies mid-flight,
//! the instance stays `MIGRATING` forever, and somebody has to decide by hand
//! whether the guest is on the old node, the new one, or both.
//!
//! So there is no such state. A migration is a **resource**: an ask that one
//! instance should be running on a different node. Progress is computed from
//! current ownership and receiver observations. The destination records a
//! completion receipt after it owns a running guest; that historical fact keeps
//! retained requests inert when the guest is moved again.
//!
//! # Who writes what
//!
//! The destination acts first: both Cloud Hypervisor and QEMU require the
//! receiving side to be listening before the source may send. So the
//! **destination owns the migration's status** — it is the party with something
//! to report about it (the receiver's URL, whether it is listening). The source
//! reads that and reports what it always reports: the instance's own status,
//! which it owns until it lets go.
//!
//! That falls out of the ownership rule already in [`crate::access`]: the fact
//! wins while it exists, and the assignee may claim only when nobody holds it.
//! The instance is handed over in exactly one direction and at exactly one
//! moment — when the source lets go of it.
//!
//! What each side does and when, and why a guest never runs twice on the way,
//! is [`crate::handover`]. A cold move needs none of it: the source stops the
//! guest, lets go, and the destination starts it.

use serde::{Deserialize, Serialize};

use crate::{
    giving_up,
    handover::{self, ReceiverState, TransferState},
    meta::{Condition, ConditionStatus},
    resources::{Assigned, DesiredState, Instance, InstanceState, Node, Observed, Resource},
};

/// How the guest should be moved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MigrationMode {
    /// Pre-copy: memory is transferred while the guest runs, and it pauses only
    /// for the last dirty pages. The default in both VMMs, and the only mode
    /// where a failure is free — the source still has the guest.
    #[default]
    Live,
    /// Post-copy: the destination resumes first and faults pages in on demand.
    /// Lower total downtime, but a failure mid-flight loses the guest, because
    /// neither side has all of its memory. Never a default.
    PostCopy,
    /// Stop, move, start. Honest about the outage, and the only option for a
    /// guest whose devices cannot be migrated.
    Reboot,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MigrationSpec {
    pub instance: String,
    /// Where it is now. Recorded at create so a migration is legible after the
    /// fact, and so the source can find its own work with one field.
    pub from_node: String,
    /// Where it should be. This is the assignment: the destination's agent
    /// watches for its own name here.
    pub to_node: String,
    pub mode: MigrationMode,
    /// The pause the guest may take at the end, in milliseconds. Both VMMs
    /// default to 300; a busier guest needs a larger budget or it never
    /// converges.
    pub downtime_ms: u32,
    /// Give up after this long. A migration that cannot converge is a migration
    /// that will run until somebody notices.
    pub timeout_s: u32,
    /// Parallel streams for the transfer. One is the default and the only value
    /// a local socket accepts.
    pub connections: u8,
}

impl Default for MigrationSpec {
    fn default() -> Self {
        Self {
            instance: String::new(),
            from_node: String::new(),
            to_node: String::new(),
            mode: MigrationMode::Live,
            downtime_ms: 300,
            timeout_s: 3600,
            connections: 1,
        }
    }
}

impl Assigned for MigrationSpec {
    fn assigned_owner(&self) -> Option<&str> {
        // The destination, because it is the party that must act first and
        // therefore the party with something to report.
        Some(self.to_node.as_str())
    }
}

/// What a migration was when its destination took it up.
///
/// Written once, in the write that takes it up, and before anything is done
/// because of it. A receiver's state is a statement about this guest and these
/// two nodes; read with another node in `spec.to_node`, "it runs here" would
/// have the source give its guest to a node that never had it. So everybody
/// goes by this, and what the spec has become since does not count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakenUp {
    pub instance: String,
    pub from_node: String,
    pub to_node: String,
    pub mode: MigrationMode,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MigrationStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// The destination agent, once it has claimed this object.
    pub node: Option<String>,
    /// What it claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_up: Option<TakenUp>,
    /// Where the source should send: `unix:/path` on one machine,
    /// `tcp:host:port` between two. Written by the destination, because only it
    /// knows what it managed to bind.
    pub receiver_url: Option<String>,
    /// The receiver is listening *now*. Not "was started" — a receiver whose
    /// process died must stop being ready, or the source sends into nothing.
    pub receiver_ready: bool,
    /// What the source last reported having transferred, for an operator
    /// watching a large guest move. Progress, never a state.
    pub transferred_mib: u64,
    /// What the destination has of the guest. See [`crate::handover`].
    #[serde(default, skip_serializing_if = "ReceiverState::is_unreported")]
    pub receiver_state: ReceiverState,
    /// Receipt recorded by the destination after it owns a running guest.
    /// Retained requests must not move the guest again after a later migration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<crate::meta::Timestamp>,
    /// The volumes its receiver has, by name, and what each is plugged in as. Asked
    /// of the receiver. `None` when there is none, when the volumes come with the
    /// guest by themselves, and from an agent that does not know this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiver_volumes: Option<std::collections::BTreeMap<String, ReceiverVolume>>,
}

/// A volume that a receiver was started with. See [`crate::carried`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiverVolume {
    /// The uid of the attachment it was opened for. Another one of the same name
    /// can be about another file.
    pub attachment: String,
    pub device_options: std::collections::BTreeMap<String, String>,
}

impl Observed for MigrationStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        self.node.as_deref()
    }
}

pub type Migration = Resource<MigrationSpec, MigrationStatus>;

/// What this migration is about: as it was taken up, or as it is asked for as
/// long as nobody has. See [`TakenUp`].
impl Migration {
    /// The guest that is moved.
    pub fn guest(&self) -> &str {
        self.status
            .taken_up
            .as_ref()
            .map_or(&self.spec.instance, |t| &t.instance)
    }

    /// The node it is moved from.
    pub fn source(&self) -> &str {
        self.status
            .taken_up
            .as_ref()
            .map_or(&self.spec.from_node, |t| &t.from_node)
    }

    /// The node it is moved to. One that has claimed the migration without a
    /// record, as an older agent does, is that node as well.
    pub fn destination(&self) -> &str {
        match (&self.status.taken_up, &self.status.node) {
            (Some(taken_up), _) => &taken_up.to_node,
            (None, Some(node)) => node,
            (None, None) => &self.spec.to_node,
        }
    }

    pub fn mode(&self) -> MigrationMode {
        self.status
            .taken_up
            .as_ref()
            .map_or(self.spec.mode, |t| t.mode)
    }

    /// The record for the node that takes this migration up now.
    pub fn as_taken_up(&self) -> TakenUp {
        TakenUp {
            instance: self.spec.instance.clone(),
            from_node: self.spec.from_node.clone(),
            to_node: self.spec.to_node.clone(),
            mode: self.spec.mode,
        }
    }

    /// Whether the spec was changed after it had been taken up.
    pub fn was_edited(&self) -> bool {
        let taken_up = self.status.taken_up.as_ref();
        taken_up.is_some_and(|t| *t != self.as_taken_up())
    }
}

/// Why a migration cannot be started. Answered before anything moves, because
/// every one of these is knowable in advance — and finding out half way through
/// a transfer is how an operator loses a guest to a preventable mismatch.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("it is already on {node}")]
    AlreadyThere { node: String },
    #[error("it is not running: {state:?}")]
    NotRunning { state: InstanceState },
    /// The source would have to stay until the last page has been fetched, and
    /// that has not been tested with a real hypervisor yet. A guest that loses
    /// its source too early is lost.
    #[error(
        "post-copy migration is not available; use Live, or Reboot for a guest that writes faster than it can be copied"
    )]
    PostCopyNotAvailable,
    #[error("it is not on {claimed}, it is on {actual}")]
    NotFromThere { claimed: String, actual: String },
    #[error("{node} is not accepting work")]
    DestinationDraining { node: String },
    #[error("{node} takes over no guest: its hypervisor is not one it starts guests with")]
    DestinationStartsNoGuests { node: String },
    /// Only for a destination nobody named: see [`out_of_service`].
    #[error("{node} is out of service for another {minutes_left} minutes: {note}")]
    DestinationInMaintenance {
        node: String,
        minutes_left: u64,
        note: String,
    },
    /// The same.
    #[error("{node} is not ready")]
    DestinationNotReady { node: String },
    /// The same.
    #[error("{node} has not reported for {quiet_s} seconds")]
    DestinationUnreachable { node: String, quiet_s: u64 },
    /// The node there would not start it. See [`crate::filtering`].
    #[error("{node} takes no such guest: {why}")]
    DestinationCannotFilter {
        node: String,
        why: crate::filtering::CannotFilter,
    },
    #[error("{node} has {free} free, it needs {want}")]
    DestinationTooSmall {
        node: String,
        free: String,
        want: String,
    },
    /// Both VMMs deserialise device state written by the other side, and both
    /// document a version window. Outside it the transfer fails after the
    /// memory has been copied, which is the most expensive moment to fail.
    #[error(
        "{from_node} runs {from_version} and {to_node} runs {to_version}; migrate through an intermediate version"
    )]
    VersionsTooFarApart {
        from_node: String,
        from_version: String,
        to_node: String,
        to_version: String,
    },
    /// A local root disk needs either shared storage or a configured cold-copy
    /// peer. Live migration alone transports memory, not the local disk.
    #[error(
        "{node} keeps guest root disks on its own filesystem. Configure a disk-transfer peer and use Reboot mode, boot from shared storage, or mount a shared state directory on both nodes and enable `--shared-state`."
    )]
    RootDiskIsNotShared { node: String },
    /// Both say that they share it, and it is not the same one.
    #[error(
        "{to} does not reach the guest's root disk: it has not reported the same state directory as {from}. See that the shared storage is mounted on both, and that both run this version of the agent."
    )]
    RootDiskOutOfReach { from: String, to: String },
    /// The destination cannot present the CPU this guest is already running
    /// with. Refused here rather than discovered later: an instruction the
    /// guest can no longer execute does not fail at the move, it faults inside
    /// the guest at some unrelated moment afterwards, which is the hardest
    /// possible way to learn about it.
    ///
    /// Carries the mismatch rather than a sentence so the console can act on
    /// which kind it is: a shortfall of flags invites a baseline, and a VMM
    /// that cannot mask means no configuration will ever help.
    #[error("{node} cannot give this guest the cpu it is running with: {why}")]
    DestinationCpuIncompatible {
        node: String,
        why: crate::cpu::CpuMismatch,
    },
    /// The guest holds a passed-through PCI device.
    ///
    /// Not a limitation to work around: a device's state lives in hardware
    /// that nobody can serialise, so there is nothing to send. Refused at the
    /// door with the devices named, rather than discovered when the receiver
    /// cannot be built — by which point the operator has watched a transfer
    /// start.
    ///
    /// `Reboot` mode is the honest alternative and the message says so: stop,
    /// move, start, and the guest gets the destination's devices.
    #[error(
        "it holds {devices} — a device's state is in hardware and cannot be transferred; \
         move it with mode Reboot, which stops the guest and gives it the destination's devices"
    )]
    HoldsDevices { devices: String },
    /// The guest has never reported what CPU it was given, so nothing can show
    /// the destination is able to reproduce it.
    ///
    /// A separate refusal from the one above, and not an oversight: "we know
    /// this will break" and "we cannot know" call for different actions, and
    /// the second one is fixed by restarting the guest under an agent new
    /// enough to report, not by finding another node.
    #[error("this guest has not reported its cpu, so {node} cannot be shown to match it")]
    GuestCpuUnknown { node: String },
    /// Its hypervisor cannot take the running guest over. Only for a transfer:
    /// `Reboot` starts the guest anew.
    #[error("{node} cannot receive this guest: {why}")]
    HypervisorCannotReceive {
        node: String,
        why: crate::hypervisor::HypervisorMismatch,
    },
    /// One of its volumes is in a pool that the destination does not reach.
    #[error("{why}")]
    VolumeOutOfReach { node: String, why: String },
    /// The destination is its guests' first hop, and a guest there is already
    /// on a different subnet whose range overlaps this guest's `range`.
    ///
    /// The same rule placement applies, and for the same reason: the agent
    /// there keeps the segment it already has and gives this guest's port
    /// none, so the move would land a guest with no network at all.
    #[error(
        "{node} is its guests' first hop and already carries a network overlapping {range} ({subnet})"
    )]
    SubnetOverlapsOnNode {
        node: String,
        subnet: String,
        range: String,
    },
    #[error(
        "{node} is its guests' first hop and uses a network overlapping {range} itself ({subnet})"
    )]
    SubnetOverlapsNodeNetwork {
        node: String,
        subnet: String,
        range: String,
    },
}

/// Whether both have found the same directory for their guests' disks. One that has
/// not said which it is, as one whose storage does not answer, shares none.
fn shares_a_state_directory(one: &Node, other: &Node) -> bool {
    let id = &one.status.shared_state_id;
    !id.is_empty() && *id == other.status.shared_state_id
}

/// Whether this guest may be moved there, and if not, the sentence that says
/// why.
///
/// Deliberately a pure function of what has already been reported: capacity from
/// the destination's own report, the storage both reach from the two reports,
/// versions from the two agents. Nothing here asks a node a question, so it can be
/// answered at the moment somebody clicks, not after the transfer starts.
pub fn may_migrate(
    instance: &Instance,
    from: &Node,
    to: &Node,
    // How the guest is to be moved. Only `Reboot` can carry a guest that holds
    // hardware, because only `Reboot` does not have to transfer device state.
    mode: MigrationMode,
    // The ranges this guest brings and the ranges each node already holds.
    // See [`crate::reconcile::Footprint`].
    footprint: &crate::reconcile::Footprint,
) -> Result<(), Refusal> {
    let from_id = from.meta.name.id();
    let to_id = to.meta.name.id();

    if mode == MigrationMode::PostCopy {
        return Err(Refusal::PostCopyNotAvailable);
    }
    if from_id == to_id {
        return Err(Refusal::AlreadyThere {
            node: to_id.to_string(),
        });
    }
    match instance.status.node.as_deref() {
        Some(actual) if actual != from_id => {
            return Err(Refusal::NotFromThere {
                claimed: from_id.to_string(),
                actual: actual.to_string(),
            });
        }
        _ => {}
    }
    // A guest that is down has no memory to transfer. A cold move needs none: it is how
    // a guest leaves a machine that cannot start it.
    if mode != MigrationMode::Reboot && instance.status.state != InstanceState::Running {
        return Err(Refusal::NotRunning {
            state: instance.status.state,
        });
    }
    if !to.spec.runs_guests() || !to.spec.schedulable {
        return Err(Refusal::DestinationDraining {
            node: to_id.to_string(),
        });
    }
    if to.status.starts_no_guests() {
        return Err(Refusal::DestinationStartsNoGuests {
            node: to_id.to_string(),
        });
    }
    if let Some(why) = crate::filtering::cannot_take(to, footprint.has_rules) {
        return Err(Refusal::DestinationCannotFilter {
            node: to_id.to_string(),
            why,
        });
    }
    if let Some(range) = footprint.clash_on(to) {
        return Err(Refusal::SubnetOverlapsOnNode {
            node: to_id.to_string(),
            subnet: range.subnet.clone(),
            range: range.cidr.range(),
        });
    }
    if let Some(range) = footprint.on_a_network_of(to) {
        return Err(Refusal::SubnetOverlapsNodeNetwork {
            node: to_id.to_string(),
            subnet: range.subnet.clone(),
            range: range.cidr.range(),
        });
    }

    // Before anything about memory or CPUs, because it is the one refusal that
    // applies to every guest whose root disk is a file on its own machine. A
    // move transfers memory and not disks; so unless that directory is storage
    // both machines reach, the guest is where its disk is and that is the end
    // of it.
    //
    // Both ends, and the order of the checks says which is which: a destination
    // that cannot read the disk is the one that fails, but a source that keeps
    // its disks privately is the reason there is nothing to read.
    //
    // That a node is told so is not enough. What decides is that both have found
    // the same directory, which a node without the mount has not.
    //
    // The image is not asked about. It is what a root disk is made of, and the disk
    // is made: the guest takes it along, or it is where both reach it.
    //
    // A guest that boots from a **volume** is exempt, and that is the whole
    // point of booting from one: its root disk is not in either agent's state
    // directory, it is in a pool, and whether the destination can open it is a
    // question about the pool rather than about the filesystem underneath the
    // agent. A pool naming a machine can only be opened on that machine, and
    // that is asked below, of every volume. Repeating it in terms of
    // `shared_state` would refuse exactly the arrangement this exists to allow.
    if let Some(node) = giving_up::node_that_keeps_the_disk(instance, mode, from, to) {
        let node = node.to_string();
        return Err(Refusal::RootDiskIsNotShared { node });
    }
    let is_on_shared_storage = instance.spec.boot_volume.is_empty() && from.status.shared_state;
    if is_on_shared_storage && !shares_a_state_directory(from, to) {
        return Err(Refusal::RootDiskOutOfReach {
            from: from_id.to_string(),
            to: to_id.to_string(),
        });
    }

    for tied in &footprint.tied {
        if let Err(why) = tied.only_on.may_be_opened_on(&tied.volume, to_id) {
            return Err(Refusal::VolumeOutOfReach {
                node: to_id.to_string(),
                why,
            });
        }
    }

    let free = free_memory_mib(to);
    if free < instance.spec.memory_mib {
        return Err(Refusal::DestinationTooSmall {
            node: to_id.to_string(),
            free: format!("{free} MiB"),
            want: format!("{} MiB", instance.spec.memory_mib),
        });
    }
    // Passed-through hardware, before the CPU: a guest holding a device
    // cannot move at all, so the finer question of whether the destination's
    // processor matches is not the one to answer first.
    if !instance.status.devices.is_empty() && mode != MigrationMode::Reboot {
        return Err(Refusal::HoldsDevices {
            devices: instance.status.devices.join(", "),
        });
    }
    // The CPU, last of the cheap checks and before anything is started: this
    // is the mismatch that survives a successful transfer and shows up as a
    // fault inside the guest later, so it is the one worth being strictest
    // about.
    //
    // **Only for a transfer.** A live move carries the guest's memory across
    // while it runs, and the processor it was told about at boot goes with it:
    // an instruction it has already seen advertised has to keep working, and a
    // destination that cannot present the same thing is a guest that faults at
    // some unrelated moment weeks later. `Reboot` has none of that. It stops the
    // guest, starts it on the destination, and the guest reads the CPUID it is
    // given there like any freshly booted machine — the same argument the device
    // check above already makes, and the same one `HoldsDevices` sends people to
    // `Reboot` for.
    //
    // Which makes cold migration the answer for a mixed fleet: two machines with
    // different processors can hand guests back and forth as long as somebody is
    // willing to pay for a restart. Refusing that was refusing the one thing
    // that works everywhere.
    if mode == MigrationMode::Reboot {
        return Ok(());
    }
    match &instance.status.cpu {
        Some(guest_cpu) => {
            if let Err(why) =
                crate::cpu::may_run_on(guest_cpu, &to.status.cpu.clone().unwrap_or_default())
            {
                return Err(Refusal::DestinationCpuIncompatible {
                    node: to_id.to_string(),
                    why,
                });
            }
        }
        // Nothing recorded — a guest started before its agent could report.
        //
        // Refusing outright would strand every such guest until it is
        // restarted, and restarting is the very thing migration exists to
        // avoid. There is one case where the move is provably safe without
        // knowing what the guest sees: when the two hosts are
        // indistinguishable. Whatever the source presented out of that
        // machine, the destination can present the same. Anything else is
        // a guess, and this is not a place to guess.
        None => {
            let from_cpu = from.status.cpu.clone().unwrap_or_default();
            let to_cpu = to.status.cpu.clone().unwrap_or_default();
            if from_cpu.arch.is_empty() || !from_cpu.indistinguishable(&to_cpu) {
                return Err(Refusal::GuestCpuUnknown {
                    node: to_id.to_string(),
                });
            }
        }
    }
    if let Err(why) = crate::hypervisor::may_receive(instance.status.hypervisor.as_ref(), from, to)
    {
        return Err(Refusal::HypervisorCannotReceive {
            node: to_id.to_string(),
            why,
        });
    }
    if !versions_compatible(&from.status.agent_version, &to.status.agent_version) {
        return Err(Refusal::VersionsTooFarApart {
            from_node: from_id.to_string(),
            from_version: from.status.agent_version.clone(),
            to_node: to_id.to_string(),
            to_version: to.status.agent_version.clone(),
        });
    }
    Ok(())
}

/// One guest a node is trying to hand over, and where it may go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handover {
    pub instance: String,
    /// The destination, chosen from the ones that said yes.
    pub to_node: String,
}

/// Why a guest could not be handed over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stranded {
    pub instance: String,
    /// Every node's verdict, so the reason is a hardware or capacity fact
    /// rather than "no host found".
    pub refusals: Vec<(String, Refusal)>,
}

/// Why this node is not one to choose for somebody else's guest right now, whatever
/// it has room for: the rules placement goes by, for a move nobody named a
/// destination for.
///
/// Not part of [`may_migrate`]. An operator who names a machine may want a guest on
/// one that is in maintenance.
pub fn out_of_service(
    node: &Node,
    closed: &[crate::maintenance::Closed],
    now: crate::meta::Timestamp,
) -> Option<Refusal> {
    let id = node.meta.name.id();
    let to = id.to_string();
    // One that is being emptied itself would hand the guest on.
    if node.spec.evacuate {
        return Some(Refusal::DestinationDraining { node: to });
    }
    if let Some(window) = closed.iter().find(|c| c.node == id) {
        return Some(Refusal::DestinationInMaintenance {
            node: to,
            minutes_left: window.minutes_left,
            note: window.note.clone(),
        });
    }
    let ready = crate::meta::condition(&node.status.conditions, "Ready")
        .is_some_and(|c| c.status == crate::meta::ConditionStatus::True);
    if !ready {
        return Some(Refusal::DestinationNotReady { node: to });
    }
    // The last thing a machine said before it stopped is that it is ready.
    let quiet_ms = node.status.last_heartbeat.age(now).as_millis() as u64;
    (quiet_ms > crate::reconcile::NODE_SILENT_AFTER_MS).then_some(Refusal::DestinationUnreachable {
        node: to,
        quiet_s: quiet_ms / 1000,
    })
}

/// Which guests on this node can be moved off it, and where each should go.
///
/// Pure, and deliberately does not create anything: the caller turns each
/// [`Handover`] into a `Migration` object, and a guest that already has one in
/// flight is not offered again.
///
/// **The emptiest destination wins**, by free memory. Not round-robin and not
/// first-fit: an evacuation moves several guests at once, and first-fit puts
/// them all on the same machine — which is how emptying one node fills
/// another.
///
/// What one guest is given is gone for the next, room and range, and the largest is
/// given its place first: the small ones fit around it. The room the nodes start with is the
/// caller's to say, with [`crate::room::with_promises`].
///
/// A guest that cannot move is *not* an error. Some never can — one holding a
/// passed-through device is bound to that machine — and a node that refused to
/// drain the rest because of it would be worse than one that moves what it can
/// and says what is left.
pub fn evacuate(
    from: &Node,
    guests: &[&Instance],
    others: &[&Node],
    already_moving: &[String],
    // Each guest's ranges against what every node already holds. See
    // [`crate::reconcile::Footprint`].
    footprint_of: &dyn Fn(&Instance) -> crate::reconcile::Footprint,
    // See [`out_of_service`].
    out: &dyn Fn(&Instance, &Node) -> Option<Refusal>,
) -> (Vec<Handover>, Vec<Stranded>) {
    let mut going = Vec::new();
    let mut stuck = Vec::new();
    let mut others: Vec<Node> = others.iter().map(|node| (*node).clone()).collect();
    let mut given: Vec<(String, crate::reconcile::Range)> = Vec::new();
    let mut guests = guests.to_vec();
    guests.sort_by_key(|guest| std::cmp::Reverse(guest.spec.memory_mib));

    for guest in guests {
        let name = guest.meta.name.to_string();
        // One migration per guest. A second would be two transfers of one
        // machine, and the loser of that race is a guest nobody can account
        // for.
        if already_moving.iter().any(|m| m == &name) {
            continue;
        }
        let mut footprint = footprint_of(guest);
        footprint.held.extend(given.iter().cloned());

        let mut refusals = Vec::new();
        let mut best: Option<(usize, u64)> = None;
        for (at, to) in others.iter().enumerate() {
            let verdict = match out(guest, to) {
                Some(why) => Err(why),
                None => may_migrate(guest, from, to, MigrationMode::Live, &footprint),
            };
            match verdict {
                Err(why) => refusals.push((to.meta.name.id().to_string(), why)),
                Ok(()) => {
                    let free = free_memory_mib(to);
                    if best.is_none_or(|(_, most)| free > most) {
                        best = Some((at, free));
                    }
                }
            }
        }
        match best {
            Some((at, _)) => {
                crate::room::promise(&mut others[at], guest);
                let to_node = others[at].meta.name.id().to_string();
                let brought = footprint.wants.into_iter();
                given.extend(brought.map(|range| (to_node.clone(), range)));
                going.push(Handover {
                    instance: name,
                    to_node,
                });
            }
            None => stuck.push(Stranded {
                instance: name,
                refusals,
            }),
        }
    }
    going.sort_by(|a, b| a.instance.cmp(&b.instance));
    stuck.sort_by(|a, b| a.instance.cmp(&b.instance));
    (going, stuck)
}

fn free_memory_mib(node: &Node) -> u64 {
    node.status
        .capacity
        .memory_mib
        .saturating_sub(node.status.allocated.memory_mib)
}

/// One major version apart at most, which is the window both VMMs document for
/// their migration protocol. An unparseable version is treated as compatible:
/// refusing a migration because a version string was not what we expected is a
/// worse failure than letting the VMM refuse it itself, with its own message.
fn versions_compatible(from: &str, to: &str) -> bool {
    let major = |v: &str| -> Option<u32> {
        v.trim_start_matches(|c: char| !c.is_ascii_digit())
            .split(['.', '-', '+'])
            .next()?
            .parse()
            .ok()
    };
    match (major(from), major(to)) {
        (Some(a), Some(b)) => a.abs_diff(b) <= 1,
        _ => true,
    }
}

/// Whether the move has happened — **computed**, like an operation's `done`.
///
/// The instance running on the destination is the whole definition. There is no
/// stored flag that could say otherwise, so a migration cannot report success
/// for a guest that is not there, nor keep saying "in progress" about one that
/// arrived.
///
/// A guest that is wanted stopped arrives stopped, which only a cold move can do.
pub fn arrived(migration: &Migration, instance: &Instance) -> bool {
    let is_as_wanted = match instance.status.state {
        InstanceState::Running => true,
        InstanceState::Stopped => {
            !handover::is_transfer(migration)
                && instance.spec.desired_state == DesiredState::Stopped
        }
        _ => false,
    };
    is_as_wanted && instance.status.node.as_deref() == Some(migration.destination())
}

/// On a live migration, from the destination: the guest arrived, ended there
/// before it was handed over, and was started from its disk.
pub const RESTARTED_CONDITION: &str = "Restarted";

/// A live migration is expected to keep the guest running. When it did not, a
/// completed one has to say so.
fn restarted(migration: &Migration) -> &'static str {
    if crate::meta::condition(&migration.status.conditions, RESTARTED_CONDITION)
        .is_some_and(|c| c.status == ConditionStatus::True)
    {
        ", but the guest ended after it had arrived and was started again from its disk"
    } else {
        ""
    }
}

/// What a migration says about itself: see [`progress`]. One whose spec was
/// changed after it had been taken up says that as well, because the spec is
/// what everybody reads.
pub fn migration_condition(
    migration: &Migration,
    instance: Option<&Instance>,
    age_s: u64,
) -> Condition {
    let mut condition = progress(migration, instance, age_s);
    if migration.was_edited() {
        condition.message = format!(
            "{}. This migration was changed after it had begun, and goes on as it was: {} from \
             {} to {}",
            condition.message,
            migration.guest(),
            migration.source(),
            migration.destination(),
        );
    }
    condition
}

/// What the source says keeps the guest there.
fn held_at_the_source<'a>(migration: &Migration, instance: &'a Instance) -> Option<&'a str> {
    let conditions = &instance.status.conditions;
    let is_there = instance.status.node.as_deref() == Some(migration.source());
    conditions
        .iter()
        .find(|c| is_there && c.kind == "HostActions" && c.status == ConditionStatus::False)
        .map(|c| c.message.as_str())
}

/// What the destination says it could not do.
fn failed_at_the_destination(migration: &Migration) -> Option<&str> {
    let conditions = &migration.status.conditions;
    conditions
        .iter()
        .find(|c| c.kind == "HostActions" && c.status == ConditionStatus::False)
        .map(|c| c.message.as_str())
}

/// What the destination says of a filter that is not confirmed there.
fn filter_awaited(migration: &Migration) -> Option<&Condition> {
    let said = crate::meta::condition(
        &migration.status.conditions,
        handover::PORTS_FILTERED_CONDITION,
    );
    said.filter(|c| handover::is_transfer(migration) && c.status != ConditionStatus::True)
}

/// The end of a move whose destination waited long enough for such a filter.
fn ended_by_a_filter(migration: &Migration, instance: &Instance) -> Option<Condition> {
    let ended = filter_awaited(migration).filter(|c| c.status == ConditionStatus::False)?;
    let where_it_is = match instance.status.node.as_deref() {
        Some(node) if node == migration.source() => format!("the guest stays on {node}"),
        Some(node) => format!("the guest is on {node}"),
        None => "the guest is on neither node".to_string(),
    };
    let message = format!(
        "{} within {} s; {where_it_is}. Once that agent answers, delete this migration \
         and create it again",
        ended.message,
        handover::FILTER_CONFIRMED_WITHIN_MS / 1000,
    );
    let at = migration.meta.generation;
    Some(Condition {
        last_transition: ended.last_transition,
        ..Condition::new("Moved", ended.status, &ended.reason, &message, at)
    })
}

/// Current progress until the destination records its completion receipt.
/// Completion is a historical fact: a later move or deletion of the instance
/// does not reopen this request. Only the destination writes that receipt.
fn progress(migration: &Migration, instance: Option<&Instance>, age_s: u64) -> Condition {
    let at = migration.meta.generation;
    if migration.status.completed_at.is_some() {
        return Condition::new(
            "Moved",
            ConditionStatus::True,
            "Completed",
            &format!(
                "migration to {} completed{}",
                migration.destination(),
                restarted(migration)
            ),
            at,
        );
    }
    let Some(instance) = instance else {
        return Condition::new(
            "Moved",
            ConditionStatus::False,
            "NoSuchInstance",
            "the instance this migration names does not exist",
            at,
        );
    };
    if arrived(migration, instance) {
        return Condition::new(
            "Moved",
            ConditionStatus::True,
            "Arrived",
            &match instance.status.state {
                InstanceState::Running => format!(
                    "running on {}{}",
                    migration.destination(),
                    restarted(migration)
                ),
                _ => format!("on {}, and stopped", migration.destination()),
            },
            at,
        );
    }
    if handover::is_transfer(migration)
        && let Some((status, reason, message)) = handover_condition(migration, instance)
    {
        return Condition::new("Moved", status, reason, &message, at);
    }
    if !handover::is_transfer(migration) && handover::destination_is_out(migration) {
        return Condition::new(
            "Moved",
            ConditionStatus::False,
            "NotMoved",
            &format!(
                "{} was fenced before the move had ended; the guest is not moved there any more",
                migration.destination()
            ),
            at,
        );
    }
    if let Some(ended) = ended_by_a_filter(migration, instance) {
        return ended;
    }
    let from = Some(migration.source());
    if giving_up::given_up_at(migration).is_some() {
        let (reason, why) = giving_up::reason(migration);
        return Condition::new("Moved", ConditionStatus::False, reason, &why, at);
    }
    if !handover::is_transfer(migration)
        && migration.meta.is_deleting()
        && instance.spec.node.as_deref() == from
    {
        return Condition::new(
            "Moved",
            ConditionStatus::Unknown,
            "Cancelling",
            &format!(
                "the guest stays on {}; waiting for {} to say that no copy of its disk is left \
                 there",
                migration.source(),
                migration.destination()
            ),
            at,
        );
    }
    // Checked after arrival, never before: a guest that landed on second 3601
    // landed. Only a migration that is still not there has run out of time.
    // Checked before a destination error: a persistent failure must not leave
    // this request in an in-progress state indefinitely after its deadline.
    if age_s > u64::from(migration.spec.timeout_s) {
        let where_it_is = instance
            .status
            .node
            .as_deref()
            .unwrap_or("neither node — the handover was interrupted");
        // What a node says holds it is still what there is to do.
        let why = match is_destination_too_old(migration) {
            true => format!(". {}", too_old(migration)),
            false => held_at_the_source(migration, instance)
                .or_else(|| failed_at_the_destination(migration))
                .map(|why| format!(". {why}"))
                .unwrap_or_default(),
        };
        return Condition::new(
            "Moved",
            ConditionStatus::False,
            "Timeout",
            &format!(
                "gave up after {}s; the guest is on {where_it_is}{why}",
                migration.spec.timeout_s
            ),
            at,
        );
    }
    if let Some(waiting) = filter_awaited(migration) {
        let message = format!("{}; the guest runs on meanwhile", waiting.message);
        return Condition {
            last_transition: waiting.last_transition,
            ..Condition::new("Moved", waiting.status, &waiting.reason, &message, at)
        };
    }
    if let Some(why) = failed_at_the_destination(migration) {
        return Condition::new(
            "Moved",
            ConditionStatus::Unknown,
            "DestinationError",
            why,
            at,
        );
    }
    if let Some(why) = held_at_the_source(migration, instance) {
        return Condition::new("Moved", ConditionStatus::Unknown, "SourceError", why, at);
    }
    if migration.mode() == MigrationMode::Reboot {
        if let Some(copy) = instance
            .status
            .conditions
            .iter()
            .find(|condition| condition.reason == "CopyingDisk")
        {
            return Condition::new(
                "Moved",
                ConditionStatus::Unknown,
                "CopyingDisk",
                &copy.message,
                at,
            );
        }
        let (reason, message) = match instance.status.node.as_deref() {
            _ if handover::waits_for_the_destination(migration, instance) => (
                "WaitingForDestination",
                format!(
                    "the guest was taken from {to} when that node was fenced; it is stopped on {} \
                     once {to} has said that nothing of it is left there",
                    migration.source(),
                    to = migration.destination(),
                ),
            ),
            Some(node) if node == migration.source() && !handover::is_accepted(migration) => (
                "AskingDestination",
                format!(
                    "{} has not said yet whether it can start the guest; it stays on {node}",
                    migration.destination()
                ),
            ),
            Some(node) if node == migration.source() => (
                "StoppingSource",
                format!("stopping on {} before the handover", migration.source()),
            ),
            Some(node) if node == migration.destination() => (
                "StartingDestination",
                format!("starting on {}", migration.destination()),
            ),
            None if instance.spec.node.as_deref() == Some(migration.destination()) => (
                "StartingDestination",
                format!(
                    "{} has claimed the guest and is starting it",
                    migration.destination()
                ),
            ),
            _ => (
                "HandingOver",
                format!(
                    "{} has stopped the guest; waiting for {} to claim it",
                    migration.source(),
                    migration.destination()
                ),
            ),
        };
        return Condition::new("Moved", ConditionStatus::Unknown, reason, &message, at);
    }
    if instance.status.node.is_none() {
        return Condition::new(
            "Moved",
            ConditionStatus::Unknown,
            "HandingOver",
            "the source has let go and the destination has not claimed it yet",
            at,
        );
    }
    if instance.status.node.as_deref() == Some(migration.destination()) {
        return Condition::new(
            "Moved",
            ConditionStatus::Unknown,
            "StartingDestination",
            &format!(
                "{} has claimed the guest and is starting it",
                migration.destination()
            ),
            at,
        );
    }
    if handover::is_transfer(migration)
        && migration.status.receiver_state == ReceiverState::Waiting
        && handover::is_marked_at_the_destination(migration, instance)
    {
        return Condition::new(
            "Moved",
            ConditionStatus::Unknown,
            "WaitingForController",
            &format!(
                "the guest was taken from {} when that node was fenced; nothing is sent there \
                 before a controller has removed that mark from the guest",
                migration.destination()
            ),
            at,
        );
    }
    let listening = migration.status.receiver_ready
        || migration.status.receiver_state == ReceiverState::Receiving;
    if !listening {
        return Condition::new(
            "Moved",
            ConditionStatus::Unknown,
            "PreparingReceiver",
            &format!("{} is not listening yet", migration.destination()),
            at,
        );
    }
    if is_destination_too_old(migration) {
        return Condition::new(
            "Moved",
            ConditionStatus::Unknown,
            "DestinationTooOld",
            &too_old(migration),
            at,
        );
    }
    Condition::new(
        "Moved",
        ConditionStatus::Unknown,
        "Transferring",
        &format!(
            "{} MiB copied to {}",
            migration.status.transferred_mib,
            migration.destination()
        ),
        at,
    )
}

/// It listens, and does not say what becomes of a guest that arrives. Nothing is
/// sent to such a node. An older source does send, and then something arrives.
fn is_destination_too_old(migration: &Migration) -> bool {
    handover::is_transfer(migration)
        && migration.status.receiver_ready
        && migration.status.receiver_state.is_unreported()
        && migration.status.transferred_mib == 0
}

fn too_old(migration: &Migration) -> String {
    let to = migration.destination();
    format!(
        "Nothing is sent to {to}: its agent does not say what becomes of a guest that arrives. \
         Upgrade the agent on {to}, then delete this migration and create it again"
    )
}

/// What a live migration says about where the guest is, when that is more than
/// "it is being copied". `None` leaves it to the ordinary progress.
///
/// These come before the clock and before errors, because each of them names a
/// node somebody may have to look at, and none of them ends by waiting longer.
fn handover_condition(
    migration: &Migration,
    instance: &Instance,
) -> Option<(ConditionStatus, &'static str, String)> {
    let from = migration.source();
    let to = migration.destination();
    if instance.status.node.as_deref() != Some(from) {
        return cancelling(migration, instance);
    }
    let said = handover::said_by_source(migration, instance).map(|t| t.state);
    let receiver = migration.status.receiver_state;
    if said == Some(TransferState::Stayed) && !migration.meta.is_deleting() {
        return Some((
            ConditionStatus::False,
            "NotMoved",
            format!("the transfer ended without moving the guest; it is on {from}"),
        ));
    }
    if receiver == ReceiverState::Holding && !handover::destination_is_out(migration) {
        return Some((
            ConditionStatus::Unknown,
            "HandingOver",
            format!("the guest runs on {to}; waiting for {from} to give it up"),
        ));
    }
    if said == Some(TransferState::Gone) && !handover::destination_is_out(migration) {
        return Some((
            ConditionStatus::Unknown,
            "WaitingForDestination",
            format!(
                "the guest does not run on {from} any more and {to} has not said whether it \
                 arrived; it is started nowhere until it does. If {to} is down for good, switch \
                 it off and confirm that. {}",
                crate::ha::what_a_confirmation_says(to)
            ),
        ));
    }
    cancelling(migration, instance)
}

/// Why a deleted migration is still there.
fn cancelling(
    migration: &Migration,
    instance: &Instance,
) -> Option<(ConditionStatus, &'static str, String)> {
    if !migration.meta.is_deleting() {
        return None;
    }
    let node = handover::waiting_for(migration, instance)?;
    Some((
        ConditionStatus::Unknown,
        "Cancelling",
        format!(
            "waiting for {node} to say what became of the transfer. If it is down for good, switch \
             it off and confirm that. {}",
            crate::ha::what_a_confirmation_says(node)
        ),
    ))
}

/// Whether a controller should now move the assignment.
///
/// The one spec write in the whole dance, and it happens at exactly one moment:
/// the source has reported that it no longer has the guest. Moving `spec.node`
/// any earlier would tell the destination to claim an instance the source still
/// runs, and moving it later would leave a guest nobody is assigned.
///
/// Also for a live migration that is being deleted: the source lets go only of
/// a guest that is on the destination, and that does not change because nobody
/// wanted it there any more. A cold move that is being deleted has started
/// nothing yet, so the source takes the guest back.
pub fn should_reassign(migration: &Migration, instance: &Instance) -> bool {
    (!migration.meta.is_deleting() || handover::is_transfer(migration))
        && migration.status.completed_at.is_none()
        && !giving_up::is_decided(migration, instance)
        // Not to a node the guest is not on.
        && !handover::destination_is_out(migration)
        && !handover::waits_for_the_destination(migration, instance)
        && instance.status.node.is_none()
        && instance.spec.node.as_deref() == Some(migration.source())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hypervisor::{GuestHypervisor, HypervisorMismatch, NodeHypervisor},
        meta::{Condition, Meta, Placement, ResourceName, Timestamp, set_condition},
        resources::{Capacity as Cap, InstanceSpec, InstanceStatus, NodeSpec, NodeStatus},
    };

    fn instance(state: InstanceState, on: Option<&str>) -> Instance {
        let mut i = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/instances/i1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            InstanceSpec {
                start_order: 0,
                machine_type: None,
                start_delay_s: 0,
                on_node_loss: Default::default(),
                console: false,
                devices: Vec::new(),
                vcpus: 2,
                memory_mib: 4096,
                image: "projects/p1/images/sha256-abc".into(),
                node: on.map(str::to_string),
                ..Default::default()
            },
            InstanceStatus {
                state,
                node: on.map(str::to_string),
                hypervisor: Some(GuestHypervisor {
                    version: "11.1.2".into(),
                    machine_type: "pc-i440fx-11.1".into(),
                }),
                ..Default::default()
            },
        );
        i.meta.generation = 1;
        i.status.observed_generation = 1;
        i
    }

    fn node(id: &str, mem: u64, version: &str) -> Node {
        let mut n = Resource::new(
            Meta::new(
                ResourceName::parse(&format!("nodes/{id}")).unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            NodeSpec {
                roles: vec![],
                evacuate: false,
                vcpu_overcommit: 0,
                fence_after_s: 0,
                schedulable: true,
                labels: vec![],
                cpu_baseline: None,
                gateway: false,
                wanted: None,
            },
            NodeStatus {
                vmm: "qemu".into(),
                hypervisor: Some(NodeHypervisor {
                    version: "11.1.2".into(),
                    machine_types: vec!["pc-i440fx-11.1".into()],
                    ..Default::default()
                }),
                // Every test in this file is about a refusal *downstream* of
                // being able to move a guest at all, so these nodes are the kind
                // where that is possible: one state directory both machines
                // mount. The disk rule has its own tests below.
                shared_state: true,
                shared_state_id: "one-directory".into(),
                fetching: Vec::new(),
                capacity: Cap {
                    vcpus: 16,
                    memory_mib: mem,
                    disk_gib: 500,
                    numa_free_mib: vec![mem],
                    hugepages_1gi: 0,
                },
                agent_version: version.to_string(),
                // The fixture's nodes are the same machine unless a test says
                // otherwise, which is what an ordinary cell looks like and
                // what keeps the CPU check out of the way of tests about
                // something else.
                cpu: Some(crate::cpu::NodeCpu {
                    arch: "x86_64".into(),
                    flags: [
                        "sse3", "ssse3", "sse4_1", "sse4_2", "popcnt", "cx16", "lahf_lm",
                    ]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                    presents: "host".into(),
                    presented_flags: [
                        "sse3", "ssse3", "sse4_1", "sse4_2", "popcnt", "cx16", "lahf_lm",
                    ]
                    .iter()
                    .map(|s| s.to_string())
                    .collect(),
                    can_mask: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        set_condition(&mut n.status.conditions, Condition::ready(1));
        n
    }

    fn migration(to: &str) -> Migration {
        let mut m = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/migrations/m1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            MigrationSpec {
                instance: "projects/p1/instances/i1".into(),
                from_node: "node-a".into(),
                to_node: to.into(),
                ..Default::default()
            },
            MigrationStatus::default(),
        );
        m.meta.generation = 1;
        m
    }

    /// In either mode, because the guest has to be started there in both. The
    /// node a guest leaves may be one of them: that is how it is emptied.
    #[test]
    fn a_node_that_starts_no_guests_takes_none_over() {
        let i = instance(InstanceState::Running, Some("node-a"));
        let refusing = |id: &str| {
            let mut n = node(id, 16384, "0.1.0");
            n.status.conditions.push(crate::Condition::new(
                crate::resources::GUESTS_CAN_START,
                crate::ConditionStatus::False,
                "HypervisorRefused",
                "too old",
                1,
            ));
            n
        };
        let ask =
            |from: &Node, to: &Node, mode| may_migrate(&i, from, to, mode, &Default::default());
        for mode in [MigrationMode::Live, MigrationMode::Reboot] {
            assert_eq!(
                ask(&node("node-a", 16384, "0.1.0"), &refusing("node-b"), mode),
                Err(Refusal::DestinationStartsNoGuests {
                    node: "node-b".into()
                })
            );
            ask(&refusing("node-a"), &node("node-b", 16384, "0.1.0"), mode).unwrap();
        }
    }

    #[test]
    fn a_running_guest_goes_only_where_its_machine_type_is_and_a_stopped_one_anywhere() {
        let a = node("node-a", 16384, "0.1.0");
        let mut b = node("node-b", 16384, "0.1.0");
        b.status.hypervisor = Some(NodeHypervisor {
            version: "10.0.13".into(),
            machine_types: vec!["pc-i440fx-10.0".into()],
            ..Default::default()
        });
        let move_of =
            |guest: &Instance, mode| may_migrate(guest, &a, &b, mode, &Default::default());

        let mut guest = instance(InstanceState::Running, Some("node-a"));
        let refused = move_of(&guest, MigrationMode::Live).unwrap_err();
        assert_eq!(
            refused.to_string(),
            "node-b cannot receive this guest: QEMU 10.0.13 there does not have its machine type \
             pc-i440fx-11.1"
        );
        assert_eq!(move_of(&guest, MigrationMode::Reboot), Ok(()));

        guest.status.hypervisor = None;
        assert_eq!(
            move_of(&guest, MigrationMode::Live),
            Err(Refusal::HypervisorCannotReceive {
                node: "node-b".into(),
                why: HypervisorMismatch::GuestUnknown,
            })
        );
    }

    #[test]
    fn a_migration_is_refused_before_it_costs_anything() {
        let i = instance(InstanceState::Running, Some("node-a"));
        let a = node("node-a", 16384, "0.1.0");

        assert!(
            may_migrate(
                &i,
                &a,
                &node("node-b", 16384, "0.1.0"),
                MigrationMode::Live,
                &Default::default()
            )
            .is_ok()
        );

        // Every one of these is knowable without touching a hypervisor, and
        // every one of them would otherwise fail after the memory was copied.
        assert_eq!(
            may_migrate(&i, &a, &a, MigrationMode::Live, &Default::default()),
            Err(Refusal::AlreadyThere {
                node: "node-a".into()
            })
        );
        assert!(matches!(
            may_migrate(
                &i,
                &a,
                &node("node-b", 1024, "0.1.0"),
                MigrationMode::Live,
                &Default::default()
            ),
            Err(Refusal::DestinationTooSmall { .. })
        ));
        let mut draining = node("node-b", 16384, "0.1.0");
        draining.spec.schedulable = false;
        assert!(matches!(
            may_migrate(&i, &a, &draining, MigrationMode::Live, &Default::default()),
            Err(Refusal::DestinationDraining { .. })
        ));
    }

    /// A guest may not land somewhere that cannot give it what it is running
    /// with — and the refusal names the flags.
    ///
    /// This is the mismatch that *survives* a successful transfer: the guest
    /// arrives, runs, and faults at whatever unrelated moment it next reaches
    /// for the missing instruction.
    #[test]
    fn a_guest_is_not_moved_onto_a_cpu_that_cannot_run_it() {
        let mut i = instance(InstanceState::Running, Some("node-a"));
        i.status.cpu = Some(crate::cpu::GuestCpu {
            model: "host".into(),
            arch: "x86_64".into(),
            flags: ["sse4_2", "avx", "avx2"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        });

        let mut smaller = node("node-b", 16384, "1.0.0");
        smaller.status.cpu = Some(crate::cpu::NodeCpu {
            arch: "x86_64".into(),
            flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
            presents: "host".into(),
            presented_flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
            can_mask: true,
            ..Default::default()
        });

        let Err(Refusal::DestinationCpuIncompatible { why, .. }) = may_migrate(
            &i,
            &node("node-a", 16384, "1.0.0"),
            &smaller,
            MigrationMode::Live,
            &Default::default(),
        ) else {
            panic!("a guest using avx2 was allowed onto a node without it");
        };
        assert_eq!(
            why,
            crate::cpu::CpuMismatch::NotIdentical {
                missing: vec!["avx".to_string(), "avx2".to_string()],
                extra: vec![],
            }
        );
    }

    /// A destination with *more* than the guest is refused as well, and the
    /// message points at the baseline that would actually fix it.
    ///
    /// A running guest cannot be handed features mid-flight: it has read
    /// CPUID already. "The destination is better" is not a reason to move a
    /// guest onto it.
    #[test]
    fn a_bigger_destination_is_a_different_machine_and_says_what_would_help() {
        let mut i = instance(InstanceState::Running, Some("node-a"));
        i.status.cpu = Some(crate::cpu::GuestCpu {
            model: "host".into(),
            arch: "x86_64".into(),
            flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
        });

        let mut bigger = node("node-b", 16384, "1.0.0");
        bigger.status.cpu = Some(crate::cpu::NodeCpu {
            arch: "x86_64".into(),
            flags: ["sse4_2", "avx", "avx2"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            presents: "host".into(),
            presented_flags: ["sse4_2", "avx", "avx2"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            can_mask: true,
            ..Default::default()
        });
        let Err(Refusal::DestinationCpuIncompatible { why, .. }) = may_migrate(
            &i,
            &node("node-a", 16384, "1.0.0"),
            &bigger,
            MigrationMode::Live,
            &Default::default(),
        ) else {
            panic!("a running guest was moved onto a cpu it had not been given");
        };
        assert!(
            why.to_string().contains("declare a baseline"),
            "the refusal does not say what would help: {why}"
        );
    }

    /// A guest that never reported its CPU may still move between two machines
    /// that are indistinguishable, and may not move anywhere else.
    ///
    /// Refusing both cases would strand every guest started before the agent
    /// could report until it is restarted — and avoiding a restart is what
    /// migration is for. Allowing both would guess.
    #[test]
    fn an_unreported_guest_cpu_moves_only_between_identical_machines() {
        let i = instance(InstanceState::Running, Some("node-a"));
        assert!(i.status.cpu.is_none());

        // The fixture's nodes are the same machine: provably safe.
        assert!(
            may_migrate(
                &i,
                &node("node-a", 16384, "1.0.0"),
                &node("node-b", 16384, "1.0.0"),
                MigrationMode::Live,
                &Default::default()
            )
            .is_ok()
        );

        // A different machine: nothing can vouch for the guest.
        let mut other = node("node-b", 16384, "1.0.0");
        other.status.cpu = Some(crate::cpu::NodeCpu {
            arch: "x86_64".into(),
            flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
            presents: "host".into(),
            presented_flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
            can_mask: true,
            ..Default::default()
        });
        assert!(matches!(
            may_migrate(
                &i,
                &node("node-a", 16384, "1.0.0"),
                &other,
                MigrationMode::Live,
                &Default::default()
            ),
            Err(Refusal::GuestCpuUnknown { .. })
        ));
    }

    /// A destination whose VMM cannot mask is refused with *that* reason.
    ///
    /// Not a flag list: "three flags short" invites a baseline, and this case
    /// cannot be fixed by one. Handing the operator the wrong sentence sends
    /// them to configure something that will never help.
    #[test]
    fn a_destination_that_cannot_mask_says_so_rather_than_listing_flags() {
        let mut i = instance(InstanceState::Running, Some("node-a"));
        i.status.cpu = Some(crate::cpu::GuestCpu {
            model: "host".into(),
            arch: "x86_64".into(),
            flags: ["sse4_2", "avx2"].iter().map(|s| s.to_string()).collect(),
        });

        let mut ch = node("node-b", 16384, "1.0.0");
        ch.status.cpu = Some(crate::cpu::NodeCpu {
            arch: "x86_64".into(),
            model_name: "AMD EPYC 9654".into(),
            flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
            presents: "host".into(),
            presented_flags: ["sse4_2"].iter().map(|s| s.to_string()).collect(),
            can_mask: false,
            ..Default::default()
        });
        let Err(Refusal::DestinationCpuIncompatible { why, .. }) = may_migrate(
            &i,
            &node("node-a", 16384, "1.0.0"),
            &ch,
            MigrationMode::Live,
            &Default::default(),
        ) else {
            panic!("a cloud-hypervisor node took a guest it cannot reproduce");
        };
        assert!(matches!(why, crate::cpu::CpuMismatch::CannotMask { .. }));
    }

    #[test]
    fn a_version_gap_is_refused_before_the_memory_is_copied() {
        // Both VMMs document a one-version window for the migration protocol.
        // Outside it the transfer fails at the far end, after everything
        // expensive has already happened.
        let i = instance(InstanceState::Running, Some("node-a"));
        assert!(matches!(
            may_migrate(
                &i,
                &node("node-a", 16384, "0.1.0"),
                &node("node-b", 16384, "2.0.0"),
                MigrationMode::Live,
                &Default::default()
            ),
            Err(Refusal::VersionsTooFarApart { .. })
        ));
        // One apart is the documented window and must pass.
        assert!(
            may_migrate(
                &i,
                &node("node-a", 16384, "1.0.0"),
                &node("node-b", 16384, "2.0.0"),
                MigrationMode::Live,
                &Default::default()
            )
            .is_ok()
        );
        // An unreadable version is the VMM's business to refuse, with its own
        // message. Guessing here would refuse a migration that would work.
        assert!(
            may_migrate(
                &i,
                &node("node-a", 16384, "dev"),
                &node("node-b", 16384, "?"),
                MigrationMode::Live,
                &Default::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn a_guest_that_is_not_running_is_not_migrated() {
        let stopped = instance(InstanceState::Stopped, Some("node-a"));
        assert!(matches!(
            may_migrate(
                &stopped,
                &node("node-a", 16384, "0.1.0"),
                &node("node-b", 16384, "0.1.0"),
                MigrationMode::Live,
                &Default::default()
            ),
            Err(Refusal::NotRunning { .. })
        ));
    }

    /// A guest holding passed-through hardware is not live-migrated, and the
    /// refusal says what would work instead.
    ///
    /// There is nothing to transfer: a device's state lives in hardware that
    /// cannot be serialised. Refused at the door rather than when the receiver
    /// cannot be built, by which point an operator has watched a transfer
    /// start and is owed an explanation for why it stopped.
    #[test]
    fn a_guest_holding_a_device_is_not_live_migrated_and_is_told_what_would_work() {
        let mut i = instance(InstanceState::Running, Some("node-a"));
        i.status.devices = vec!["0000:41:00.0".into()];
        let a = node("node-a", 16384, "1.0.0");
        let b = node("node-b", 16384, "1.0.0");

        let Err(Refusal::HoldsDevices { devices }) =
            may_migrate(&i, &a, &b, MigrationMode::Live, &Default::default())
        else {
            panic!("a guest holding a PCI device was cleared for live migration");
        };
        assert_eq!(devices, "0000:41:00.0");

        // The message names the remedy, because "it holds a device" leaves an
        // operator with a guest they cannot move and no next step.
        let said = Refusal::HoldsDevices { devices }.to_string();
        assert!(said.contains("Reboot"), "{said}");

        // Post-copy is no better: it still has to carry device state.
        assert_eq!(
            may_migrate(&i, &a, &b, MigrationMode::PostCopy, &Default::default(),),
            Err(Refusal::PostCopyNotAvailable)
        );

        // Reboot stops the guest, so there is no device state to carry and the
        // guest picks up the destination's hardware when it starts again.
        assert!(
            may_migrate(&i, &a, &b, MigrationMode::Reboot, &Default::default()).is_ok(),
            "a reboot migration was refused for a guest holding a device"
        );
    }

    /// Emptying a node fills the emptiest neighbour, not the first one.
    ///
    /// The trap this pins: first-fit moves every guest to the same machine, so
    /// draining one node fills another and the operator is back where they
    /// started with an extra outage.
    #[test]
    fn an_evacuation_spreads_guests_rather_than_stacking_them_on_the_first_fit() {
        let from = node("node-a", 16384, "1.0.0");
        let mut roomy = node("node-c", 65536, "1.0.0");
        roomy.status.allocated.memory_mib = 0;
        let mut tight = node("node-b", 16384, "1.0.0");
        tight.status.allocated.memory_mib = 8192;

        let mut one = instance(InstanceState::Running, Some("node-a"));
        one.meta.name = ResourceName::parse("projects/p1/instances/i1").unwrap();
        let mut two = instance(InstanceState::Running, Some("node-a"));
        two.meta.name = ResourceName::parse("projects/p1/instances/i2").unwrap();

        let (going, stuck) = evacuate(
            &from,
            &[&one, &two],
            &[&tight, &roomy],
            &[],
            &|_| Default::default(),
            &|_, _| None,
        );

        assert!(stuck.is_empty(), "{stuck:?}");
        assert_eq!(going.len(), 2);
        assert!(
            going.iter().all(|h| h.to_node == "node-c"),
            "guests went to the tighter node: {going:?}"
        );
    }

    /// What one guest is given is gone for the next: ten guests, and room for eight.
    #[test]
    fn an_evacuation_gives_no_room_out_twice() {
        let from = node("node-a", 65536, "1.0.0");
        let others = [("node-b", 16384), ("node-c", 12288), ("node-d", 4096)]
            .map(|(id, memory)| node(id, memory, "1.0.0"));
        let guests: Vec<Instance> = (0..10)
            .map(|n| {
                let mut guest = instance(InstanceState::Running, Some("node-a"));
                let name = format!("projects/p1/instances/i{n}");
                guest.meta.name = ResourceName::parse(&name).unwrap();
                guest
            })
            .collect();
        let (going, stuck) = evacuate(
            &from,
            &guests.iter().collect::<Vec<_>>(),
            &others.iter().collect::<Vec<_>>(),
            &[],
            &|_| Default::default(),
            &|_, _| None,
        );
        let sent = |id: &str| going.iter().filter(|h| h.to_node == id).count();
        assert_eq!([sent("node-b"), sent("node-c"), sent("node-d")], [4, 3, 1]);
        assert_eq!(stuck.len(), 2);
        for guest in stuck {
            assert_eq!(guest.refusals.len(), 3, "every node says why");
            for (_, why) in guest.refusals {
                assert!(matches!(why, Refusal::DestinationTooSmall { .. }), "{why}");
            }
        }
    }

    /// The largest guest is given a place first. The small ones fit around it, and the
    /// other way round it would stay where it is for good.
    #[test]
    fn an_evacuation_finds_the_largest_guest_a_place_first() {
        let from = node("node-a", 65536, "1.0.0");
        let others = [
            node("node-b", 16384, "1.0.0"),
            node("node-c", 8192, "1.0.0"),
        ];
        let guests = [("i1", 4096), ("i2", 4096), ("i3", 16384)].map(|(id, memory)| {
            let mut guest = instance(InstanceState::Running, Some("node-a"));
            guest.meta.name = ResourceName::parse(&format!("projects/p1/instances/{id}")).unwrap();
            guest.spec.memory_mib = memory;
            guest
        });
        let (going, stuck) = evacuate(
            &from,
            &guests.iter().collect::<Vec<_>>(),
            &others.iter().collect::<Vec<_>>(),
            &[],
            &|_| Default::default(),
            &|_, _| None,
        );
        assert!(stuck.is_empty(), "{stuck:?}");
        let to: Vec<&str> = going.iter().map(|h| h.to_node.as_str()).collect();
        assert_eq!(to, ["node-c", "node-c", "node-b"]);
    }

    /// This guest on p1's `10.0.0.0/24`, and p2's subnet on the same range
    /// already on `node`.
    fn overlapping_on(node: &str) -> crate::reconcile::Footprint {
        let range = |subnet: &str| crate::reconcile::Range {
            subnet: subnet.into(),
            cidr: crate::network::Cidr::parse("10.0.0.0/24").unwrap(),
        };
        crate::reconcile::Footprint {
            wants: vec![range("projects/p1/subnets/s")],
            held: vec![(node.into(), range("projects/p2/subnets/s"))],
            has_rules: false,
            tied: Vec::new(),
        }
    }

    fn first_hop(id: &str, mem: u64) -> Node {
        let mut n = node(id, mem, "1.0.0");
        n.status.datapath = crate::reconcile::LOCAL_NETWORK_DATAPATH.into();
        n
    }

    /// A move is a placement too: the agent there would keep the segment it
    /// has and give this guest none, so the move is refused before it starts.
    #[test]
    fn a_guest_is_not_moved_onto_another_projects_overlapping_range() {
        let i = instance(InstanceState::Running, Some("node-a"));
        let (a, b) = (first_hop("node-a", 16384), first_hop("node-b", 65536));
        assert_eq!(
            may_migrate(&i, &a, &b, MigrationMode::Live, &overlapping_on("node-b")),
            Err(Refusal::SubnetOverlapsOnNode {
                node: "node-b".into(),
                subnet: "projects/p1/subnets/s".into(),
                range: "10.0.0.0/24".into(),
            })
        );
        // Not on a fabric, where reusing a range is ordinary.
        let fabric = node("node-b", 65536, "1.0.0");
        assert_eq!(
            may_migrate(
                &i,
                &a,
                &fabric,
                MigrationMode::Live,
                &overlapping_on("node-b")
            ),
            Ok(())
        );
    }

    /// Nor onto a network the machine there is on itself.
    #[test]
    fn a_guest_is_not_moved_onto_a_network_of_the_node() {
        let i = instance(InstanceState::Running, Some("node-a"));
        let (a, mut b) = (first_hop("node-a", 16384), first_hop("node-b", 65536));
        b.status.host_networks = vec![crate::resources::HostNetwork {
            interface: "eth0".into(),
            range: "10.0.0.0/16".into(),
        }];
        let footprint = overlapping_on("node-z");
        let asked = |to: &Node| may_migrate(&i, &a, to, MigrationMode::Live, &footprint);
        assert_eq!(
            asked(&b),
            Err(Refusal::SubnetOverlapsNodeNetwork {
                node: "node-b".into(),
                subnet: "projects/p1/subnets/s".into(),
                range: "10.0.0.0/24".into(),
            })
        );
        b.status.datapath = "fabric".into();
        assert_eq!(asked(&b), Ok(()));
    }

    /// Two guests of one evacuation that brought the same range to one node would
    /// both be sent there, and the second would have no network. Two on the same
    /// subnet share it.
    #[test]
    fn an_evacuation_sends_a_range_to_a_node_once() {
        let from = first_hop("node-a", 65536);
        let others = [first_hop("node-b", 65536), first_hop("node-c", 16384)];
        let guests = ["i1", "i2", "i3"].map(|id| {
            let mut guest = instance(InstanceState::Running, Some("node-a"));
            guest.meta.name = ResourceName::parse(&format!("projects/p1/instances/{id}")).unwrap();
            guest
        });
        let sent = |subnets: [&str; 3]| {
            let footprint = |guest: &Instance| {
                let at = guests.iter().position(|g| g.meta.name == guest.meta.name);
                let mut footprint = overlapping_on("node-z");
                footprint.wants[0].subnet = subnets[at.unwrap()].into();
                footprint
            };
            let (going, stuck) = evacuate(
                &from,
                &guests.iter().collect::<Vec<_>>(),
                &others.iter().collect::<Vec<_>>(),
                &[],
                &footprint,
                &|_, _| None,
            );
            let to: Vec<String> = going.into_iter().map(|h| h.to_node).collect();
            (to, stuck.len())
        };
        assert_eq!(sent(["s", "s", "s"]).1, 0);
        let (to, stuck) = sent(["s", "t", "u"]);
        assert_eq!((to, stuck), (vec!["node-b".into(), "node-c".into()], 1));
    }

    /// In either mode: it has to be opened there in both. An evacuation takes the node
    /// that reaches it, and leaves a guest whose volumes are here alone.
    #[test]
    fn a_guest_goes_only_where_its_volumes_can_be_opened() {
        use crate::reach::{OnlyOn, Tied};
        let guest = instance(InstanceState::Running, Some("node-a"));
        let [from, roomy, tight] = [("node-a", 16384), ("node-c", 65536), ("node-b", 16384)]
            .map(|(id, memory)| node(id, memory, "0.1.0"));
        let on = |node: &str| crate::reconcile::Footprint {
            tied: vec![Tied {
                volume: "projects/p1/volumes/data".into(),
                only_on: OnlyOn {
                    pool: "pools/local".into(),
                    node: node.into(),
                },
            }],
            ..Default::default()
        };
        for mode in [MigrationMode::Live, MigrationMode::Reboot] {
            may_migrate(&guest, &from, &tight, mode, &on("node-b")).unwrap();
            let refusal = may_migrate(&guest, &from, &roomy, mode, &on("node-b")).unwrap_err();
            assert!(matches!(refusal, Refusal::VolumeOutOfReach { .. }));
            let said = refusal.to_string();
            assert!(said.contains("volumes/data") && said.contains("pools/local"));
        }
        let sent = |node: &str| {
            let (going, stuck) = evacuate(
                &from,
                &[&guest],
                &[&roomy, &tight],
                &[],
                &|_| on(node),
                &|_, _| None,
            );
            let to: Vec<String> = going.into_iter().map(|h| h.to_node).collect();
            (to, stuck.len())
        };
        // Its volumes there do not make up for a root disk that is not.
        let mut elsewhere = tight.clone();
        elsewhere.status.shared_state_id = "another directory".into();
        for mode in [MigrationMode::Live, MigrationMode::Reboot] {
            let refusal = may_migrate(&guest, &from, &elsewhere, mode, &on("node-b")).unwrap_err();
            assert!(matches!(refusal, Refusal::RootDiskOutOfReach { .. }));
        }
        assert_eq!(sent("node-b"), (vec!["node-b".to_string()], 0));
        assert_eq!(sent("node-a"), (Vec::new(), 1));
    }

    /// A guest is not moved to a node that would not start it, and an evacuation
    /// takes the next one.
    #[test]
    fn a_guest_is_not_moved_to_a_node_that_cannot_filter() {
        use crate::filtering::{CannotFilter, GUESTS_FILTERED};
        let guest = instance(InstanceState::Running, Some("node-a"));
        let from = first_hop("node-a", 16384);
        let mut roomy = first_hop("node-c", 65536);
        let tight = first_hop("node-b", 16384);
        roomy.status.conditions.push(crate::meta::Condition::new(
            GUESTS_FILTERED,
            crate::meta::ConditionStatus::False,
            "ModuleMissing",
            "",
            1,
        ));
        let footprint = |has_rules: bool| crate::reconcile::Footprint {
            has_rules,
            ..Default::default()
        };
        let verdict = |has_rules: bool| {
            let mode = MigrationMode::Live;
            may_migrate(&guest, &from, &roomy, mode, &footprint(has_rules))
        };
        assert_eq!(verdict(false), Ok(()));
        assert_eq!(
            verdict(true),
            Err(Refusal::DestinationCannotFilter {
                node: "node-c".into(),
                why: CannotFilter::ModuleMissing,
            })
        );
        let (going, stuck) = evacuate(
            &from,
            &[&guest],
            &[&roomy, &tight],
            &[],
            &|_| footprint(true),
            &|_, _| None,
        );
        assert!(stuck.is_empty(), "{stuck:?}");
        assert_eq!(going[0].to_node, "node-b");
    }

    /// And an evacuation chooses past it, however much emptier it is.
    #[test]
    fn an_evacuation_does_not_send_a_guest_onto_an_overlapping_range() {
        let from = first_hop("node-a", 16384);
        let roomy = first_hop("node-c", 65536);
        let tight = first_hop("node-b", 16384);
        let i = instance(InstanceState::Running, Some("node-a"));
        let (going, stuck) = evacuate(
            &from,
            &[&i],
            &[&roomy, &tight],
            &[],
            &|_| overlapping_on("node-c"),
            &|_, _| None,
        );
        assert!(stuck.is_empty(), "{stuck:?}");
        assert_eq!(going.len(), 1);
        assert_eq!(going[0].to_node, "node-b");
    }

    /// A guest already moving is not offered again.
    #[test]
    fn a_guest_already_in_flight_is_not_moved_twice() {
        let from = node("node-a", 16384, "1.0.0");
        let to = node("node-b", 65536, "1.0.0");
        let i = instance(InstanceState::Running, Some("node-a"));
        let name = i.meta.name.to_string();

        let (going, _) = evacuate(
            &from,
            &[&i],
            &[&to],
            std::slice::from_ref(&name),
            &|_| Default::default(),
            &|_, _| None,
        );
        assert!(
            going.is_empty(),
            "a guest with a migration in flight was sent again: {going:?}"
        );

        // Without that, it is offered.
        let (going, _) = evacuate(
            &from,
            &[&i],
            &[&to],
            &[],
            &|_| Default::default(),
            &|_, _| None,
        );
        assert_eq!(going.len(), 1);
    }

    /// A guest that cannot move does not stop the rest, and carries the reason.
    ///
    /// Some guests never can — one holding a passed-through device is bound to
    /// its machine — and a node that refused to drain the others because of it
    /// would be worse than one that moves what it can and says what is left.
    #[test]
    fn a_guest_that_cannot_move_does_not_hold_up_the_ones_that_can() {
        let from = node("node-a", 16384, "1.0.0");
        let to = node("node-b", 65536, "1.0.0");

        let mut movable = instance(InstanceState::Running, Some("node-a"));
        movable.meta.name = ResourceName::parse("projects/p1/instances/i1").unwrap();
        let mut bound = instance(InstanceState::Running, Some("node-a"));
        bound.meta.name = ResourceName::parse("projects/p1/instances/i2").unwrap();
        bound.status.devices = vec!["0000:41:00.0".into()];

        let (going, stuck) = evacuate(
            &from,
            &[&movable, &bound],
            &[&to],
            &[],
            &|_| Default::default(),
            &|_, _| None,
        );

        assert_eq!(going.len(), 1, "{going:?}");
        assert_eq!(going[0].instance, "projects/p1/instances/i1");
        assert_eq!(stuck.len(), 1);
        assert_eq!(stuck[0].instance, "projects/p1/instances/i2");
        assert!(
            matches!(stuck[0].refusals[0].1, Refusal::HoldsDevices { .. }),
            "the reason a guest is stranded was lost: {:?}",
            stuck[0].refusals
        );
    }

    /// The emptiest machine is the one that is preferred, and the one that is out of
    /// service is often the emptiest.
    #[test]
    fn a_guest_is_not_sent_to_a_machine_that_is_out_of_service() {
        use crate::meta::{Condition, Timestamp, set_condition};
        let now = Timestamp(10_000_000);
        let up = |id: &str, memory: u64| {
            let mut n = node(id, memory, "1.0.0");
            n.status.last_heartbeat = now;
            set_condition(&mut n.status.conditions, Condition::ready(1));
            n
        };
        let from = up("node-a", 16384);
        let small = up("node-b", 16384);
        let window = crate::maintenance::WindowView {
            name: "maintenance-windows/w".into(),
            node: "node-c".into(),
            starts_at: Timestamp(now.0 - 60_000),
            minutes: 60,
            drain: false,
            note: "a new fan".into(),
        };
        let closed = crate::maintenance::closed_now(&[window], now);
        let guest = instance(InstanceState::Running, Some("node-a"));
        type Broken = fn(&mut Node);
        let cases: [(Broken, bool, &str); 5] = [
            (|_| {}, true, "a new fan"),
            (|n| n.status.conditions.clear(), false, "not ready"),
            (
                |n| n.status.last_heartbeat = Timestamp(0),
                false,
                "not reported",
            ),
            (|n| n.spec.evacuate = true, false, "not accepting work"),
            (|_| {}, false, ""),
        ];
        for (breaks, in_a_window, said) in cases {
            let mut large = up("node-c", 65536);
            breaks(&mut large);
            let closed = if in_a_window { &closed[..] } else { &[] };
            let (going, _) = evacuate(
                &from,
                &[&guest],
                &[&small, &large],
                &[],
                &|_| Default::default(),
                &|_, to| out_of_service(to, closed, now),
            );
            let why = out_of_service(&large, closed, now).map(|r| r.to_string());
            assert!(why.clone().unwrap_or_default().contains(said), "{why:?}");
            let chosen = if said.is_empty() { "node-c" } else { "node-b" };
            assert_eq!(going[0].to_node, chosen, "{said}");
        }
    }

    /// With nowhere to go, every node's verdict is kept.
    ///
    /// "No host found" sends an operator hunting. "node-b is draining, node-c does not
    /// reach the disk" is two things they can fix.
    #[test]
    fn a_guest_with_nowhere_to_go_keeps_every_nodes_reason() {
        let from = node("node-a", 16384, "1.0.0");
        let mut draining = node("node-b", 65536, "1.0.0");
        draining.spec.schedulable = false;
        let mut unmounted = node("node-c", 65536, "1.0.0");
        unmounted.status.shared_state_id = "another-directory".into();

        let i = instance(InstanceState::Running, Some("node-a"));
        let (going, stuck) = evacuate(
            &from,
            &[&i],
            &[&draining, &unmounted],
            &[],
            &|_| Default::default(),
            &|_, _| None,
        );

        assert!(going.is_empty());
        assert_eq!(stuck.len(), 1);
        let reasons: Vec<&Refusal> = stuck[0].refusals.iter().map(|(_, r)| r).collect();
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, Refusal::DestinationDraining { .. })),
            "{reasons:?}"
        );
        assert!(
            reasons
                .iter()
                .any(|r| matches!(r, Refusal::RootDiskOutOfReach { .. })),
            "{reasons:?}"
        );
    }

    #[test]
    fn completed_migrations_stay_finished_after_a_return_move() {
        let mut m = migration("node-b");
        m.status.completed_at = Some(Timestamp(42));
        let mut returned = instance(InstanceState::Running, Some("node-a"));
        assert_eq!(
            migration_condition(&m, Some(&returned), 99999).status,
            ConditionStatus::True
        );
        returned.status.node = None;
        assert!(!should_reassign(&m, &returned));
        assert_eq!(
            migration_condition(&m, None, 99999).status,
            ConditionStatus::True
        );
    }

    #[test]
    fn the_assignment_moves_at_exactly_one_moment() {
        let m = migration("node-b");
        let mut i = instance(InstanceState::Running, Some("node-a"));

        // While the source still has it: no.
        assert!(
            !should_reassign(&m, &i),
            "the destination was told to claim a running guest"
        );

        // The source has let go — and only now.
        i.status.node = None;
        assert!(should_reassign(&m, &i));

        // Already moved: nothing more to do, so a resync writes nothing.
        i.spec.node = Some("node-b".into());
        assert!(!should_reassign(&m, &i));
    }

    #[test]
    fn what_it_says_while_it_works_is_always_an_observation() {
        let mut m = migration("node-b");
        let i = instance(InstanceState::Running, Some("node-a"));

        assert_eq!(
            migration_condition(&m, Some(&i), 0).reason,
            "PreparingReceiver"
        );

        m.status.receiver_ready = true;
        m.status.transferred_mib = 2048;
        let c = migration_condition(&m, Some(&i), 5);
        assert_eq!(c.reason, "Transferring");
        assert!(c.message.contains("2048 MiB"), "{}", c.message);

        let mut released = i.clone();
        released.status.node = None;
        assert_eq!(
            migration_condition(&m, Some(&released), 5).reason,
            "HandingOver"
        );

        let arrived_instance = instance(InstanceState::Running, Some("node-b"));
        let done = migration_condition(&m, Some(&arrived_instance), 5);
        assert_eq!(done.status, ConditionStatus::True);
        assert!(arrived(&m, &arrived_instance));
    }

    #[test]
    fn a_receiver_that_closed_after_handover_does_not_look_unprepared() {
        let m = migration("node-b");
        let mut i = instance(InstanceState::Unknown, None);
        assert_eq!(migration_condition(&m, Some(&i), 5).reason, "HandingOver");
        i.status.node = Some("node-b".into());
        assert_eq!(
            migration_condition(&m, Some(&i), 5).reason,
            "StartingDestination"
        );
    }

    #[test]
    fn a_reboot_move_reports_its_handover_instead_of_waiting_for_a_receiver() {
        let mut m = migration("node-b");
        m.spec.mode = MigrationMode::Reboot;
        let mut i = instance(InstanceState::Running, Some("node-a"));

        let asking = migration_condition(&m, Some(&i), 0);
        assert_eq!(asking.reason, "AskingDestination");
        assert!(asking.message.contains("node-b"), "{}", asking.message);

        m.status.node = Some("node-b".into());
        let said = |status| Condition::new(handover::TAKES_THE_GUEST, status, "Ready", "", 1);
        m.status.conditions = vec![said(ConditionStatus::True)];
        let stopping = migration_condition(&m, Some(&i), 0);
        assert_eq!(stopping.reason, "StoppingSource");
        assert!(stopping.message.contains("node-a"), "{}", stopping.message);

        // Given up, whoever asks is told why.
        let mut given_up = m.clone();
        let label = giving_up::GIVEN_UP_LABEL.to_string();
        given_up.meta.labels.insert(label, "1".into());
        given_up.meta.deleted_at = Some(Timestamp(1));
        let why = migration_condition(&given_up, Some(&i), u64::MAX);
        assert_eq!(why.reason, "GivenUp");
        assert_eq!(why.status, ConditionStatus::False);
        assert!(why.message.contains("node-b stopped answering"));
        let label = giving_up::NOT_SHARING_LABEL.to_string();
        given_up.meta.labels.insert(label, "node-a".into());
        let why = migration_condition(&given_up, Some(&i), u64::MAX);
        assert_eq!(why.reason, giving_up::DISK_CANNOT_FOLLOW);
        assert_eq!(why.status, ConditionStatus::False);

        // Deleted, its record is there for the copy, however long that takes.
        i.spec.node = Some("node-a".into());
        let mut deleted = m.clone();
        deleted.meta.deleted_at = Some(Timestamp(1));
        let waits = migration_condition(&deleted, Some(&i), u64::MAX);
        assert_eq!(waits.reason, "Cancelling");
        assert_eq!(waits.status, ConditionStatus::Unknown);
        assert!(waits.message.contains("node-b"), "{}", waits.message);

        i.status.node = None;
        let handover = migration_condition(&m, Some(&i), 1);
        assert_eq!(handover.reason, "HandingOver");
        assert!(handover.message.contains("node-b"), "{}", handover.message);

        i.spec.node = Some("node-b".into());
        let starting = migration_condition(&m, Some(&i), 2);
        assert_eq!(starting.reason, "StartingDestination");
        assert!(starting.message.contains("claimed"), "{}", starting.message);

        i.status.conditions.push(Condition::new(
            "Ready",
            ConditionStatus::Unknown,
            "CopyingDisk",
            "Copying local root disk to the destination",
            i.meta.generation,
        ));
        let copying = migration_condition(&m, Some(&i), 3);
        assert_eq!(copying.reason, "CopyingDisk");
        assert!(copying.message.contains("local root disk"));
    }

    #[test]
    fn a_source_failure_is_visible_on_the_migration() {
        let m = migration("node-b");
        let mut i = instance(InstanceState::Running, Some("node-a"));
        i.status.conditions.push(Condition::new(
            "HostActions",
            ConditionStatus::False,
            "HostError",
            "the QMP monitor is not answering",
            i.meta.generation,
        ));

        let condition = migration_condition(&m, Some(&i), 1);
        assert_eq!(condition.status, ConditionStatus::Unknown);
        assert_eq!(condition.reason, "SourceError");
        assert!(condition.message.contains("QMP monitor"));
    }

    #[test]
    fn a_destination_failure_is_visible_before_a_receiver_exists() {
        let mut m = migration("node-b");
        m.status.conditions.push(Condition::new(
            "HostActions",
            ConditionStatus::False,
            "HostError",
            "network migration requires X.509 certificates",
            m.meta.generation,
        ));
        let i = instance(InstanceState::Running, Some("node-a"));
        let condition = migration_condition(&m, Some(&i), 1);
        assert_eq!(condition.reason, "DestinationError");
        assert!(condition.message.contains("X.509"));

        // A destination that remains broken after the deadline used to keep
        // this migration in DestinationError/Unknown forever, hiding its
        // terminal timeout from both the API and the console.
        let expired = migration_condition(&m, Some(&i), u64::from(m.spec.timeout_s) + 1);
        assert_eq!(expired.status, ConditionStatus::False);
        assert_eq!(expired.reason, "Timeout");
        assert!(expired.message.contains("node-a"));
    }

    /// It is still there and says why. That is what there is to do, however long the
    /// migration has waited.
    #[test]
    fn a_guest_that_its_source_keeps_says_why_after_the_timeout_too() {
        const WHY: &str = "projects/p1/volumes/v cannot be moved live; use the mode Reboot";
        let mut m = migration("node-b");
        m.status.receiver_ready = true;
        m.status.receiver_state = handover::ReceiverState::Waiting;
        let mut i = instance(InstanceState::Running, Some("node-a"));
        let held = Condition::new("HostActions", ConditionStatus::False, "Failed", WHY, 1);
        i.status.conditions.push(held);
        for age_s in [1, u64::from(m.spec.timeout_s) + 1] {
            let said = migration_condition(&m, Some(&i), age_s);
            assert!(said.message.contains(WHY), "{said:?}");
        }
    }

    #[test]
    fn a_migration_that_ran_out_of_time_says_where_the_guest_is() {
        // The point of computing this rather than writing it: nothing has to be
        // alive to report it. A destination agent that died mid-transfer cannot
        // write a timeout into a status it owns — and this is exactly the case
        // an operator most needs answered.
        let mut m = migration("node-b");
        m.status.receiver_ready = true;
        let i = instance(InstanceState::Running, Some("node-a"));

        let c = migration_condition(&m, Some(&i), u64::from(m.spec.timeout_s) + 1);
        assert_eq!(c.status, ConditionStatus::False);
        assert_eq!(c.reason, "Timeout");
        assert!(c.message.contains("node-a"), "{}", c.message);

        // Arrival beats the clock: landing on the last second is landing.
        let there = instance(InstanceState::Running, Some("node-b"));
        assert_eq!(
            migration_condition(&m, Some(&there), u64::from(m.spec.timeout_s) + 1).reason,
            "Arrived"
        );

        // Timed out mid-handover, when neither node holds it. Saying "the guest
        // is on None" would be worse than saying plainly that it is in between.
        let mut nowhere = i.clone();
        nowhere.status.node = None;
        let c = migration_condition(&m, Some(&nowhere), u64::from(m.spec.timeout_s) + 1);
        assert!(c.message.contains("interrupted"), "{}", c.message);
    }

    /// **A guest that boots from a volume is not tied to a filesystem.**
    ///
    /// The refusal above is about a root disk that is a file in the agent's own
    /// state directory — the only kind this platform could make until now. A
    /// guest whose root is a volume keeps it in a pool, not under either agent,
    /// so "do both machines mount the same filesystem" is the wrong question
    /// about it. The right one — can the destination open that pool — is
    /// answered where pools are, and asking this one as well would refuse
    /// exactly the arrangement booting from a volume exists to allow.
    #[test]
    fn a_guest_that_boots_from_a_volume_may_move_without_a_shared_filesystem() {
        let mut guest = instance(InstanceState::Running, Some("node-a"));
        guest.spec.boot_volume = "projects/p1/volumes/root-1".into();
        let mut a = node("node-a", 16384, "0.1.0");
        let mut b = node("node-b", 16384, "0.1.0");
        // Neither machine shares anything, which is the state that stops every
        // other guest on this cell.
        a.status.shared_state = false;
        b.status.shared_state = false;

        assert_eq!(
            may_migrate(&guest, &a, &b, MigrationMode::Live, &Default::default()),
            Ok(()),
            "a guest whose root disk is in a pool was told it lives on a filesystem"
        );

        // And the same guest without the volume is still refused, so the
        // exemption is the boot volume and not something that went slack.
        let plain = instance(InstanceState::Running, Some("node-a"));
        assert!(matches!(
            may_migrate(&plain, &a, &b, MigrationMode::Live, &Default::default()),
            Err(Refusal::RootDiskIsNotShared { .. })
        ));
    }

    #[test]
    fn a_guest_whose_disk_is_on_one_machine_stays_on_that_machine() {
        // Found by standing two nodes up and asking for a move — the first time
        // anybody had. A live migration transfers memory; it does not transfer
        // disks. The destination builds its receiver by starting the guest's own
        // VMM with `-incoming`, and QEMU opens the root disk at start, before
        // anything arrives. So a destination without one answers `has no root
        // disk on this node` once a pass, for ever, while the migration says
        // nothing at all.
        //
        // Every other refusal in this file is downstream of a move being
        // possible. This is the one that decides whether it is.
        let guest = instance(InstanceState::Running, Some("node-a"));
        let mut a = node("node-a", 16384, "0.1.0");
        let mut b = node("node-b", 16384, "0.1.0");
        a.status.shared_state = false;
        b.status.shared_state = false;

        let refusal = may_migrate(&guest, &a, &b, MigrationMode::Live, &Default::default())
            .expect_err("a guest was cleared to leave its disk behind");
        assert!(
            matches!(refusal, Refusal::RootDiskIsNotShared { .. }),
            "{refusal:?}"
        );
        // The sentence has to carry the way out, because the way out is not
        // something anybody guesses: it is a flag on the agent and a filesystem
        // decision above it.
        let said = refusal.to_string();
        assert!(said.contains("--shared-state"), "{said}");
        assert!(said.contains("shared state directory"), "{said}");
    }

    #[test]
    fn reboot_mode_is_no_better_and_is_refused_the_same_way() {
        // `Reboot` is the honest alternative for a guest holding a device, so it
        // is the first thing somebody reaches for here too. It stops the guest
        // and starts it on the destination — where its disk is not either.
        let guest = instance(InstanceState::Running, Some("node-a"));
        let mut a = node("node-a", 16384, "0.1.0");
        let mut b = node("node-b", 16384, "0.1.0");
        a.status.shared_state = false;
        b.status.shared_state = false;
        assert!(matches!(
            may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default()),
            Err(Refusal::RootDiskIsNotShared { .. })
        ));
    }

    #[test]
    fn configured_disk_copy_only_allows_cold_moves_to_the_named_peer() {
        let guest = instance(InstanceState::Running, Some("node-a"));
        let mut a = node("node-a", 16384, "0.1.0");
        let mut b = node("node-b", 16384, "0.1.0");
        a.status.shared_state = false;
        b.status.shared_state = false;
        a.status.local_migration_targets = vec!["node-b".into()];
        assert!(may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default()).is_ok());
        assert!(matches!(
            may_migrate(&guest, &a, &b, MigrationMode::Live, &Default::default()),
            Err(Refusal::RootDiskIsNotShared { .. })
        ));
        // Told to share as well, it would copy nothing.
        a.status.shared_state = true;
        assert!(matches!(
            may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default()),
            Err(Refusal::RootDiskIsNotShared { node }) if node == "node-b"
        ));
        a.status.shared_state = false;
        a.status.local_migration_targets = vec!["node-c".into()];
        assert!(may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default()).is_err());
    }

    #[test]
    fn a_guest_without_an_image_moves_with_its_boot_volume() {
        let mut guest = instance(InstanceState::Running, Some("node-a"));
        guest.spec.image.clear();
        guest.spec.boot_volume = "projects/p1/volumes/boot".into();
        let from = node("node-a", 16384, "0.1.0");
        let to = node("node-b", 16384, "0.1.0");
        assert!(
            may_migrate(&guest, &from, &to, MigrationMode::Live, &Default::default()).is_ok(),
            "a boot volume supplies the guest's image bytes on both hosts"
        );
    }

    #[test]
    fn both_ends_have_to_say_it() {
        // The destination is what opens the disk, so it is where the failure
        // shows — but a source keeping its disks privately is the reason there
        // is nothing to open. One end declaring it is not enough, and a cell
        // half-converted is exactly when somebody would find that out the hard
        // way.
        let guest = instance(InstanceState::Running, Some("node-a"));
        for (source, destination) in [(true, false), (false, true)] {
            let mut a = node("node-a", 16384, "0.1.0");
            let mut b = node("node-b", 16384, "0.1.0");
            a.status.shared_state = source;
            b.status.shared_state = destination;
            assert!(
                matches!(
                    may_migrate(&guest, &a, &b, MigrationMode::Live, &Default::default()),
                    Err(Refusal::RootDiskIsNotShared { .. })
                ),
                "source={source} destination={destination} was cleared"
            );
        }
    }

    /// Told to share is one thing, reaching the same directory another: a node
    /// without the mount has found a directory of its own there.
    #[test]
    fn the_directory_both_have_found_decides_and_not_the_setting() {
        let guest = instance(InstanceState::Running, Some("node-a"));
        let mut from_a_volume = guest.clone();
        from_a_volume.spec.boot_volume = "projects/p1/volumes/root".into();
        let cases = [
            ("one", "one", true),
            ("one", "another", false),
            ("one", "", false),
            ("", "one", false),
            ("", "", false),
        ];
        for (source, destination, reaches) in cases {
            let mut a = node("node-a", 16384, "0.1.0");
            let mut b = node("node-b", 16384, "0.1.0");
            a.status.shared_state_id = source.into();
            b.status.shared_state_id = destination.into();
            for mode in [MigrationMode::Live, MigrationMode::Reboot] {
                let may = |guest| may_migrate(guest, &a, &b, mode, &Default::default());
                let refused = matches!(may(&guest), Err(Refusal::RootDiskOutOfReach { .. }));
                assert_eq!(refused, !reaches, "{source:?} {destination:?} {mode:?}");
                assert_eq!(may(&guest).is_ok(), reaches);
                assert_eq!(may(&from_a_volume), Ok(()));
            }
            a.status.local_migration_targets = vec!["node-b".into()];
            a.status.shared_state = false;
            let copied = may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default());
            assert_eq!(copied, Ok(()), "a disk that is copied needs no reach");
        }
    }

    #[test]
    fn a_cell_that_shares_its_state_may_move_a_guest() {
        // The other direction, so the rule cannot be satisfied by refusing
        // everything: two nodes on one filesystem, and the move is on.
        let guest = instance(InstanceState::Running, Some("node-a"));
        let a = node("node-a", 16384, "0.1.0");
        let b = node("node-b", 16384, "0.1.0");
        assert!(a.status.shared_state && b.status.shared_state);
        assert_eq!(
            may_migrate(&guest, &a, &b, MigrationMode::Live, &Default::default()),
            Ok(())
        );
    }
    #[test]
    fn two_machines_with_different_processors_may_hand_a_guest_back_and_forth() {
        // Found on two real machines with different silicon: a live move was
        // refused because `horst` "presents a different cpu (lacks pti; adds
        // ibrs_enhanced)" — correctly. But `Reboot` was refused for the same
        // reason, and there it is wrong: the guest is stopped, started on the
        // destination, and reads the CPUID it is given there like any freshly
        // booted machine.
        //
        // Which made cold migration useless in exactly the fleet it is for.
        let mut guest = instance(InstanceState::Running, Some("node-a"));
        let a = node("node-a", 16384, "0.1.0");
        // What the guest was actually told at boot. Without it the question is a
        // different one — see `GuestCpuUnknown` below.
        let host = a.status.cpu.clone().unwrap();
        guest.status.cpu = Some(crate::cpu::GuestCpu {
            model: host.presents.clone(),
            arch: host.arch.clone(),
            flags: host.presented_flags.clone(),
        });
        let mut b = node("node-b", 16384, "0.1.0");
        // The destination *lacks* something the guest has been told about.
        // Adding a flag would be allowed and rightly so: a machine that can do
        // more than the guest was promised is a machine the guest runs on.
        let cpu = b.status.cpu.as_mut().unwrap();
        cpu.flags.remove("sse4_2");
        cpu.presented_flags.remove("sse4_2");

        assert!(
            matches!(
                may_migrate(&guest, &a, &b, MigrationMode::Live, &Default::default()),
                Err(Refusal::DestinationCpuIncompatible { .. })
            ),
            "a live move onto a different processor was allowed"
        );
        assert_eq!(
            may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default()),
            Ok(()),
            "a cold move was refused for a reason that only applies to a live one"
        );
    }

    #[test]
    fn a_cold_move_still_needs_the_disk_and_the_room() {
        // Everything upstream of the CPU still holds: a guest that arrives
        // somewhere without its disk or without room to run is a guest that
        // was stopped for nothing.
        let guest = instance(InstanceState::Running, Some("node-a"));
        let a = node("node-a", 16384, "0.1.0");
        let tiny = node("node-b", 256, "0.1.0");
        assert!(matches!(
            may_migrate(
                &guest,
                &a,
                &tiny,
                MigrationMode::Reboot,
                &Default::default()
            ),
            Err(Refusal::DestinationTooSmall { .. })
        ));
        let mut b = node("node-b", 16384, "0.1.0");
        b.status.shared_state_id = "another-directory".into();
        assert!(matches!(
            may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default()),
            Err(Refusal::RootDiskOutOfReach { .. })
        ));
    }

    #[test]
    fn a_guest_that_never_said_what_cpu_it_has_may_still_move_cold() {
        // `GuestCpuUnknown` exists because a live move cannot be shown safe
        // without knowing what the guest was told. A cold one does not need to
        // know: nothing is carried across.
        let mut guest = instance(InstanceState::Running, Some("node-a"));
        guest.status.cpu = None;
        let a = node("node-a", 16384, "0.1.0");
        let mut b = node("node-b", 16384, "0.1.0");
        // Two machines that are not indistinguishable, which is what a live move
        // needs when nobody recorded what the guest was told.
        let cpu = b.status.cpu.as_mut().unwrap();
        cpu.flags.remove("sse4_2");
        cpu.presented_flags.remove("sse4_2");
        assert!(matches!(
            may_migrate(&guest, &a, &b, MigrationMode::Live, &Default::default()),
            Err(Refusal::GuestCpuUnknown { .. })
        ));
        assert_eq!(
            may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default()),
            Ok(())
        );
    }

    #[test]
    fn a_cold_move_carries_a_device_holder_which_is_what_it_is_for() {
        // The refusal for a live move already says so: "move it with mode
        // Reboot, which stops the guest and gives it the destination's
        // devices". This is that sentence being true.
        let mut guest = instance(InstanceState::Running, Some("node-a"));
        guest.status.devices = vec!["0000:41:00.0".to_string()];
        let a = node("node-a", 16384, "0.1.0");
        let b = node("node-b", 16384, "0.1.0");
        assert!(matches!(
            may_migrate(&guest, &a, &b, MigrationMode::Live, &Default::default()),
            Err(Refusal::HoldsDevices { .. })
        ));
        assert_eq!(
            may_migrate(&guest, &a, &b, MigrationMode::Reboot, &Default::default()),
            Ok(())
        );
    }
}
