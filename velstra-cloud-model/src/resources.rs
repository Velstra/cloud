//! The objects the platform is made of.
//!
//! Every one is the same shape — `meta`, `spec`, `status` — and the shape is
//! the point: one reconcile loop, one API surface, one console rendering, and
//! no per-type special cases about what "in progress" means.
//!
//! Read the `status` types with invariant 2 in mind: none of them can express
//! "half way". `Instance.status.state` is what the node *sees* right now, and a
//! node that is mid-boot reports `Stopped` with a `Ready=Unknown` condition —
//! never `BOOTING`, because a `BOOTING` that outlives the controller that wrote
//! it is exactly the object an operator has to fix by hand.

use serde::{Deserialize, Serialize};

use crate::meta::{Condition, Meta, Timestamp};

/// One resource: what was asked for, and what is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resource<S, T> {
    pub meta: Meta,
    pub spec: S,
    pub status: T,
}

impl<S, T> Resource<S, T> {
    pub fn new(meta: Meta, spec: S, status: T) -> Self {
        Self { meta, spec, status }
    }
}

/// The half of ownership a **controller** writes: who this object was given to
/// — a node for an instance, a storage pool for a volume. Read by the access
/// rule so the assignee can make its first report on an object it has been
/// given but not yet claimed.
pub trait Assigned {
    fn assigned_owner(&self) -> Option<&str> {
        None
    }
}

/// Whether the world has caught up with the ask.
pub trait Observed {
    fn observed_generation(&self) -> u64;
    fn conditions(&self) -> &[Condition];
    /// Whoever owns this object's `status`, if it has been claimed.
    ///
    /// Usually a node; for a volume it is the storage pool holding its bytes.
    /// The rule does not care which — it cares that exactly one party writes.
    fn owner(&self) -> Option<&str>;

    /// True when this object has finished and is not going to change again.
    ///
    /// Almost nothing here is like that: a guest, a volume, a network is a
    /// standing ask, and one that disagrees with itself for an hour is a
    /// problem. An **operation** is not — it is the record of one request, and
    /// once it is done it is over, whether it succeeded or not.
    ///
    /// The distinction is not decorative. `divergence` reads `Ready=False` as
    /// "not ready", and the `stuck` alert fires on anything that has been so
    /// for a quarter of an hour. A create that was refused, or a delete whose
    /// target has since gone, is `Ready=False` for the whole day it is kept —
    /// so every failed request on a cell alerted, once, every pass, for
    /// twenty-four hours. Seen on our own cell: five of them, all from
    /// deliberately deleting test objects.
    fn settled(&self) -> bool {
        false
    }

    /// True when the object *is* the thing that reports on it.
    ///
    /// Two resources are like this, and for the same reason: nothing assigns a
    /// hypervisor to a hypervisor or a storage pool to a storage pool, so each
    /// one's owner is its own name. Without this the access rule — which asks
    /// the status who owns it — refuses every node's own capacity report, and a
    /// cell can never learn what it is made of. Found by running the layers
    /// together; each of them was individually right.
    fn self_owned(&self) -> bool {
        false
    }

    /// True when this kind's `status` is the platform's to write, because no
    /// agent will ever write it.
    ///
    /// The access rule's whole point is that exactly one party writes a status,
    /// and it enforces that by refusing every controller. On a kind no node is
    /// ever assigned, that refusal protects nothing and costs everything: there
    /// is no second writer to keep out, so the field ends up with **no** writer
    /// at all. `users.status.lastLogin` was such a field — the login path tried
    /// to record every sign-in and was refused every time, into a warning.
    ///
    /// Declared per type rather than read off a list of kinds, because the
    /// question is about the *shape* of the object — does anything own its
    /// status — and a type that answers yes here must answer `None` to
    /// [`Observed::owner`], which the test below checks.
    ///
    /// Note this is not the same question as
    /// [`crate::reconcile::nobody_reports_on`]. A controller reports on an image
    /// source: it says when it last looked and what it found, and an operator
    /// needs to see a source that cannot reach its checksums file. What is true
    /// of it is that no *agent* does.
    fn written_by_the_platform(&self) -> bool {
        false
    }
}

impl<S, T: Observed> Resource<S, T> {
    /// True when the agent has seen and acted on the current spec.
    pub fn converged(&self) -> bool {
        self.status.observed_generation() == self.meta.generation
    }

    /// How far behind the world is. This is the number the drift metric and the
    /// console's "still converging" both read, and there is exactly one of it.
    pub fn drift(&self) -> u64 {
        self.meta
            .generation
            .saturating_sub(self.status.observed_generation())
    }
}

/// "Keep a recent snapshot of this volume." See
/// [`crate::storage::SnapshotScheduleSpec`].
pub type SnapshotSchedule =
    Resource<crate::storage::SnapshotScheduleSpec, crate::storage::SnapshotScheduleStatus>;

impl Observed for crate::storage::SnapshotScheduleStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        // Nothing owns an intention. What it caused is a set of snapshots,
        // each owned by the pool that holds it.
        None
    }
}

impl Assigned for crate::storage::SnapshotScheduleSpec {}

// ---- captures ------------------------------------------------------------

/// "Make an image out of this guest." See [`crate::capture`].
pub type Capture = Resource<crate::capture::CaptureSpec, crate::capture::CaptureStatus>;
pub type UsageRecord = Resource<crate::usage::UsageRecordSpec, crate::usage::UsageRecordStatus>;
pub type ConsoleSession =
    Resource<crate::console::ConsoleSessionSpec, crate::console::ConsoleSessionStatus>;
pub type ImageSource = Resource<crate::images::ImageSourceSpec, crate::images::ImageSourceStatus>;

impl Observed for crate::capture::CaptureStatus {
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

impl Observed for crate::images::ImageSourceStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    /// The image controller, which is a controller and not an agent — nothing
    /// assigns a source to a machine, and what it reports is the result of
    /// asking the network a question, not of running anything.
    fn owner(&self) -> Option<&str> {
        None
    }
    fn written_by_the_platform(&self) -> bool {
        true
    }
}

impl Assigned for crate::images::ImageSourceSpec {}

impl Observed for crate::usage::UsageRecordStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    /// Nobody. A reading is a fact about a moment that has passed; there is no
    /// party that runs it and nothing to report.
    fn owner(&self) -> Option<&str> {
        None
    }
}

impl Observed for crate::console::ConsoleSessionStatus {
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

impl Assigned for crate::usage::UsageRecordSpec {
    /// Nobody. A reading is written once by the controller and belongs to no
    /// agent afterwards — there is nothing left to run.
    fn assigned_owner(&self) -> Option<&str> {
        None
    }
}

impl Assigned for crate::console::ConsoleSessionSpec {
    fn assigned_owner(&self) -> Option<&str> {
        // Only the machine holding the guest has its serial socket.
        (!self.node.is_empty()).then_some(self.node.as_str())
    }
}

impl Assigned for crate::capture::CaptureSpec {
    fn assigned_owner(&self) -> Option<&str> {
        // Only the machine with the disk can copy it.
        (!self.node.is_empty()).then_some(self.node.as_str())
    }
}

impl Assigned for crate::maintenance::MaintenanceWindowSpec {
    fn assigned_owner(&self) -> Option<&str> {
        // Nobody, and deliberately not the node it is about. Assigning it to
        // the node would let that node's agent write the window that governs
        // it — a machine deciding when it is allowed to be out of service.
        // Whether it is open is arithmetic, and there is nothing here to claim.
        None
    }
}

// ---- audit ---------------------------------------------------------------

/// One thing that was refused, or one session that began or ended.
///
/// Cell-scoped, and read by cell operators only — a tenant who could read this
/// would learn the names of projects and people that are not theirs, which is
/// the opposite of what an audit trail is for.
pub type AuditRecord = Resource<crate::audit::AuditSpec, crate::audit::AuditStatus>;

impl Observed for crate::audit::AuditStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        // Nothing owns a record of something that already happened. It is
        // written once and never reported on.
        None
    }
}

impl Assigned for crate::audit::AuditSpec {}

// ---- backups -------------------------------------------------------------

/// A place backups are kept, and the agent that reports on it.
pub type BackupTarget =
    Resource<crate::backup::BackupTargetSpec, crate::backup::BackupTargetStatus>;

/// One copy of one volume, at one moment, on one target.
pub type Backup = Resource<crate::backup::BackupSpec, crate::backup::BackupStatus>;

/// "Keep a copy of this volume on that target, no older than this."
pub type BackupSchedule =
    Resource<crate::backup::BackupScheduleSpec, crate::backup::BackupScheduleStatus>;

impl Observed for crate::backup::BackupTargetStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        self.agent.as_deref()
    }
}

impl Observed for crate::backup::BackupStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        self.agent.as_deref()
    }
}

impl Observed for crate::backup::BackupScheduleStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        // Nothing owns a schedule: it is an intention, not a thing an agent
        // holds. What it *caused* is a set of backups, each owned by whoever
        // made it.
        None
    }
}

impl Assigned for crate::backup::BackupTargetSpec {
    fn assigned_owner(&self) -> Option<&str> {
        // Named by an operator, never claimed. A target assigned to nobody is
        // one any agent could grab, and "an agent may only report on what it
        // was given" is the rule that makes a node token a boundary rather
        // than a formality.
        (!self.agent.is_empty()).then_some(self.agent.as_str())
    }
}

impl Assigned for crate::backup::BackupSpec {
    fn assigned_owner(&self) -> Option<&str> {
        // The pool holding the source reads the bytes, so it is the party with
        // something to report — exactly as a snapshot is assigned to its pool.
        (!self.pool.is_empty()).then_some(self.pool.as_str())
    }
}

impl Assigned for crate::backup::BackupScheduleSpec {}

// ---- device class --------------------------------------------------------

/// A named set of interchangeable PCI devices, across the whole cell.
///
/// A cell-scoped resource rather than a project one: the hardware belongs to
/// the cell, and a class defined per project would be a different name for the
/// same silicon in every tenancy. What a project controls is how many it may
/// hold ([`Quota::devices`]), not what they are called.
pub type DeviceClass = Resource<crate::pci::DeviceClassSpec, DeviceClassStatus>;

/// A machine that has announced itself to a cell and is waiting to be let in.
///
/// Cell-scoped, like the node it becomes. Not project-scoped and never will
/// be: hardware belongs to the cell, and a tenant who could approve a machine
/// into it would be a tenant who could add themselves a hypervisor.
pub type Enrollment =
    Resource<crate::enrollment::EnrollmentSpec, crate::enrollment::EnrollmentStatus>;

impl Observed for crate::enrollment::EnrollmentStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        // Nobody, and this is the unusual one: what is on this status came
        // from the *machine*, at the announce, before it had any credential at
        // all. There is no agent to name as its owner because the thing it
        // describes is not yet part of the cell — which is the whole point of
        // the object.
        None
    }
    fn written_by_the_platform(&self) -> bool {
        // So the API may write it, which is the only way this object can
        // exist. An announcement arrives from something with no credential, so
        // the API records it on the machine's behalf; the access rule refuses
        // every controller's status write unless the kind says no agent will
        // ever make one. Nothing does here — an enrolment is over before there
        // is an agent to assign.
        true
    }
}

impl Assigned for crate::enrollment::EnrollmentSpec {}

/// A stretch of time in which one node is out of service.
///
/// Cell-scoped, like the node it is about. Nothing writes its status: whether
/// it is upcoming, open or over is arithmetic on the clock, and a stored copy
/// of that would be right only while somebody was awake to write it.
pub type MaintenanceWindow = Resource<
    crate::maintenance::MaintenanceWindowSpec,
    crate::maintenance::MaintenanceWindowStatus,
>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DeviceClassStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
}

impl Observed for crate::maintenance::MaintenanceWindowStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        // Nobody. A window is a declaration about a stretch of time; whether it
        // is open is arithmetic on the clock, so there is nothing here for an
        // agent to report and nothing for it to claim.
        None
    }
}

impl Observed for DeviceClassStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        // Nothing owns a class: it is a definition, not a thing a node holds.
        // How many of its members exist and where is computed from the node
        // reports, never stored here — an aggregate is not a fact anybody owns.
        None
    }
}

impl Assigned for crate::pci::DeviceClassSpec {}

/// A build a cell can move to, and where to get it.
///
/// Cell-scoped: what the cell's machines run is the cell's, and a tenant who
/// could name a channel would be a tenant who could put their own build on
/// every hypervisor. See `docs/upgrading.md`.
pub type Release = Resource<crate::release::ReleaseSpec, crate::release::ReleaseStatus>;

impl Observed for crate::release::ReleaseStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
    fn written_by_the_platform(&self) -> bool {
        // The release controller reads the channel and writes what it found;
        // no agent ever reports on a release.
        true
    }
}

impl Assigned for crate::release::ReleaseSpec {}

/// Moving the cell's machines to a release, one at a time.
///
/// Cell-scoped, for the same reason a release is.
pub type Rollout = Resource<crate::rollout::RolloutSpec, crate::rollout::RolloutStatus>;

impl Observed for crate::rollout::RolloutStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
    fn written_by_the_platform(&self) -> bool {
        // The rollout controller's, and nobody else's: the machines report on
        // their own nodes, and the rollout reads those.
        true
    }
}

impl Assigned for crate::rollout::RolloutSpec {}

// ---- flavors -------------------------------------------------------------

/// A named machine size, offered by the cell.
///
/// What every large provider sells: a guest is a `m1.small`, not a
/// hand-entered triple of numbers. The sizes are the operator's to define —
/// capacity planning only works when the shapes that land on the fleet are
/// the shapes it was bought for — and a tenant picks one by name. Whether a
/// project may *also* size a guest by hand is that project's policy
/// ([`ProjectPolicy::custom_sizes`]), so the flexible arrangement stays
/// possible without being the default sold to everybody.
pub type Flavor = Resource<FlavorSpec, FlavorStatus>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FlavorSpec {
    pub vcpus: u32,
    pub memory_mib: u64,
    /// The root disk a guest of this size gets. Part of the flavor rather than
    /// a separate ask, because "how big is an m1.small" has one answer.
    pub root_disk_gib: u64,
    /// A sentence for the picker — "burstable, for dev boxes" — not a second
    /// name. Empty is fine; the numbers already say most of it.
    #[serde(default)]
    pub description: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FlavorStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
}

impl Observed for FlavorStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        // A definition, like a device class: nothing runs one, nothing owns one.
        None
    }
}

impl Assigned for FlavorSpec {}

// ---- bgp -----------------------------------------------------------------

/// One BGP session from one gateway machine to one router outside the cell.
///
/// This is how the cell's public prefixes become reachable at all: a firewall
/// or router in front of the cell learns them over BGP instead of somebody
/// typing static routes into it. The operator writes the session — which
/// machine speaks, to whom, as which AS — and the gateway's agent programs the
/// host's routing daemon and reports what the far end made of it. What gets
/// announced is not listed here: it is derived — every external subnet, and a
/// host route for every floating address a gateway answers for — because an
/// announcement list somebody maintains by hand goes stale the day the second
/// address is minted.
pub type BgpPeer = Resource<BgpPeerSpec, BgpPeerStatus>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BgpPeerSpec {
    /// The far end — `10.10.10.1`, or a v6 address.
    pub peer: String,
    pub peer_as: u32,
    pub local_as: u32,
    /// The machine that speaks. Named, not discovered: one session is one
    /// speaker, and the access rule ("the assignee may claim") hangs off it
    /// exactly as a port's does off its node.
    pub node: String,
    /// A sentence for the board — "edge firewall, rack 3".
    #[serde(default)]
    pub description: String,
    /// TCP-MD5 on the session (RFC 2385), the same string on both ends.
    ///
    /// Most firewalls in front of a cell will not bring a session up without
    /// one, and an operator who cannot set it here sets it in FRR by hand —
    /// where the next render of the file takes it away again. Stored on the
    /// spec because this collection is the cell's own: a tenant never reads a
    /// `bgp-peers` object, so there is nobody to hide it from who is not
    /// already allowed to write it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// How many hops away the far end is, when it is not on the wire.
    ///
    /// An eBGP session assumes its neighbour is directly connected and refuses
    /// one that is not (TTL 1). A firewall one router further along — the
    /// ordinary shape when the gateway sits behind a switch's SVI — needs this
    /// set to the distance, and there is nothing a person can do about it in
    /// the objects otherwise. Absent means directly connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multihop: Option<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BgpPeerStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// Which machine actually holds the session — the agent's claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// The far end's answer, in the daemon's own word: `Established`, `Active`,
    /// `Idle`, … — reported verbatim because inventing a vocabulary over BGP's
    /// would leave an operator translating back at three in the morning.
    #[serde(default)]
    pub session: String,
    /// How many prefixes this machine is announcing on the session.
    #[serde(default)]
    pub announced: u32,
}

impl Observed for BgpPeerStatus {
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

impl Assigned for BgpPeerSpec {
    fn assigned_owner(&self) -> Option<&str> {
        (!self.node.is_empty()).then_some(self.node.as_str())
    }
}

// ---- project -------------------------------------------------------------

/// What a project may reach for, decided per project by whoever runs the cell.
///
/// ## Why this exists
///
/// A quota says *how much*. This says *what kind* — and the difference is what
/// separates a platform one company runs for itself from one a provider runs
/// for customers. Most of what a hypervisor can do is not something every
/// tenant should be able to ask for: a guest on the machine's own bridge is
/// past every rule this platform has, a passed-through GPU is a piece of the
/// host handed to one guest, and a public address is a claim on somebody else's
/// address space.
///
/// Until this existed, each of those was answered the same way everywhere:
/// **cell operator or nobody**. That is right for a cell with one tenant and
/// useless for a provider, where the answer differs per customer — this one
/// bought bare-metal networking, that one did not — and where handing out cell
/// operator to grant it would hand out everything else with it.
///
/// ## A new project is closed; yesterday's project is not
///
/// Two different questions, and conflating them would break a running cell.
///
/// [`Default`] is the **closed** policy: no bridges, no passthrough, no public
/// addresses. That is what a project created today gets — the API writes it
/// explicitly — and it is what a project that cannot be read answers with,
/// because a permission question whose input is missing must not resolve to
/// yes.
///
/// What serde fills in for a **missing field** is the opposite, and deliberately
/// so. A project stored before this type existed carries no policy at all, and
/// reading it as closed would take away, on the next upgrade and with no
/// operator involved, capabilities its tenants already had and were using.
/// Yesterday's object has to keep meaning what it meant. So an absent field
/// reads as "as before" — open — and every project written since carries the
/// answer explicitly.
///
/// Opening something for a new project is therefore a deliberate act by the
/// cell, recorded on the project, and visible to everybody who can read it.
///
/// A cell operator is not bound by any of it — they are the provider, and a
/// policy that could stop them would be a cell nobody can repair.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectPolicy {
    /// Bridges on the nodes that this project's networks may be put on.
    ///
    /// Empty — the default — means none: this project gets logical networks,
    /// whose addresses the platform allocates and whose segments it carries.
    /// Naming one here lets the project's own admins put a network on it, which
    /// is the "just put this VM on our VLAN" that a colocation customer buys
    /// and a shared-hosting customer must never have.
    ///
    /// Named bridges rather than a boolean, because "may use host bridges" is
    /// not a thing anybody means: what they mean is *this* VLAN, the one that
    /// customer's cage is on.
    /// No `skip_serializing_if`: an empty list is an **answer** here — "this
    /// project gets no host bridges" — and a field left out of the document is
    /// one that reads back as "as before" on the next upgrade.
    #[serde(default)]
    pub host_bridges: Vec<String>,
    /// Whether guests here may be given a piece of the host — a GPU, a NIC.
    ///
    /// A passed-through device is a physical thing one guest holds and no other
    /// guest can have, and a tenant who could ask for one could empty a node of
    /// the hardware everybody else was scheduled against.
    #[serde(default = "as_before")]
    pub device_passthrough: bool,
    /// Whether this project may hold addresses the world can reach.
    ///
    /// A claim on address space the cell was given by whoever is above it, and
    /// therefore not self-service: a tenant who could mint public addresses
    /// could exhaust the pool every other tenant is waiting on.
    #[serde(default = "as_before")]
    pub floating_ips: bool,
    /// Whether guests here may be sized by hand instead of by flavor.
    ///
    /// Only asked once the cell *has* flavors: a cell that never defined any
    /// has no menu to hold anybody to, and refusing every size then would be a
    /// cell where nothing can be made. With flavors defined, the closed answer
    /// is the sold one — a tenant picks from the menu, and the operator's
    /// capacity planning holds — and opening it for a project is the same
    /// deliberate act as opening floating IPs.
    #[serde(default = "as_before")]
    pub custom_sizes: bool,
}

/// What a field that is not in the document meant before the field existed.
///
/// True, because it did: a cell running yesterday let every project ask for
/// these, and an upgrade that quietly stopped it would be an outage nobody
/// asked for. Only ever used by serde, and never by [`Default`], which answers
/// the other question — see the type's own note.
fn as_before() -> bool {
    true
}

/// What a project with no policy at all meant before the field existed.
///
/// Everything its tenants could already ask for, because they could: a cell
/// running yesterday allowed passthrough and public addresses in every project,
/// and an upgrade that silently stopped it would be an outage nobody asked for.
/// Host bridges are empty because nothing had them — there was no such thing.
fn policy_as_before() -> ProjectPolicy {
    ProjectPolicy {
        host_bridges: Vec::new(),
        device_passthrough: true,
        floating_ips: true,
        custom_sizes: true,
    }
}

impl Default for ProjectPolicy {
    /// The closed policy: what a project created today gets, and what a project
    /// that could not be read answers with.
    fn default() -> Self {
        Self {
            host_bridges: Vec::new(),
            device_passthrough: false,
            floating_ips: false,
            custom_sizes: false,
        }
    }
}

impl ProjectPolicy {
    /// Whether a network in this project may name `bridge`.
    ///
    /// An empty name is the ordinary case — a logical network — and is always
    /// allowed; there is nothing being asked for.
    pub fn may_use_bridge(&self, bridge: &str) -> bool {
        bridge.is_empty() || self.host_bridges.iter().any(|b| b == bridge)
    }
}

/// The IAM and quota anchor. Everything chargeable hangs under one.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectSpec {
    pub display_name: String,
    /// `organizations/o1` or `folders/f2` — the parent policies are inherited
    /// from, kept as a name so the hierarchy is walked, not guessed.
    pub parent: String,
    pub quota: Quota,
    /// What this project is allowed to reach for. The cell operator's to set,
    /// and the tenant's to work within. See [`ProjectPolicy`].
    ///
    /// The default here is **not** `ProjectPolicy::default()`, and the
    /// difference is the whole of the upgrade story. A project stored before
    /// this field existed has no `policy` key at all, so this is what it reads
    /// as — and reading it as the closed policy would take away, on the next
    /// upgrade and with no operator involved, capabilities its tenants already
    /// had. The per-field defaults inside `ProjectPolicy` cover the narrower
    /// case of a policy object that is present and missing a field; this covers
    /// the object being absent entirely, which is every project that predates
    /// it.
    ///
    /// A project created today does not go through here: it is built from
    /// `ProjectSpec::default()`, which uses `ProjectPolicy::default()` and is
    /// closed.
    #[serde(default = "policy_as_before")]
    pub policy: ProjectPolicy,
    /// Who may do what inside this project.
    ///
    /// Here rather than in a collection of its own because a project **is** the
    /// unit of tenancy: everything the bindings govern is under this name, and a
    /// policy object one indirection away is one more thing that can be deleted
    /// while what it protects stays.
    ///
    /// Empty means nobody but a cell operator, which is the safe direction and
    /// the state a freshly created project is in: whoever created it grants
    /// themselves, deliberately, rather than being granted by a default nobody
    /// chose. See [`crate::authz`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bindings: Vec<crate::authz::Binding>,

    /// Which cell this project's resources live in.
    ///
    /// **Not the same thing as `meta.placement.cell`, and the difference is the
    /// whole of cell routing.** `placement` says which store holds *this copy of
    /// this object* — it is checked on every decode, so an object read out of
    /// cell-1's key space that claims cell-2 is refused. Projects are global:
    /// every cell holds a copy of every project, and each copy is correctly
    /// stamped with the cell whose store it sits in. So `placement` cannot say
    /// where a project's *instances* go — it says where the project record is.
    ///
    /// This field says that, and it is what a router resolves: a request naming
    /// `projects/p1/instances/i1` is routed by looking up `p1` and reading this,
    /// which makes routing a lookup on the first two segments of a name and
    /// never deeper. See [`crate::routing`].
    ///
    /// Empty means "wherever it is being read", which is what every project
    /// written before routing existed means and what a single-cell installation
    /// goes on meaning. Resolved rather than defaulted at rest, so a one-cell
    /// deployment never has to name its cell for anything to work.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cell: String,
}

/// How much of a guest's console output travels on its status.
///
/// Eight kibibytes: enough for a kernel panic with its trace, a bootloader
/// giving up, or cloud-init's last complaint — the three things anybody reads
/// this for — and small enough that a cell full of watched guests does not
/// turn its store into a log shipper.
pub const CONSOLE_TAIL_BYTES: usize = 8 * 1024;

/// Limits, counted rather than reserved. A reservation that is not released on
/// a crash is a quota that shrinks over time; a count is recomputed from what
/// exists and cannot drift.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Quota {
    pub instances: u32,
    pub vcpus: u32,
    pub memory_mib: u64,
    /// A count of volume objects, distinct from `volume_gib`: a project can be
    /// held to a number of volumes as well as a number of gibibytes, and the two
    /// answer different worries — one is per-volume overhead, the other is
    /// capacity. Both are counted from what exists, never tracked as a running
    /// total.
    pub volumes: u32,
    pub volume_gib: u64,
    /// A count of floating IP objects a project may hold. An address that
    /// outlives the machine answering on it is a scarce, externally-routable
    /// resource, so it is one a cell operator wants to be able to cap.
    pub floating_ips: u32,
    /// A count of load balancer objects a project may hold. Each one takes an
    /// address out of a subnet and a set of datapath map entries on every
    /// ingress host, so it is capped the way a floating IP is. `default` so a
    /// quota stored before the field existed still reads back.
    #[serde(default)]
    pub load_balancers: u32,
    /// A count of passed-through PCI devices a project may hold.
    ///
    /// Capped for the plainest reason of all: each one is a piece of hardware
    /// that exists once and cannot be oversubscribed, so without a cap one
    /// project can take every accelerator in the cell. Counted from what
    /// exists, like every other dimension here.
    #[serde(default)]
    pub devices: u32,
    /// A count of snapshot objects, and the gibibytes they hold.
    ///
    /// Snapshots were the one thing a project could make without limit. They
    /// are cheap to ask for — one call, no scheduling, no address — and they
    /// occupy a pool for as long as they exist, so an automated schedule with
    /// nobody watching it is the ordinary way a cell fills up. Two dimensions
    /// for the same reason volumes have two: a thousand tiny snapshots and one
    /// enormous one are different problems.
    ///
    /// The gibibytes come from each snapshot's *status*, because how much a
    /// snapshot actually occupies is the pool's answer and not the asker's.
    /// A snapshot that has not been taken yet therefore counts as nothing,
    /// which is honest: nothing has been written.
    #[serde(default)]
    pub snapshots: u32,
    #[serde(default)]
    pub snapshot_gib: u64,
    /// The same, for backups. Separate from snapshots because they live
    /// somewhere else — a backup target rather than the pool — and an operator
    /// capping one is usually not capping the other.
    #[serde(default)]
    pub backups: u32,
    #[serde(default)]
    pub backup_gib: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// What is actually in use, from counting the objects — never decremented
    /// by hand.
    pub used: Quota,
}

impl Observed for ProjectStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
}

pub type Project = Resource<ProjectSpec, ProjectStatus>;

// ---- node ----------------------------------------------------------------

/// A machine in the cell. Its `spec` is what an operator decides about it
/// (which services it runs, may it take work, is it being drained); its
/// `status` is what its agent reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeRole {
    /// Runs the API and controllers. Membership itself remains reconciled by
    /// the control-plane deployment, never by a node token.
    ControlPlane,
    /// Runs guests and may become a placement or migration destination.
    Compute,
    /// Hosts storage services for the cell.
    Storage,
}

impl NodeRole {
    pub const ALL: [Self; 3] = [Self::ControlPlane, Self::Compute, Self::Storage];
}

/// A machine in the cell. Its `spec` is what an operator decides about it
/// (which services it runs, may it take work, is it being drained); its
/// `status` is what its agent reports.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeSpec {
    /// The services this machine is meant to run.
    ///
    /// An absent list is a node written before roles existed. Those nodes were
    /// all hypervisors, so it deliberately retains the Compute meaning rather
    /// than making an upgrade drain a working fleet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<NodeRole>,
    /// False drains the node: nothing new is placed, what runs keeps running.
    /// Draining is a spec change, not a command, so a controller restart cannot
    /// lose it half way.
    pub schedulable: bool,
    /// Move what is already running here, somewhere else.
    ///
    /// Separate from `schedulable`, and the pair is deliberate: draining says
    /// "nothing new", evacuating says "and none of the old either". They are
    /// different intentions and an operator taking a machine out for an hour
    /// wants the first without the second.
    ///
    /// A desired state, not a command — "there should be no guests here". A
    /// controller creates one migration per guest that can move, and a guest
    /// that cannot stays where it is with the reason answerable at
    /// `:explainMaintenance`. Turning it off stops further moves; it does not
    /// bring anything back.
    #[serde(default)]
    pub evacuate: bool,
    #[serde(default)]
    pub labels: Vec<String>,
    /// How long this node may fail to report before it stops its own guests.
    ///
    /// Zero — the default — means it does not, and a node that does not stop
    /// its own guests is **never recovered from**: "unreachable" and "stopped"
    /// are different statements, and acting on the first as though it were the
    /// second is how two guests come to write to one volume.
    ///
    /// Set it, and the node runs its own deadline against its own clock,
    /// needing nothing from anybody — which is the situation this is for. The
    /// control plane then waits longer still. See [`crate::ha`].
    #[serde(default)]
    pub fence_after_s: u32,
    /// How many vCPUs this node may hand out per real core.
    ///
    /// `0` — the default — means one for one: every vCPU a guest was promised
    /// has a core of its own. That is the safe reading of a zero and it is the
    /// same convention a quota uses, so a node stored before this field existed
    /// behaves exactly as it did.
    ///
    /// ## Why only the processor
    ///
    /// A processor can be *shared*: two guests that both want a core get one
    /// each in turn, and the cost of being wrong is that they run slowly. That
    /// is a trade an operator makes on purpose, and it is how nearly every
    /// hypervisor fleet in the world is run — a machine idles most of the day.
    ///
    /// Memory cannot be shared that way. A guest promised 8 GiB and handed 4
    /// does not run slowly; it is killed, or it kills its neighbour, and the
    /// operator finds out from a guest that has vanished. So there is
    /// deliberately **no memory ratio here**, and there should not be one until
    /// this platform can hand a guest back the page it lent out — which means
    /// ballooning, and which is a feature, not a number.
    ///
    /// ## Where it applies
    ///
    /// Placement only, and nowhere else. Nothing about the guest changes: it is
    /// still given the vCPUs it asked for, and the hypervisor still schedules
    /// them. What changes is how many the cell believes a node has room for.
    #[serde(default)]
    pub vcpu_overcommit: u32,
    /// This machine carries traffic between the cell and the world.
    ///
    /// What it means concretely: a public address whose network says
    /// `FromGateway` is announced from here, and packets for it reach the guest
    /// over the overlay. Several machines may carry it — the upstream sees them
    /// as equal next hops — and a cell with none simply cannot use that mode,
    /// which is refused by name rather than silently doing nothing.
    ///
    /// Not the same as being a hypervisor. A gateway may hold guests and
    /// usually does; a cell may also keep two machines that do nothing else.
    #[serde(default)]
    pub gateway: bool,
    /// The CPU this node presents to guests, if it has been told to present
    /// something other than its own.
    ///
    /// Declared here, on the node, rather than as a resource with a label
    /// selector. The selector version reads better on paper and behaves worse:
    /// a machine added later would silently join an aggregate because of a
    /// label somebody set for another reason, and quietly deciding what
    /// processor a new machine offers is not a decision to make on an
    /// operator's behalf. Declaring it per node keeps one writer per object —
    /// the operator — and needs no controller.
    ///
    /// The cost is that a new node does not join an aggregate by itself. That
    /// is paid back by [`crate::cpu::advise`], which says so out loud rather
    /// than leaving it to be noticed.
    ///
    /// **A change here governs guests started after it.** Guests already
    /// running keep the CPU they booted with until they are restarted — see
    /// the invariant on [`crate::cpu`] — so lowering a baseline over a running
    /// fleet does not move anybody; it means the fleet adopts it as guests
    /// come and go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_baseline: Option<crate::cpu::CpuLevel>,
    /// What this machine should run, when that is not what it runs: set by a
    /// rollout, or by hand for one machine. The agent fetches it from its own
    /// cell, verifies it, applies it the way its kind is applied, reboots or
    /// restarts, and reports `status.installed` again. Cleared by the rollout
    /// once the machine is back. See `docs/upgrading.md`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wanted: Option<crate::release::Wanted>,
}

impl NodeSpec {
    /// Whether this object may ever host a guest.
    pub fn runs_guests(&self) -> bool {
        self.roles.is_empty() || self.roles.contains(&NodeRole::Compute)
    }
}

/// The condition a node says with that its hypervisor starts guests, or does not.
pub const GUESTS_CAN_START: &str = "GuestsCanStart";

impl NodeStatus {
    /// Whether this node said that it starts no guest and takes none over.
    ///
    /// The ones it has keep running, so it is still `Ready`. A node that says
    /// nothing about it has an earlier agent, which starts whatever it is given.
    pub fn starts_no_guests(&self) -> bool {
        crate::meta::condition(&self.conditions, GUESTS_CAN_START)
            .is_some_and(|c| c.status == crate::ConditionStatus::False)
    }
}

/// A network a machine is on, and the interface that leads there. A range it only keeps
/// free of guests has none.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct HostNetwork {
    pub interface: String,
    /// As `10.0.0.0/24`.
    pub range: String,
}

impl NodeStatus {
    /// The addresses at which the cell reaches this node, as far as they are written
    /// as addresses.
    pub fn addresses(&self) -> impl Iterator<Item = std::net::IpAddr> + '_ {
        let console = self.console_endpoint.parse::<std::net::SocketAddr>();
        let told = self.reached_at.iter().filter_map(|at| at.parse().ok());
        told.chain(console.ok().map(|at| at.ip()))
    }

    /// Whether this node is on such a network with an interface. What it only keeps
    /// free is not counted.
    pub fn has_an_interface_on(&self, range: &crate::network::Cidr) -> bool {
        self.host_networks
            .iter()
            .filter(|network| !network.interface.is_empty())
            .filter_map(|network| crate::network::Cidr::parse(&network.range).ok())
            .any(|network| network.overlaps(range))
    }

    /// Whether this node is on a network that overlaps this range.
    pub fn is_on(&self, range: &crate::network::Cidr) -> bool {
        self.host_networks
            .iter()
            .filter_map(|network| crate::network::Cidr::parse(&network.range).ok())
            .any(|network| network.overlaps(range))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    pub capacity: Capacity,
    /// What the agent sees in use on itself. The scheduler reads this rather
    /// than a placement table it maintains, because a table drifts and a report
    /// cannot.
    pub allocated: Capacity,
    pub agent_version: String,
    pub last_heartbeat: Timestamp,
    /// Where this node answers a console attach, as `host:port`.
    ///
    /// Reported rather than configured centrally, for the same reason capacity
    /// is: only the machine knows what it actually bound, and a table saying
    /// otherwise is a table that drifts. Empty means this node serves no
    /// console — which is a real answer, and the API says so rather than
    /// offering a button that leads nowhere.
    ///
    /// It is an address the **API** reaches, never a browser: a tenant's browser
    /// has no business on the machines a cell is made of.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub console_endpoint: String,
    /// Whether this node's guests keep their root disks somewhere every node in
    /// the cell can reach.
    ///
    /// Reported by the agent, from what it was told, because nothing on a
    /// machine can work out whether `/var/lib/velstra` is a local filesystem or
    /// an NFS mount every other node has too — the same reason
    /// `--migration-address` is stated rather than guessed at.
    ///
    /// **It is what makes moving a guest possible at all.** A live migration
    /// transfers memory; it does not transfer disks. A guest whose root disk is
    /// a file on the machine it is running on cannot arrive anywhere, and
    /// nothing in this platform copies one — the destination's receiver refuses
    /// to start with `has no root disk on this node`, once a pass, for ever.
    /// Found by standing two nodes up and asking for a move.
    ///
    /// False by default, which is the safe direction and the true one for every
    /// cell installed by `quickstart`: the state directory is local. A migration
    /// is then refused with a sentence saying so, rather than accepted and left
    /// to hang.
    #[serde(default)]
    pub shared_state: bool,
    /// Which directory that is: what an agent with `--shared-state` finds written in
    /// it, or writes there if it is the first. Two nodes with the same one reach the
    /// same disks. A node where the storage is not mounted finds another one.
    ///
    /// Empty when the node shares nothing, or cannot read it at the moment.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub shared_state_id: String,
    /// Explicit SSH destinations available for cold local-root-disk transfers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub local_migration_targets: Vec<String>,
    /// Which virtual machine monitor this node runs its guests under.
    ///
    /// `qemu` or `cloud-hypervisor`, reported rather than configured from here:
    /// it is chosen with `--vmm` when the agent starts, because the two differ
    /// in device passthrough and in what a live migration means, and that is a
    /// property of the machine and not of one guest.
    ///
    /// It was not reported at all, so an operator could not see what a node ran
    /// — not in the console, not over the API, nowhere. Choosing between them
    /// was possible and knowing which you had was not.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub vmm: String,
    /// The release of that hypervisor and the machine types it has. Absent when
    /// it could not be asked, and then no running guest is sent here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypervisor: Option<crate::hypervisor::NodeHypervisor>,
    /// What carries this node's guests' traffic: `tap`, `local-network`,
    /// `fabric` or `fake`.
    ///
    /// Reported for exactly the reason the VMM above is, and the consequence is
    /// sharper. `tap` — the default when nothing is said — gives a guest a wire
    /// **that leads nowhere**: it is the right answer on a node whose fabric
    /// carries the segment, and a silent dead end on one without. A guest there
    /// has an address, a gateway that answers nothing, and no way off its own
    /// machine. Nothing anywhere said which of the two a node was.
    ///
    /// Found on a live cell: `node.env` named no datapath, so every node
    /// defaulted to a bare tap, and the reason guests could not reach the
    /// internet was a setting nobody had been asked about.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub datapath: String,
    /// Whether the console stream between the API and this node is private.
    ///
    /// A console carries a serial line: the bytes a guest writes and the bytes
    /// an operator types, which is very often a root password. The API's own
    /// port has spoken TLS from the start; this hop behind it went in the clear
    /// across whatever network a cell's machines share, and a passive listener
    /// there got something immediately useful.
    ///
    /// Reported rather than assumed, and reported *false* by default, because
    /// the point of the field is the case where it is false: it is what makes
    /// the API connect with `wss://` when it can, and what lets a console
    /// screen say so before somebody types a password into it.
    #[serde(default)]
    pub console_tls: bool,
    /// Load balancers this node is answering for, by resource name.
    ///
    /// Only the local datapath fills this in: a cell with a fabric has its
    /// balancers programmed there, and a node that also answered would be a
    /// second thing holding one address.
    ///
    /// It is how a balancer on a fabric-less cell can say anything true about
    /// itself at all. Nobody owns a `LoadBalancer`'s status — balancing happens
    /// wherever the packet arrives — so the controller writes it, and on such a
    /// cell the controller has no way of knowing what happened. Each node
    /// saying what it serves is the same shape as `images`: an aggregate
    /// computed from what the machines report, never a list any one of them
    /// maintains.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub balancers: Vec<String>,
    /// The networks this node is on itself, on one that is its guests' first
    /// hop. Its guests' own are not among them.
    ///
    /// There a subnet is a bridge and a route in the routing table the node's own
    /// networks are in, so no guest is sent to a node on whose networks its range
    /// is. Empty where that is nobody's problem, and while it is not known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_networks: Vec<HostNetwork>,
    /// Where the other machines of the cell reach this one: for a guest that moves
    /// here, and through the tunnels of a fabric.
    ///
    /// What the node was told, for the reason `shared_state` is. No guest, balancer or
    /// public address may be one of these: the machines would lose each other.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reached_at: Vec<String>,
    /// The guests that are not this node's and of which it still has a root disk after a
    /// cold move: the old one of a guest that has left, or the copy of one that did not
    /// come. It is named until it is gone. See [`crate::migration_record`].
    ///
    /// And the guests that are this node's, and have a file in the place of their root disk
    /// that is not known to be it. See [`crate::disk_id`].
    ///
    /// And `<guest> (<file>)` for each file that a cold move to here has found in the place
    /// of the disk and set aside.
    ///
    /// `None` from a node that has not looked yet, cannot tell, or is too old to: that is
    /// not "none are left".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_disks: Option<Vec<String>>,
    /// Images this node is fetching right now, by the name the bytes are filed
    /// under. See [`nodes_fetching`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fetching: Vec<String>,
    /// Block devices this node can see, and what each is being used for.
    ///
    /// Here for the same reason `images` is: it is one node's observation of its
    /// own hardware, which nobody else can make. The console reads it to offer
    /// disks for a Ceph OSD, and
    /// [`ceph::may_consume`](crate::ceph::may_consume) decides which of them may
    /// be offered — never this list on its own, because a list is a list and the
    /// rule is the rule.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<crate::ceph::BlockDevice>,

    /// Whether this node has what it takes to run a Ceph daemon, and what it is
    /// already running. Reported rather than assumed: a cell may have Ceph on
    /// three nodes out of twenty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ceph: Option<crate::ceph::NodeCeph>,

    /// What processor this node has, and whether its VMM can present another.
    ///
    /// One node's observation of its own hardware, like `devices` above, and
    /// read the same way: never on its own, always through
    /// [`cpu::may_run_on`](crate::cpu::may_run_on) or the domain functions
    /// beside it. Empty on a node whose agent is too old to report, which
    /// every caller treats as "cannot be shown compatible" rather than as
    /// "compatible".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<crate::cpu::NodeCpu>,

    /// PCI devices this machine has, and what each is being used for.
    ///
    /// One node's observation of its own hardware, like `devices` and `cpu`
    /// above. Which of these may be *offered* is
    /// [`pci::offerable`](crate::pci::offerable) — never this list on its own,
    /// because the list says what is there and the rule says what is safe: a
    /// device whose IOMMU group holds something busy is present and not
    /// available, and the difference is a guest that steals the host's audio
    /// controller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pci_devices: Vec<crate::pci::PciDevice>,

    /// Images this node holds a verified copy of, by resource name.
    ///
    /// It lives here, and not as `cached_on` on the image, for the reason that
    /// keeps coming up: a list of nodes holding an image is an *aggregate*, and
    /// an aggregate is not a fact anybody owns — every node would have to write
    /// one field, which is exactly the shared-mutable-list that invariant 1
    /// exists to forbid. Here it is what it really is: one node's report about
    /// itself. Whoever needs the aggregate computes it from these.
    pub images: Vec<String>,

    /// How this machine was installed — image with A/B slots, the Debian
    /// package, or the NixOS module — and which build it runs.
    ///
    /// Reported, like everything else here, because only the machine knows,
    /// and decided from the filesystem and the partition table rather than
    /// from a label somebody set. It is what a rollout reads to know what to
    /// hand a node and whether it may hand it anything; `agent_version` cannot
    /// be that, being the crate version that says `0.1.0` for every build.
    /// Defaults to unknown, so a report from an agent older than this field is
    /// not mistaken for a machine of some kind.
    #[serde(default)]
    pub installed: crate::installed::Installed,
}

/// What a running guest was actually given.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningSize {
    pub vcpus: u32,
    pub memory_mib: u64,
    pub root_disk_gib: u64,
}

/// One thing an operator asked for that the running guest does not have.
///
/// Serialisable because it is answered on a read: the API computes these on the
/// way out rather than storing them, so the shape has to cross the wire.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingChange {
    /// The spec field, as the API spells it — so a console can point at the
    /// control that caused it rather than at a paragraph.
    pub field: &'static str,
    pub from: String,
    pub to: String,
}

impl std::fmt::Display for PendingChange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {} → {}", self.field, self.from, self.to)
    }
}

/// What has been asked for that this guest will only get when it next starts.
///
/// Empty for a guest that is not running: there is nothing to differ from, and
/// the next start gives it whatever the spec says by construction.
///
/// This is not a failure and it is not drift. It is the ordinary result of
/// resizing a machine that is up, and the whole point is that it is **said**:
/// the alternative — which this platform shipped — is a spec that reads as
/// applied while the guest runs on the old numbers.
pub fn pending_changes(instance: &Instance) -> Vec<PendingChange> {
    let Some(running) = instance.status.running_size else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if running.vcpus != instance.spec.vcpus {
        out.push(PendingChange {
            field: "vcpus",
            from: running.vcpus.to_string(),
            to: instance.spec.vcpus.to_string(),
        });
    }
    if running.memory_mib != instance.spec.memory_mib {
        out.push(PendingChange {
            field: "memoryMib",
            from: running.memory_mib.to_string(),
            to: instance.spec.memory_mib.to_string(),
        });
    }
    if running.root_disk_gib != instance.spec.root_disk_gib {
        out.push(PendingChange {
            field: "rootDiskGib",
            from: running.root_disk_gib.to_string(),
            to: instance.spec.root_disk_gib.to_string(),
        });
    }
    out
}

/// Which nodes hold an image, computed from what each node reports about
/// itself. Never stored — see [`NodeStatus::images`].
/// The nodes answering for a balancer, out of what each one reported.
///
/// The same arrangement `nodes_holding` uses for an image, and for the same
/// reason: an aggregate is not a fact anybody owns, and a list on the balancer
/// itself would need every node in the cell writing into one field.
pub fn nodes_serving(balancer: &str, nodes: &[Node]) -> Vec<String> {
    nodes
        .iter()
        .filter(|node| node.status.balancers.iter().any(|b| b == balancer))
        .map(|node| node.meta.name.id().to_string())
        .collect()
}

pub fn nodes_holding(stored_as: &str, nodes: &[Node]) -> Vec<String> {
    nodes
        .iter()
        .filter(|n| n.status.images.iter().any(|i| i == stored_as))
        .map(|n| n.meta.name.id().to_string())
        .collect()
}

/// The nodes that are **fetching** it right now.
///
/// An image had exactly two states a person could see: on a node, or not. A
/// gigabyte takes minutes to arrive, and for all of them the console said
/// nothing at all — an operator publishing an image and starting a guest could
/// not tell "downloading" from "stuck", which is the difference between waiting
/// and going to look for a problem.
///
/// Read from what is on the node's disk rather than from bookkeeping: a partial
/// copy in the incoming directory *is* a fetch in progress, so an agent that
/// died mid-download reports the truth on its next pass without anybody having
/// to clean a flag up.
pub fn nodes_fetching(stored_as: &str, nodes: &[Node]) -> Vec<String> {
    nodes
        .iter()
        .filter(|n| n.status.fetching.iter().any(|i| i == stored_as))
        .map(|n| n.meta.name.id().to_string())
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    pub vcpus: u32,
    pub memory_mib: u64,
    pub disk_gib: u64,
    /// Per-NUMA-node free memory, so placement can refuse a host that has the
    /// total but not on one node.
    ///
    /// `default` because an agent old enough not to report it exists, and an
    /// empty list already means "this machine said nothing about NUMA" —
    /// which placement reads as "do not make the per-node check". Without the
    /// attribute, a capacity written before this field could not be read at
    /// all, and a cell upgrading would stop being able to read its own nodes.
    #[serde(default)]
    pub numa_free_mib: Vec<u64>,
    /// On the wire this is `hugepages1gi`, all lowercase, and it has to stay
    /// that way.
    ///
    /// `hugepages_1_gi` would read better — `hugepages1Gi` — and cannot
    /// round-trip: coming back, a digit followed by an uppercase letter is how
    /// `l3Vni` is told from `hugepages1gi`, so one convention cannot serve
    /// both. A field that does not survive its own wire is a field a client
    /// cannot write, which is worse than an ugly name.
    #[serde(default)]
    pub hugepages_1gi: u32,
}

impl Observed for NodeStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
    fn self_owned(&self) -> bool {
        true
    }
}

pub type Node = Resource<NodeSpec, NodeStatus>;

// ---- image ---------------------------------------------------------------

/// The prefix an instance uses to ask for "the newest of this family" rather
/// than for one image by digest.
///
/// `families/debian-13` is not a resource — nothing is stored under that name.
/// It is resolved **once, when the instance is created**, and what is written
/// down is the concrete image. That order matters more than it looks: a guest
/// whose image changed under it on the next restart would be a guest that boots
/// something nobody asked for, at a moment nobody chose. What an operator wants
/// from "always the newest" is that *new* machines get it — and that is exactly
/// what this gives them, while every existing guest keeps the bytes it was built
/// from.
pub const FAMILY_PREFIX: &str = "families/";
/// The same word without the separator: the collection a caller lists to learn
/// which families exist, so the reference above is something to pick rather
/// than something to guess.
pub const FAMILIES: &str = "families";
/// The newest image of a family, by when this cell learned of it.
///
/// Ordering is by creation time and not by parsing `version`: every scheme for
/// comparing version strings is wrong for somebody's — `1.10` against `1.9`,
/// `20260815` against `2026-08-15`, a rebuild that keeps the version and changes
/// the bytes. When the cell first saw an image is a fact it owns, and it is the
/// same answer a person means by "the newest one we have".
///
/// Anything on its way out is skipped: handing a new guest an image that is
/// being deleted is how a machine ends up unable to boot minutes after it was
/// created. A deprecated or obsolete image is skipped for the same reason one
/// step earlier — see [`ImageState`].
pub fn newest_of_family<'a, I>(images: I, family: &str) -> Option<&'a Image>
where
    I: IntoIterator<Item = &'a Image>,
{
    images
        .into_iter()
        .filter(|i| {
            i.spec.family == family
                && i.meta.deleted_at.is_none()
                && i.spec.state.chosen_by_family()
        })
        .max_by_key(|i| i.meta.created_at.0)
}

/// Content-addressed and immutable: the id *is* the digest.
///
/// There is no way to replace the bytes behind an image that instances were
/// created from, so "the image was deleted and now the VM will not start" is
/// not a state this system can reach.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageSpec {
    /// What this image **is**, in the words somebody would use to ask for it:
    /// `debian-13`, `ubuntu-24-04`, `our-base`.
    ///
    /// An image had no name at all. Its id is its digest, because that is what
    /// makes fetching one verifiable — and the console, having nothing else,
    /// showed people `images/sha256-cbf3e1f588f02f8d738dbecb…` and asked them to
    /// pick an operating system from it. The picker guessed a label out of the
    /// source URL's last path segment, which works until somebody publishes from
    /// a URL that does not end in a filename, and is a guess everywhere else.
    ///
    /// A family, not a name, because the useful handle is the one that stays the
    /// same when the bytes change: the thing an operator means by "Debian 13" is
    /// a series of images, and what they want from it is the newest.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub family: String,
    /// An image to copy this one from — a request, not a record.
    ///
    /// What it is for: **publishing**. A tenant captures a guest and gets
    /// `projects/p1/images/…`, which is theirs alone; an operator who wants it in
    /// the cell's catalogue had to read its digest, its format, its size and its
    /// source by hand and type them into a new object, correctly, or publish
    /// bytes that are not the ones anybody tested.
    ///
    /// It costs nothing, and that is a property of the model rather than a trick:
    /// an image is **content-addressed**, so a cell-wide image with the same
    /// digest is the same bytes. Every node that had them cached still has them,
    /// under the digest, and nothing is copied or fetched.
    ///
    /// Consumed on the way in, like `families/…` in an instance's `image`: what
    /// gets stored is the digest and the rest, because an image that remembered
    /// where it was published from would be an image whose source can be deleted.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub from: String,
    /// Which one in the family: `20260815`, `1.29.2`, a build number.
    ///
    /// Free-form and **not** used for ordering — "newest" is decided by when the
    /// cell learned about the image, not by parsing this, because every scheme
    /// for comparing version strings is wrong for somebody's. This is what a
    /// person reads to tell two of them apart.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// `sha256:…` — carried in the resource id too, which is what makes
    /// fetching one verifiable.
    pub digest: String,
    /// The guest this was captured from, when it came from one rather than
    /// from a URL somebody typed.
    ///
    /// Beside `source_url` rather than replacing it, and for the same reason a
    /// volume carries three of these: it describes how the object came into
    /// existence. An image made from a guest that has since been deleted still
    /// says where it came from, which is what somebody looking at a list of
    /// near-identical templates actually needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_instance: Option<String>,
    pub format: ImageFormat,
    pub size_bytes: u64,
    pub source_url: String,
    /// An Ed25519 signature over this image's digest, base64.
    ///
    /// **Checked on the way in.** It was declared once as "a cosign-style
    /// signature, verified before a node will boot it" and nothing read it —
    /// while the console showed a *Signed* column derived from it, so anybody
    /// could paste anything and the platform would report at a glance that the
    /// image was signed. It was refused rather than stored for exactly as long
    /// as that was true: the platform will not hold a claim it cannot check.
    ///
    /// Verification exists now: an Ed25519 signature over the digest line,
    /// base64, judged by [`crate::images::judge_signature`] under the keys the
    /// API was started with (`--image-signing-key`). A signature that verifies
    /// is stored; one that does not, or one offered to a cell with no keys, is
    /// refused at the field — so a stored signature is a verified one, and the
    /// console may say *verified* honestly. The node agent judges it again
    /// under its own keys before it fetches, and can be told to refuse
    /// unsigned images altogether (`--require-signed-images`).
    pub signature: Option<String>,
    /// Where this image is in its life. See [`ImageState`].
    ///
    /// Written by an operator, never by the platform — except that publishing
    /// a newer image into a family deprecates the one it supersedes, which is
    /// the case that would otherwise never be done by hand.
    #[serde(default)]
    pub state: ImageState,
    /// What to use instead, by resource name.
    ///
    /// Set alongside `state` so that the refusal a tenant reads names the
    /// image they should move to rather than telling them only that the one
    /// they asked for is gone. Empty is allowed: an image can be retired with
    /// nothing to replace it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub replacement: String,
    /// Projects that may read and boot this image, besides the one it is in.
    ///
    /// By project name (`projects/p2`), or the single entry `*` for every
    /// project in the cell — which is how a provider publishes a golden image
    /// once instead of copying it into every tenant.
    ///
    /// A one-way grant, written by whoever holds the image, and read-only for
    /// whoever receives it: a project it is shared with can boot from it and
    /// cannot edit, retire or delete it. Without this an operator building one
    /// hardened base image had to copy the bytes into every project that
    /// needed it, and then keep every copy's lifecycle in step by hand.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_with: Vec<String>,
}

/// The entry in [`ImageSpec::shared_with`] that means every project.
pub const SHARED_WITH_EVERY_PROJECT: &str = "*";

/// Whether `project` is named in `shared_with`.
///
/// Both spellings, because both are what somebody writes: `projects/p2` is the
/// resource name this platform uses everywhere, and `p2` is what a person
/// types. The `*` entry matches every project.
pub fn shared_with_project(shared_with: &[String], project: &str) -> bool {
    let project = project.strip_prefix("projects/").unwrap_or(project);
    shared_with.iter().any(|entry| {
        entry == SHARED_WITH_EVERY_PROJECT
            || entry.strip_prefix("projects/").unwrap_or(entry) == project
    })
}

/// What the API says when an image arrives carrying a signature it cannot check.
///
/// Here rather than in the API crate because it is a statement about the model:
/// the reason is a property of the field, and a caller reading this type should
/// find out why without going looking.
pub const UNVERIFIED_SIGNATURE: &str = "spec.signature cannot be checked here: this cell was started \
     without an image signing key. A claim nobody can check is worse than no claim, so it is \
     refused rather than stored. Publish the image without it, or start the API with \
     --image-signing-key.";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageFormat {
    #[default]
    Raw,
    Qcow2,
}

/// Where an image is in its life.
///
/// An image is immutable and content-addressed, so it is never *replaced* — a
/// newer one is published beside it and the family points at that instead. But
/// "the family points elsewhere" is not enough on its own: somebody who pinned
/// the old digest a year ago keeps booting it, and nothing anywhere tells them
/// the base they are building on stopped being maintained. Every public cloud
/// grew the same three rungs for exactly that reason.
///
/// - `Active` — the ordinary state. Chosen by family, offered on the forms.
/// - `Deprecated` — still boots, no longer chosen. A family resolves past it,
///   so new guests get the newer image while the pinned ones keep working.
///   This is the state an image should sit in for months.
/// - `Obsolete` — refused for anything new. Guests already built from it keep
///   running: the bytes are still there, and taking a running fleet down is
///   not what an operator means by retiring an image.
///
/// Deleting remains separate and is still what actually reclaims the bytes.
/// The states are the notice period before it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageState {
    #[default]
    Active,
    Deprecated,
    Obsolete,
}

impl ImageState {
    /// Whether a family may resolve to an image in this state.
    ///
    /// Only `Active`: the whole point of deprecating is that new guests stop
    /// landing on it while the name still works for whoever pinned it.
    pub fn chosen_by_family(self) -> bool {
        matches!(self, ImageState::Active)
    }

    /// Whether something new may be built from an image in this state.
    pub fn usable(self) -> bool {
        !matches!(self, ImageState::Obsolete)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ImageState::Active => "Active",
            ImageState::Deprecated => "Deprecated",
            ImageState::Obsolete => "Obsolete",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub verified_digest: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub verified_source_url: String,
    #[serde(default, skip_serializing_if = "zero_u64")]
    pub verified_size_bytes: u64,
    /// What `spec.format` said when the bytes were read and held against it.
    /// Another format is another claim about the same bytes, and is checked
    /// again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_format: Option<ImageFormat>,
}

fn zero_u64(value: &u64) -> bool {
    *value == 0
}

impl ImageSpec {
    /// Whether both say the same about which bytes these are, where they come
    /// from and what they hold. The rest is what people call them.
    pub fn names_the_same_bytes_as(&self, other: &Self) -> bool {
        self.digest == other.digest
            && self.source_url == other.source_url
            && self.size_bytes == other.size_bytes
            && self.format == other.format
    }
}

impl ImageStatus {
    /// Whether the bytes that were verified are the ones `spec` describes now.
    ///
    /// Everything it says about them counts, the place they come from too, and one
    /// that names no place has none.
    pub fn covers(&self, spec: &ImageSpec) -> bool {
        !spec.source_url.is_empty()
            && self.verified_digest == spec.digest
            && self.verified_source_url == spec.source_url
            && (spec.size_bytes == 0 || self.verified_size_bytes == spec.size_bytes)
            && self.verified_format == Some(spec.format)
    }

    /// The bytes `spec` describes were read, and are what it says.
    pub fn was_verified(&mut self, spec: &ImageSpec, size_bytes: u64) {
        self.verified_digest = spec.digest.clone();
        self.verified_source_url = spec.source_url.clone();
        self.verified_size_bytes = size_bytes;
        self.verified_format = Some(spec.format);
    }

    /// Whether the bytes `spec` describes now have been verified. Nothing is
    /// fetched or made from an image before that.
    pub fn is_verified_for(&self, spec: &ImageSpec) -> bool {
        !self.verified_digest.is_empty() && self.covers(spec)
    }
}

impl Observed for ImageStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
    fn written_by_the_platform(&self) -> bool {
        true
    }
}

pub type Image = Resource<ImageSpec, ImageStatus>;

// ---- instance ------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InstanceSpec {
    pub vcpus: u32,
    pub memory_mib: u64,
    /// The named size this guest was asked for — `m1-small` — when it was.
    ///
    /// Resolved at create and at every patch that names one: the API copies
    /// the flavor's numbers into `vcpus`, `memory_mib` and `root_disk_gib`, so
    /// everything that schedules, bills or migrates keeps reading the three
    /// fields it always read. The name stays so a person can see what was
    /// picked, and so a later resize can be "the next size up" rather than
    /// arithmetic. Absent means the sizes were written by hand — which
    /// [`ProjectPolicy::custom_sizes`] decides a project may do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flavor: Option<String>,
    /// `projects/p1/images/sha256-…`
    pub image: String,
    pub root_disk_gib: u64,
    /// The volume this guest boots from, instead of a disk on the machine's
    /// own filesystem.
    ///
    /// Empty — the default, and what every guest before this was — means the
    /// node writes a `root.raw` in its own state directory, sized by the
    /// flavor. That is the right shape for a laptop cell and the wrong one for
    /// every cell with shared storage, because **a disk on one machine's
    /// filesystem is the reason a guest cannot move**: migration refuses
    /// outright unless every node mounts one shared state directory, and says
    /// so in [`crate::migration`] — "a guest stays where its disk is".
    ///
    /// Named, the root disk is an ordinary [`Volume`] in an ordinary pool, with
    /// everything that follows from it: it is sized by the volume and not by
    /// the flavor, it can be made from an image like any other volume, it
    /// survives the guest, and a guest whose root is in a pool both machines
    /// can reach can be moved between them without a shared filesystem.
    ///
    /// The volume is the guest's alone while it is named here: it may not also
    /// be attached, and no second guest may boot from it. Two machines with the
    /// same root disk open is the corruption an attachment's finalizer exists
    /// to prevent, and a boot disk is no different for being first.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub boot_volume: String,
    /// What an operator wants it to be doing. Not a command — asking twice is
    /// the same as asking once.
    pub desired_state: DesiredState,
    /// Ports on Velstra networks, in order.
    ///
    /// The truth about this guest's interfaces, and the only one: a port is
    /// where a MAC and an address live, and they live there because they have
    /// to outlast the guest that uses them. Inlining an interface in the
    /// instance would mean either losing the address when the machine is
    /// rebuilt, or reinventing the port under another name.
    ///
    /// It is not, however, what somebody asking for a machine should have to
    /// write. See [`InstanceSpec::networks`].
    pub ports: Vec<String>,
    /// Networks to put this guest on — a request, not a record.
    ///
    /// A port is a join: this guest, that network, this address. It is right in
    /// the model and wrong in a form. Asked for one machine on their own
    /// network, a customer had to create the port themselves, which means
    /// knowing that a port exists, that it belongs to a subnet rather than to a
    /// network, and that it must be made before the guest and not after.
    ///
    /// So this field takes networks and the platform mints the ports, the same
    /// way `image: families/debian-13` takes a family and resolves the bytes.
    /// It is **consumed on the way in**: what gets stored is `ports`, because
    /// two fields describing one set of interfaces is two fields that drift.
    ///
    /// Naming both this and `ports` is refused rather than merged. They are two
    /// answers to one question, and picking one silently is how somebody ends up
    /// with a machine on a network they did not ask for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<String>,
    /// Volumes this guest should have attached.
    ///
    /// The same argument as [`InstanceSpec::networks`], one layer over: an
    /// attachment is a join — this guest, that volume, opened by that node — and
    /// making one by hand means knowing it exists, that it takes its node from
    /// the instance, and that it cannot be made until the guest has been placed.
    /// A customer who wanted a machine with a second disk had to create the
    /// volume, wait for the guest to land somewhere, and only then attach.
    ///
    /// Unlike `networks` this is **kept**, not consumed, and the difference is
    /// the shape of the thing being asked for. A network is answered once, at
    /// creation, by minting an interface that then belongs to the guest. A disk
    /// list is a standing statement about the machine: taking an entry out is how
    /// you detach, and a field that emptied itself could not express that.
    ///
    /// The attachments are made by a controller rather than by the create, and
    /// they have to be: an attachment names the node holding the guest, and at
    /// the moment a guest is created there is no such node. Level-triggered, so a
    /// disk added to a stopped machine attaches when it next runs, and a disk
    /// named before the guest is placed attaches when it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<String>,
    pub ssh_keys: Vec<String>,
    pub user_data: Option<String>,
    /// Set by the scheduler, once. Moving it is a migration, which is a
    /// deliberate act with its own resource — never a silent re-place.
    pub node: Option<String>,
    /// The QEMU machine type this guest is started with: `pc-i440fx-10.0`.
    ///
    /// Set once by the scheduler, to the newest one every node has at that
    /// time, and kept: the hardware a guest sees stays the same over restarts
    /// and upgrades. An operator can raise it, and the next start takes it up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_type: Option<String>,
    pub placement_policy: PlacementPolicy,
    /// When this guest starts, relative to others on the same node.
    ///
    /// Lower goes first; the same number is a group that starts together.
    /// Zero — the default — is the first group, which is where everything sits
    /// until somebody has a reason to say otherwise.
    ///
    /// The case this exists for is the one a platform is judged on: power comes
    /// back, a node starts forty guests at once, and the database everything
    /// else needs loses the race for disk to a dozen web servers.
    #[serde(default)]
    pub start_order: u32,
    /// How long to let the group ahead settle before this one starts.
    ///
    /// Measured from the newest start in that group, not from each member in
    /// turn — otherwise a fleet's boot is the sum of every delay rather than
    /// the longest one, and a hundred guests at thirty seconds each is fifty
    /// minutes of nothing happening.
    ///
    /// Zero means "as soon as they are up", which is what most things want:
    /// the wait is for a database to finish recovering, not a ritual.
    #[serde(default)]
    pub start_delay_s: u32,
    /// What to do if this guest's node stops answering.
    ///
    /// `Leave` by default, and not out of caution alone: a guest whose disk is
    /// local to that machine has nothing to come back *to* elsewhere, and an
    /// empty machine wearing a familiar name is worse than one that is down and
    /// says so. See [`crate::ha`] for what makes the other answer safe.
    #[serde(default)]
    pub on_node_loss: crate::ha::OnNodeLoss,
    /// Publish this guest's console output on its status.
    ///
    /// A desired state, not a command: "I am watching this guest's console".
    /// Turning it on is idempotent, turning it off stops the publishing, and a
    /// controller restart loses nothing — which is why it is a spec field and
    /// not a request.
    ///
    /// Off by default, and that default is load-bearing. An agent writes a
    /// status only when it has changed, which is what keeps a converged cell
    /// quiet; a console tail that moved every time a guest logged a line would
    /// turn every chatty guest into a write per pass. So the cost is paid only
    /// for the guests somebody is actually looking at.
    ///
    /// A guest that is **not** ready publishes its tail regardless — see
    /// [`InstanceStatus::console_tail`]. Requiring an operator to switch this
    /// on and then wait for the failure to happen again would be the wrong
    /// answer to the only question a dead guest is ever asked.
    #[serde(default)]
    pub console: bool,
    /// PCI device classes this guest wants passed through, by resource id.
    ///
    /// A class and never an address: `0000:41:00.0` is node-specific, so an
    /// instance naming one could only ever be scheduled on the one machine
    /// that has it. Two entries of the same class mean two different devices.
    ///
    /// A guest holding one of these cannot be live-migrated — the device's
    /// state lives in hardware nobody can copy — and the platform refuses the
    /// migration by name rather than discovering it mid-transfer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesiredState {
    #[default]
    Running,
    Stopped,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PlacementPolicy {
    /// Instances that must not share a node — an availability group.
    pub anti_affinity_group: Option<String>,
    /// Only nodes carrying all of these labels.
    pub required_labels: Vec<String>,
    /// Only nodes whose processor is at least this psABI level.
    ///
    /// A level, deliberately, and never a model name. A level is what a
    /// distribution states as its requirement, and it stays meaningful across
    /// vendors and generations; naming a model would make one instance
    /// placeable on one kind of machine and turn a fleet-wide property into
    /// thousands of per-guest ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_cpu_level: Option<crate::cpu::CpuLevel>,
    /// Instances that should share a node — the opposite ask.
    ///
    /// The case it exists for is a pair that talks constantly: an application
    /// and the cache it reads on every request, where a hop between machines is
    /// the whole latency budget. Anti-affinity keeps a service alive when a
    /// machine dies; affinity keeps it fast while they all live, and a platform
    /// with only the first can express only half of what people actually run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affinity_group: Option<String>,
    /// Whether keeping the anti-affinity group apart is a rule or a wish.
    ///
    /// `Required` — the default, and what this platform did before the field
    /// existed — refuses a node that already runs a member. `Preferred` places
    /// elsewhere if anywhere else will take it, and puts it beside its sibling
    /// rather than not running at all.
    ///
    /// Both are right answers to different questions. Three replicas of a
    /// database must not share a machine even if that means one stays down;
    /// twelve web servers would rather be crowded than short.
    #[serde(default)]
    pub spread: Strength,
    /// Whether keeping the affinity group together is a rule or a wish.
    #[serde(default)]
    pub affinity: Strength,
}

/// A rule, or a wish.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Strength {
    /// Refuse a node that does not satisfy it.
    ///
    /// The default, because it is what this platform did before the choice
    /// existed — and because the safe direction for a rule nobody has thought
    /// about is the one that says no rather than the one that quietly does
    /// something else.
    #[default]
    Required,
    /// Prefer a node that satisfies it, and take one that does not over not
    /// running at all.
    Preferred,
}

/// What the node sees. Every value here is observable on the host right now;
/// none of them describe a transition.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InstanceState {
    /// The node has not reported yet — the honest answer before first contact,
    /// and the only one that is not an observation.
    #[default]
    Unknown,
    Stopped,
    Running,
    /// The VMM exited in a way the node could not repair.
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    pub state: InstanceState,
    /// The node reporting this status. The only agent allowed to write it.
    pub node: Option<String>,
    /// `default` for the same reason as everything else here: an agent old
    /// enough not to have sent this exists, and an empty list already means
    /// "it has no address yet", which every reader handles.
    #[serde(default)]
    pub addresses: Vec<String>,
    /// Host-side identity of the running machine, for the console and for
    /// re-derivation after an agent restart.
    pub vmm_pid: Option<u32>,
    pub started_at: Option<Timestamp>,
    /// What this node says about a transfer of this guest to another node.
    /// See [`crate::handover`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<crate::handover::GuestTransfer>,
    /// The `onNodeLoss` this node goes by when it loses contact. It may be an
    /// older one than the spec has. See [`crate::ha::policy_on_the_node`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_node_loss: Option<crate::ha::OnNodeLoss>,
    /// The size the running guest actually has.
    ///
    /// Recorded when it starts, by the agent that asked the VMM for it, and
    /// cleared when it stops — the same life as [`Self::cpu`] and
    /// [`Self::devices`], for the same reason: what a running machine *is* is
    /// a fact somebody observed, not something to re-derive from the ask.
    ///
    /// Without this, changing `spec.vcpus` on a running guest was accepted,
    /// did nothing, and the object read as converged — the platform reporting
    /// that a guest matched a spec it did not match. That is the one failure
    /// every invariant here exists to prevent, and it was reachable from a
    /// text box.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_size: Option<RunningSize>,
    /// The hypervisor process this guest runs in: its release and the machine
    /// type it was started with. Cleared when the guest stops, like the size.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hypervisor: Option<crate::hypervisor::GuestHypervisor>,
    /// When this node asked the guest to shut down, while a stop is still
    /// waiting on it.
    ///
    /// Reported by the agent because it is a fact about what the agent did —
    /// the same shape as a backup's `taken_at` — and it is what makes
    /// escalation possible without inventing a transient state: the model
    /// compares it against the clock, and a pass that finds the guest already
    /// gone clears it.
    ///
    /// It exists because a graceful stop is a *request*. `system_powerdown` is
    /// an ACPI button press, and a guest wedged in its bootloader — or one with
    /// no ACPI daemon — never answers it. Before this the platform pressed the
    /// button again on every pass, for ever, while the object sat saying
    /// "wanted Stopped, the node reports Running". Nothing was broken, and
    /// nothing would ever happen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_requested_at: Option<Timestamp>,

    /// What this guest is actually using, as the node last saw it.
    ///
    /// The platform could say what a guest had been *given* and never what it
    /// was *using*, which is the difference between an inventory and a cloud.
    /// Without it there is no right-sizing conversation, no "this has been at
    /// 3 % for a month", and no cost page that means anything: every number a
    /// tenant could see was one they had typed in themselves.
    ///
    /// `None` on a guest that is not running, on a node that cannot read its
    /// own process table, and on every guest reported by an older agent.
    /// Absence is the honest answer — a zero would read as "idle".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<GuestUsage>,

    /// The last of what this guest wrote to its serial console.
    ///
    /// Published when [`InstanceSpec::console`] is on, and always while the
    /// guest is not ready — a guest that cannot boot is the one that most
    /// needs to be heard and the one that says the least, which is why the
    /// node captures this at all.
    ///
    /// A **tail**, capped at [`CONSOLE_TAIL_BYTES`]. Never the whole log: a
    /// guest that has been up for a month has megabytes of it, and a status is
    /// read by everything in the cell.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub console_tail: String,
    /// How much the guest has written in total, so a reader can tell a tail
    /// from the whole thing. Without it, eight kibibytes of output looks like
    /// everything the guest ever said.
    #[serde(default)]
    pub console_bytes: u64,

    /// PCI addresses this guest holds on its node, recorded when it started.
    ///
    /// Written by the agent that assigned them, for the same reason the CPU is:
    /// nobody else can know, and re-deriving it every pass would hand a guest a
    /// different device the moment another one freed up — restarting it for no
    /// reason a person could see.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub devices: Vec<String>,

    /// The CPU this guest was actually given, recorded when it started.
    ///
    /// **Not derived from the node it sits on**, now or ever. A baseline
    /// declared over a fleet does not change what a guest that is already
    /// running can see, and computing compatibility from the node would say
    /// otherwise — then move the guest somewhere missing instructions it has
    /// been executing for hours. Written once by the agent that launched the
    /// VMM, which is the only party that knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu: Option<crate::cpu::GuestCpu>,
}

impl Observed for InstanceStatus {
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

pub type Instance = Resource<InstanceSpec, InstanceStatus>;

// ---- volume and attachment ----------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VolumeSpec {
    pub size_gib: u64,
    pub pool: String,
    /// LUKS with a key from the project's KMS entry. Absent means plaintext,
    /// which is a decision an operator has to make rather than a default.
    pub encryption_key: Option<String>,
    pub source_image: Option<String>,
    /// The snapshot this volume was cloned from, if it came from one.
    ///
    /// Alongside `source_image` rather than replacing it, because they are the
    /// same statement about two different origins — and like it, this describes
    /// how the volume came into existence rather than something that keeps
    /// happening. A volume is never restored *in place* from a snapshot: that
    /// would be a command, and asking a command twice undoes whatever happened
    /// in between. Restoring is making a new volume from a snapshot, which is
    /// this field.
    pub source_snapshot: Option<String>,
    /// The backup this volume was restored from, if it came from one.
    ///
    /// The third of the same statement — `source_image`, `source_snapshot`,
    /// and this — and it is a *field* for the reason written on the one above:
    /// restoring in place would be a command sitting in a spec, performed
    /// again on every resync, undoing whatever the guest wrote in between.
    /// Restoring is making a new volume from a copy, which is this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_backup: Option<String>,
    /// What this volume may take from its pool.
    ///
    /// The tenant's half of the pair; the pool carries the ceiling. Zero in
    /// any field is "no limit of my own", which on a pool with a ceiling means
    /// the ceiling — see [`crate::throttle`], where the reasoning lives.
    ///
    /// Always serialised, even when it is nothing. A field that disappears at
    /// its default is one that cannot be *set back* to its default: the API's
    /// "is this a field you have" check works by round-tripping the value, and
    /// a value that vanishes on the way out looks exactly like a field nobody
    /// has. Found live, taking a pool's ceiling off again.
    #[serde(default)]
    pub limits: crate::throttle::Limits,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VolumeStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    pub provisioned: bool,
    pub actual_size_gib: u64,
    /// The pool that has claimed this volume and is reporting on it.
    ///
    /// Until this exists, nothing had written a volume's status at all — not
    /// because the code was missing but because `owner()` returned `None` and
    /// `VolumeSpec` was not `Assigned`, so the access rule refused every writer
    /// there could ever be. A volume lives in a pool, not on a node, so the pool
    /// is the party with something to report about it.
    pub pool: Option<String>,
    /// Where the bytes are, in the words the machine opening them needs.
    ///
    /// A path for a directory or LVM pool, an `rbd:` name for Ceph. Written by
    /// the pool, because the pool is the only party that knows: a node has no
    /// idea whether a volume is a file, a logical volume or an RBD image, and
    /// deriving a path from the volume's name means every backend has to agree
    /// on a layout none of them share.
    ///
    /// Attaching a disk to a running guest was broken for exactly this reason,
    /// and broken in a way nothing could see. The node looked for the volume
    /// *inside the guest's own directory* — `…/instances/<guest>/<volume>` — a
    /// path nothing ever writes, so every attach failed with `No such file or
    /// directory` and the attachment sat at `attached: false` for ever. It
    /// survived because attaching used to take three manual steps, so nobody
    /// did it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

impl Observed for VolumeStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        self.pool.as_deref()
    }
}

impl Assigned for VolumeSpec {
    fn assigned_owner(&self) -> Option<&str> {
        // `spec.pool` is the assignment, exactly as `instance.spec.node` is: an
        // operator (or later a scheduler) says where the bytes belong, and the
        // pool agent watching for its own name claims it.
        Some(self.pool.as_str())
    }
}

/// A pool releases a volume's bytes before the object may go.
///
/// Separate from the node finalizer because they answer different questions: a
/// node is asked to stop *using* a volume, a pool is asked to destroy it. A
/// volume that vanished from the API while its pool still held gigabytes would
/// be storage nobody is billed for and nobody can find.
pub const POOL_RELEASE_FINALIZER: &str = "pool.velstra.io/release";

// ---- snapshot ------------------------------------------------------------

/// A tenant's router: the networks whose subnets reach each other.
///
/// Without one, a project's networks are separate L2 segments and a guest on one
/// cannot reach a guest on another even inside the same project — which is right
/// as a default (two segments a tenant made separate stay separate) and useless
/// as the only option.
///
/// **A router is a membership, not a box.** There is no appliance to place, no
/// interface to attach and nothing to fail over: the fabric implements it as an
/// IP-VRF with an *anycast* gateway — the same gateway MAC and address on every
/// host serving the tenant — so a guest keeps its default-gateway ARP entry when
/// it migrates, and routing happens on whichever machine the packet is already
/// on. Modelling it as a resource with a list of networks says exactly that and
/// nothing that is not true.
///
/// A network belongs to at most one router. Two routers claiming one network
/// would be two answers to "where does this subnet's traffic go", and the fabric
/// refuses it for the same reason.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RouterSpec {
    /// The networks that route to each other, by resource name.
    ///
    /// Order does not matter and duplicates are not an error — this is a set
    /// written as a list, because a list is what a person types and what every
    /// other collection of names here is.
    #[serde(default)]
    pub networks: Vec<String>,
}

// The `alias`es carry objects written under the old `rename_all = "camelCase"`
// representation. Dropping the rename was needed to fix the API write path, but
// it changed how these fields spell on the wire and in the store; without the
// aliases an already-stored router would fail to deserialise and read back as
// `TypedError::Corrupt`. New writes use the snake_case field names.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RouterStatus {
    #[serde(alias = "observedGeneration")]
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// The routed VNI the platform gave this router, in its own number space.
    ///
    /// Assigned rather than asked for, like a network's VNI: a tenant choosing
    /// one would be choosing whether it collides.
    #[serde(alias = "l3Vni")]
    pub l3_vni: u32,
    /// The anycast gateway's hardware address, identical on every host serving
    /// this tenant. Recorded because a person debugging an ARP table needs to
    /// recognise it, and derived from the VNI so it is stable across a restart.
    #[serde(alias = "gatewayMac")]
    pub gateway_mac: String,
}

impl Observed for RouterStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    /// Nobody. A router is a cell-wide fact like the networks it joins — no
    /// machine holds it, which is what lets a controller write its status.
    fn owner(&self) -> Option<&str> {
        None
    }
}

impl Assigned for RouterSpec {}

pub type Router = Resource<RouterSpec, RouterStatus>;

/// A **floating IP**: an address that outlives the machine answering on it.
///
/// The point of one is that it is not a property of a port. A guest is
/// rebuilt, replaced, or moved to a different instance entirely, and the
/// address the outside world knows follows the operator's declaration rather
/// than the machine — which is why `port` is a field a person edits and why
/// detaching is an ordinary state rather than deletion.
///
/// The address itself comes from a subnet, allocated by the same counting the
/// ports use, so a floating address and a port address are never the same
/// address. That is the whole reason [`crate::ipam`] counts both: two
/// allocators over one range is the defect this design exists to not have.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FloatingIpSpec {
    /// The subnet the address comes from, by resource name.
    ///
    /// Left empty, the API settles it to one of the cell's public subnets —
    /// see `settle_floating_ip` there. Stored, it is always filled in.
    #[serde(default)]
    pub subnet: String,
    /// The guest this address should sit in front of — a request, not a record.
    ///
    /// The same shape as an instance's `networks`: a floating IP forwards to a
    /// **port**, which is right in the model and wrong in a form — a customer
    /// assigning a public address to their VM should not have to know that
    /// ports exist. Consumed on the way in: the API resolves the guest's port
    /// and stores `port`, because two fields describing one destination are two
    /// fields that drift.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instance: String,
    /// The address, once something has decided it.
    ///
    /// `None` means "any", and a controller fills it in — the same arrangement
    /// as a port's address, and written into `spec` for the same reason: it is
    /// the thing a person may pin, so it must be a field they can write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The port this address currently forwards to, by resource name. Empty
    /// means allocated and pointing at nothing, which is a floating IP an
    /// operator is holding on to — the reason to have one at all.
    #[serde(default)]
    pub port: String,
    /// Whether the guest holds this address itself, or something translates it
    /// at the edge.
    ///
    /// `Routed` is the one that puts the address *in* the machine: it is bound
    /// to the port as a second address, the guest configures it, and nothing
    /// anywhere rewrites a packet. See [`crate::public`].
    #[serde(default)]
    pub delivery: crate::public::Delivery,
    /// Who announces it, when the network's own answer is not the one this
    /// address wants. `None` — the default — is "whatever the network says".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub announce: Option<crate::public::Announce>,
}

// Same as `RouterStatus`: `alias`es keep objects stored under the old
// camelCase representation deserialisable after the `rename_all` was dropped.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FloatingIpStatus {
    #[serde(alias = "observedGeneration")]
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// The id the fabric gave this address. Recorded because every later call
    /// about it — associate, disassociate, release — is keyed on that id and
    /// not on the address, so losing it would strand the allocation in the
    /// fabric with nothing able to name it.
    #[serde(alias = "fabricId")]
    pub fabric_id: String,
    /// The port's fixed address this is forwarding to right now, as the fabric
    /// has it. Empty means not associated. It is the *observed* half of
    /// `spec.port`: the two differing is what a reconcile is for.
    pub associated: String,
}

impl Observed for FloatingIpStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    /// Nobody. A floating IP is a fabric-wide fact, not a machine's — the port
    /// it points at may not even be placed yet.
    fn owner(&self) -> Option<&str> {
        None
    }
}

impl Assigned for FloatingIpSpec {}

/// Held while the fabric still holds this address.
///
/// The id needed to release an allocation lives on the object being deleted, so
/// without a guard the record goes and the allocation stays — an address the
/// fabric holds that nothing in the control plane can name, and a subnet that
/// fills up for no visible reason.
pub const FABRIC_RELEASE_FINALIZER: &str = "fabric.velstra.io/release";

pub type FloatingIp = Resource<FloatingIpSpec, FloatingIpStatus>;

/// A point-in-time copy of a volume, in that volume's own pool.
///
/// **The source is in the name, not in a field.**
/// `projects/p1/volumes/data-1/snapshots/nightly` is a copy of `data-1` and can
/// never be a copy of anything else. That is not tidiness. Which volume a copy
/// came from is the one thing about it that must never change — a snapshot
/// repointed at another volume is a restore that quietly hands back somebody
/// else's data — and a fact that lives in the identity cannot be edited, cannot
/// disagree with a second copy of itself, and outlives the object: a controller
/// reconciling the *name* of a snapshot that has just been deleted still knows
/// which volume it was holding.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotSpec {
    /// The pool holding it, which is always the source volume's pool — a copy
    /// is made where the bytes already are, and no backend copies one between
    /// pools without reading and writing every block.
    ///
    /// Derived by the API from the volume rather than asked for. It is a field
    /// at all so that a pool agent's watch filter is one comparison, exactly as
    /// an attachment carries the node it is opened on.
    pub pool: String,
    /// Immutable identity of the schedule that created this snapshot. Only the
    /// schedule controller sets it, on creation. A name (or a name prefix) is
    /// not ownership: schedules may overlap or be deleted and recreated.
    /// Legacy/manual snapshots have no owner and are never adopted for pruning.
    #[serde(default)]
    pub schedule_uid: Option<String>,
}

/// What the pool can see of the copy. Every value here is observable on the
/// backend right now; none of them describe a transition.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SnapshotStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// The pool that has claimed this snapshot and reports on it.
    pub pool: Option<String>,
    /// True while the pool holds the copy.
    ///
    /// Unlike everything else in a status, this one is also *consulted* — see
    /// [`crate::storage::reconcile_snapshot`]. A snapshot that the pool no
    /// longer holds but once reported must not be taken again, because a copy
    /// made now is a copy of a different moment wearing the same name.
    pub taken: bool,
    /// How big the copy is, logically: how large the volume was at the moment
    /// it was made, and therefore the smallest volume that can be made from it.
    /// Not what it occupies in the pool — a delta against a live volume grows
    /// as the volume moves on, and billing is a separate question.
    pub size_gib: u64,
    /// The moment the copy is *of*, as the backend records it. Read from the
    /// pool rather than stamped when we noticed: an agent that was restarted
    /// mid-pass would otherwise date a week-old snapshot to this morning.
    pub taken_at: Option<Timestamp>,
}

impl Observed for SnapshotStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        self.pool.as_deref()
    }
}

impl Assigned for SnapshotSpec {
    fn assigned_owner(&self) -> Option<&str> {
        // The same two-field ownership as a volume, for the same reason: the
        // bytes are in a pool, so the pool is the party with something to
        // report about them.
        Some(self.pool.as_str())
    }
}

/// What one guest is using, as the node that runs it sees it.
///
/// **Counters, plus one rate.** The cumulative figures are what a monitoring
/// system wants — it takes its own differences and never has to trust this
/// process's idea of an interval — and `cpu_percent` is what a *person* wants,
/// because "1 843 seconds of CPU" answers no question anybody asks. Both, for
/// the same reason a `spec` and a `status` are both kept: they are different
/// facts and neither substitutes.
///
/// **Where each number comes from.** CPU and memory are the *host's* view of
/// the guest's process; traffic is counted at the host end of its taps; disk
/// is the VMM's own answer, because the host sees a file being written and not
/// which guest disk it was. Three sources, one shape, and none of them is a
/// number derived from another.
/// Snake case, like every other type here, and `default` on the struct so an
/// object written before a field existed still reads. The camelCase the wire
/// carries is the wire layer's doing, once, for the whole document — a type
/// that renamed its own fields was converted twice and arrived as a status the
/// API could not parse. Found on a live node, which retried it every few
/// seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuestUsage {
    /// When this was taken. A reader compares it against now to decide
    /// whether it is still worth anything.
    pub at: Timestamp,
    /// CPU time this guest's machine has consumed since it started, in
    /// **milliseconds**. Cumulative, and it resets when the guest does — which
    /// is a fact about the guest and not a glitch.
    ///
    /// Milliseconds rather than the conventional seconds because the rate
    /// below is computed from two of these: over a thirty-second pass, a guest
    /// using three percent of one core advances a whole-second counter by zero
    /// or one, and the graph that comes out is a square wave between 0 % and
    /// 3 %. A consumer that wants seconds divides.
    pub cpu_ms: u64,
    /// Share of the vCPUs it was given, over the interval since the last
    /// reading, in percent. `100` is one vCPU saturated; a guest with four
    /// vCPUs can reach `400`.
    ///
    /// Over an interval and never since boot: an average since boot converges
    /// on a number that stops changing, which is the one shape of graph that
    /// cannot show a problem.
    pub cpu_percent: u32,
    /// Resident memory of the guest's machine, in mebibytes. What the host is
    /// actually holding for it, which is the number that fills a node — not
    /// what the guest believes it has.
    pub memory_mib: u64,
    /// Bytes and packets across this guest's wires, as the tap counts them.
    /// Cumulative, and they **reset** when a tap is remade or the guest moves.
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
    /// The same bytes, carried across every reset: what this guest has moved
    /// since the node started watching it.
    ///
    /// The raw counters above are what a tap says, and a tap says zero again
    /// every time it is remade — a restart, a migration, a datapath reprogram.
    /// Differencing those to bill somebody would silently lose everything
    /// between the last reading and the reset, and a bill that quietly loses
    /// traffic is worse than one that has none. So the node adds each pass's
    /// increment onto this and never lets it go backwards, which is what makes
    /// it something an hourly reading can subtract.
    #[serde(default)]
    pub rx_total: u64,
    #[serde(default)]
    pub tx_total: u64,
    /// Bytes and operations this guest's disks have moved since it started,
    /// as the hypervisor counts them.
    ///
    /// Every disk it holds, summed: a guest with a root disk and two volumes
    /// is one guest, and a person asking "is this thing hammering the pool"
    /// does not want three numbers. Cumulative, and they reset when the guest
    /// does — the same shape as the CPU counter beside them, and for the same
    /// reason.
    ///
    /// These come from the VMM's own monitor rather than from the host's
    /// process, because the host sees a file being written and not which
    /// guest disk it was.
    #[serde(default)]
    pub disk_read_bytes: u64,
    #[serde(default)]
    pub disk_write_bytes: u64,
    #[serde(default)]
    pub disk_read_ops: u64,
    #[serde(default)]
    pub disk_write_ops: u64,
}

pub type Snapshot = Resource<SnapshotSpec, SnapshotStatus>;

/// The guard a **volume** carries while any snapshot has been taken from it.
///
/// Held on the source, not on the copy, because the danger runs that way: on
/// every backend this platform will speak to — LVM thin, ZFS, Ceph RBD — a
/// snapshot is a delta against the volume it came from, and destroying the
/// volume makes the copies unreadable. Which of them are full copies is a
/// property of the backend and not of anything an operator wrote down, so the
/// platform assumes the dependency exists; the cost of assuming wrongly is a
/// delete that waits for an explicit second delete, and the cost of guessing
/// the other way is data nobody can get back.
pub const SNAPSHOT_SOURCE_FINALIZER: &str = "snapshot.velstra.io/source";

// ---- pool ----------------------------------------------------------------

/// Somewhere volumes live: an LVM volume group, a ZFS dataset, a Ceph pool, a
/// directory.
///
/// It is to storage what a [`Node`] is to compute, and deliberately the same
/// shape — `spec` is what an operator decides about it, `status` is what its
/// agent reports. Nothing here describes *how* to talk to the backend, because
/// that is not an operator's statement about the world: the agent knows what it
/// is running and reports it.
/// How long a pool's agent may say nothing before the pool counts as unwatched.
///
/// One definition, two readers. The alert `pool-unwatched` has fired on this
/// for as long as it has existed — *"no agent has reported on a pool, ever or
/// lately, so nothing is provisioned into it and nothing is released from it"*
/// — while the API went on accepting volumes into exactly such a pool, on
/// capacity numbers from the last time an agent spoke. A cell that pages an
/// operator about a condition and then walks into it is holding two opinions.
///
/// Generous on purpose: a pool agent reports on its own resync and there is no
/// promise about how often. What this catches is a pool with *no* agent at all.
pub const POOL_SILENT_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PoolScope {
    #[default]
    Global,
    Region,
    Machine,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PoolBackend {
    /// A legacy or externally configured agent declares its backend through
    /// status. Existing pool objects deserialize to this value.
    #[default]
    External,
    Ceph,
    Directory,
    Lvm,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PoolSpec {
    /// How widely the bytes can be reached. Machine scope requires `node`;
    /// global and region storage may be scheduled across machines.
    #[serde(default)]
    pub scope: PoolScope,
    /// The backend an agent must claim for this pool.
    #[serde(default)]
    pub backend: PoolBackend,
    /// Backend-specific destination: an RBD pool, directory, or volume group.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub backend_target: String,
    /// Optional LVM thin pool inside `backend_target`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thin_pool: String,
    /// False drains the pool: nothing new is provisioned into it, what exists
    /// stays. A spec change rather than a command, so a restart cannot lose it
    /// half way.
    pub accepting: bool,
    pub labels: Vec<String>,
    /// Projects allowed to place new volumes in this pool.
    ///
    /// Entries may be written as `p1` or `projects/p1`. An empty list keeps
    /// the historical cell-wide behaviour; `*` explicitly allows every
    /// project. Existing volumes are deliberately unaffected when a grant is
    /// removed, so tightening access never turns into data loss.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<String>,
    /// The machine this pool's bytes are on, where that is one machine.
    ///
    /// Empty means every node can reach it, which is true of a network pool and
    /// is the safe reading for a pool nobody has said anything about. A
    /// directory or an LVM volume group is on **one** host, and nothing in this
    /// model said so: a tenant made a volume, the platform put it in the pool
    /// with the most room, the scheduler put their guest on the other machine,
    /// and the attachment failed with `Could not open '…qcow2': No such file or
    /// directory` — a sentence about a path, addressed to somebody who may not
    /// list pools or nodes and could not have chosen differently.
    ///
    /// Declared by the operator rather than reported by the agent, for the same
    /// reason `accepting` is: the agent knows which directory it is serving,
    /// not whether that directory is shared storage mounted on every host.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub node: String,
    /// The most any one volume in this pool may take.
    ///
    /// The operator's lever, and the reason there is one: without it a single
    /// tenant running `fio` takes the latency of every other volume in the
    /// pool with them, and the platform has nothing to say and nothing to
    /// pull. A volume that names no limit of its own gets this one — the
    /// default is what makes a ceiling mean anything.
    ///
    /// Zero is no ceiling, which is what a cell starts with: nothing changes
    /// until an operator sets one — and it is written out rather than omitted,
    /// so "this pool has no ceiling" is something a reader sees rather than
    /// infers from an absence. See the note on [`VolumeSpec::limits`] for the
    /// second reason.
    #[serde(default)]
    pub volume_ceiling: crate::throttle::Limits,
}

/// Whether a pool admits new storage owned by `project`.
pub fn pool_allows_project(pool: &PoolSpec, project: &str) -> bool {
    if pool.projects.is_empty() {
        return true;
    }
    let project = project.strip_prefix("projects/").unwrap_or(project);
    pool.projects
        .iter()
        .any(|entry| entry == "*" || entry.strip_prefix("projects/").unwrap_or(entry) == project)
}

#[cfg(test)]
mod pool_access_tests {
    use super::*;

    #[test]
    fn an_empty_pool_grant_is_compatible_and_an_explicit_one_is_enforced() {
        let mut pool = PoolSpec::default();
        assert!(pool_allows_project(&pool, "p1"));
        pool.projects = vec!["projects/p1".into()];
        assert!(pool_allows_project(&pool, "p1"));
        assert!(!pool_allows_project(&pool, "p2"));
        pool.projects = vec!["*".into()];
        assert!(pool_allows_project(&pool, "projects/p2"));
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PoolStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// What the agent found itself running — `lvm`, `zfs`, `ceph`, `directory`.
    /// Kept beside `spec.backend`: the spec is the requested implementation,
    /// while this value proves what the process actually opened.
    pub backend: String,
    pub capacity_gib: u64,
    /// Counted from the volumes this pool holds, never tracked as a running
    /// total — the same reason quota is counted rather than incremented.
    pub allocated_gib: u64,
    pub agent_version: String,
    pub last_heartbeat: Timestamp,
}

impl Observed for PoolStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
    fn self_owned(&self) -> bool {
        true
    }
}

impl Assigned for PoolSpec {}

pub type Pool = Resource<PoolSpec, PoolStatus>;

pub type Volume = Resource<VolumeSpec, VolumeStatus>;

/// Attaching a volume to an instance is its **own resource**, not a field on
/// either one.
///
/// This is the single most important shape in the storage model. A field on the
/// volume has two writers (the controller that wants it attached, the node that
/// knows whether it is) and no way to express "detached but the node still has
/// it open". As a resource with a finalizer, the sequence is forced: the
/// controller asks, the node acts and reports, the node releases the finalizer,
/// and only then does the object go. A crash anywhere in that leaves a truthful
/// object rather than a volume that cannot be reattached.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AttachmentSpec {
    pub volume: String,
    pub instance: String,
    /// The node that must open it — copied from the instance so the agent's
    /// watch filter is a single field.
    pub node: String,
    /// Where the volume's bytes are, mirrored from `volume.status.at`.
    ///
    /// Derived, never written by a client, and here rather than read from the
    /// volume for one reason: a node is not told about volumes. That is
    /// deliberate — see `assignment::is_pooled_collection`, whose own comment
    /// names this exact case ("a volume, to a node. Not shared and not this
    /// agent's, so the honest answer is nothing"). The node needs one field of
    /// one volume, so the field comes to it on the object it already holds.
    ///
    /// Same shape as `node` right above, and derived the same way: an attachment
    /// whose place disagrees with its volume's is a meaningless object, and
    /// derived it cannot be written down. Empty until the pool has provisioned
    /// the volume, which is what makes an attach wait rather than open a path
    /// nobody wrote.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub at: String,
    pub read_only: bool,
    /// What this volume may take, once its pool has had its say.
    ///
    /// Mirrored here for exactly the reason `at` is, and by the same
    /// controller: the node has to program a rate limiter on the device it
    /// opens, and it is told about neither the volume nor the pool. Computed
    /// once, where both are readable — see [`crate::throttle::effective`].
    ///
    /// Under QEMU the node gives an open disk these limits whenever it has
    /// others, so a change reaches a running guest. Cloud Hypervisor takes them
    /// only when the disk is attached.
    #[serde(default)]
    pub limits: crate::throttle::Limits,
    /// The pool of the volume and its node, when only that node reaches it.
    ///
    /// Mirrored here for the reason `at` is, and by the same controller: another node
    /// may have something of the same name at the same place, and would open that.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub only_on: Option<crate::reach::OnlyOn>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AttachmentStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// True only while the node has it open. There is no third value.
    pub attached: bool,
    /// `/dev/vdb` — what the guest sees, reported by the node.
    pub device: Option<String>,
    pub node: Option<String>,
    /// How the device is plugged into the guest, as its hypervisor says: the slot,
    /// the block sizes, the serial number and so on. A node the guest moves to while
    /// it runs gives it the same device. Empty where that is not needed or not known.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub device_options: std::collections::BTreeMap<String, String>,
}

impl Observed for AttachmentStatus {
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

pub type Attachment = Resource<AttachmentSpec, AttachmentStatus>;

/// The finalizer a node holds on an attachment until it has really let go.
pub const NODE_RELEASE_FINALIZER: &str = "node.velstra.io/release";
/// On an attachment the disk controller made, naming the instance that asked.
///
/// It exists so the controller can tell its own work from somebody else's. The
/// rule is "make what `spec.volumes` lists, remove what it no longer lists" —
/// and applied to *every* attachment that rule would tear out one a person made
/// by hand, which is a detach nobody asked for and, on a mounted filesystem, a
/// destructive one. Unmarked attachments are left alone for ever.
pub const MINTED_FOR: &str = "attachment.velstra.io/for";

/// On a volume: the one attachment that may open it, as [`holds`] writes it.
///
/// An attachment gets the place of its volume only while it is named here, and a
/// node opens nothing without a place. Another one is named only once this one is
/// no longer stored.
pub const HELD_BY: &str = "volume.velstra.io/held-by";

/// What [`HELD_BY`] says for this attachment. With its uid, because one made later
/// under the same name is another one.
pub fn holds(attachment: &Meta) -> String {
    format!("{}@{}", attachment.name, attachment.uid)
}

/// Which image source published this image.
///
/// Provenance is the one thing about an image that cannot be derived from the
/// object, so it is written down. Retention used to answer "did this source
/// make this" with `family` plus `source_url` — but a URL is a value an
/// operator edits when a mirror moves, and one anybody can copy: after an edit
/// a source stopped owning what it had published, and a tenant registering the
/// same public URL under the same family had their own image deprecated and
/// then deleted by the cell's retention.
pub const PUBLISHED_BY: &str = "image-source.velstra.io/by";

// ---- network -------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NetworkSpec {
    /// The VNI on the Velstra fabric. Assigned by the controller from the
    /// cell's range, never chosen by a tenant.
    pub vni: u32,
    /// What every guest on this network is told its link carries, in bytes.
    ///
    /// Reaches the guest and only the guest — DHCP option 26 and the netplan
    /// the metadata service writes. It is deliberately **not** sent to the
    /// fabric: the overlay's own sizing comes from the underlay MTU each node
    /// reads off its interface, which is a fact about a machine and not about
    /// a network.
    ///
    /// The two are related and nothing can join them centrally: the underlay
    /// is per node and two nodes may differ, so "does this fit" is answered on
    /// the node that carries the port, as a condition on that port, naming
    /// both numbers. The API refuses only what no wire could carry — below
    /// 1280 (IPv6's minimum) or above 9000 — because that much is knowable
    /// where the form is still open. The default is 1450: a 1500-byte wire
    /// less the 50 bytes a VXLAN header takes.
    ///
    /// Never clamped. Two nodes with different underlays would hand two guests
    /// on one segment two different MTUs, and an asymmetric MTU on one L2
    /// domain is a harder failure than the mismatch it hides.
    pub mtu: u32,
    /// This network carries addresses the world can reach.
    ///
    /// An operator's declaration and never a tenant's: a tenant that could mark
    /// a network external could mint itself a public range by writing a CIDR
    /// into a subnet. What it means is that the prefixes on this network's
    /// subnets are **real** — routed to this cell by whoever is above it — so
    /// an address taken from one is an address somebody can reach.
    #[serde(default)]
    pub external: bool,
    /// A bridge on the node, when this network is the machine's own wire rather
    /// than one the platform builds.
    ///
    /// Empty is the ordinary case: a **logical** network, whose guests get an
    /// address from this platform's IPAM and whose segment the fabric — or the
    /// node, as a first hop — carries. Set, and a guest's tap is put on a bridge
    /// the operator already made, where it is on whatever the machine is on: the
    /// house LAN, a VLAN, a lab network. Addresses then come from whatever
    /// serves that wire, and this platform hands out none.
    ///
    /// **An operator's declaration and never a tenant's**, for the same reason
    /// `external` is: a tenant that could name a bridge could put a guest onto
    /// the machine's own network, past every rule the platform has about who may
    /// talk to whom. It is the answer to "I just want this VM on my LAN" and it
    /// is exactly the answer that must not be self-service.
    ///
    /// A bridge that is **not there** is refused by the node rather than
    /// created: making one would mean deciding what goes in it, and the only
    /// safe answer to that involves the machine's uplink — which is how a node
    /// takes itself off the network.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host_bridge: String,
    /// How this cell tells the network above it where an address is.
    ///
    /// The cell's answer, which an individual address may override. See
    /// [`crate::public`] for what the two modes cost. Meaningless on a network
    /// that is not external, and ignored there rather than refused: a tenant
    /// network carrying the default value is not a mistake worth a sentence.
    #[serde(default)]
    pub announce: crate::public::Announce,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct NetworkStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    // There was a `programmed_on: Vec<String>` here, and nothing ever wrote it:
    // a list of nodes is an aggregate, and an aggregate is not a fact anybody
    // owns — every node in the cell would have been writing into one field,
    // which the one-writer rule forbids. It is the same shape that was removed
    // from `ImageStatus`, and the same answer applies if it is ever wanted
    // back: each node says what it holds, and the API adds them up on read.
}

impl Observed for NetworkStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
}

pub type Network = Resource<NetworkSpec, NetworkStatus>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubnetSpec {
    pub network: String,
    pub cidr: String,
    pub gateway: String,
    pub dns: Vec<String>,
    /// Addresses the platform will not hand out.
    pub reserved: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubnetStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    pub allocated: u32,
    pub available: u32,
}

impl Observed for SubnetStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
}

impl SubnetSpec {
    /// Whether an address is in this subnet, or a sentence that says it is not.
    pub fn holds(&self, address: std::net::IpAddr) -> Result<(), String> {
        match crate::network::Cidr::parse(&self.cidr) {
            Ok(range) if range.contains(address) => Ok(()),
            _ => Err(format!(
                "it is not in {}, the range of its subnet",
                self.cidr
            )),
        }
    }
}

pub type Subnet = Resource<SubnetSpec, SubnetStatus>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PortSpec {
    pub network: String,
    pub subnet: String,
    /// The node this port is assigned to — **derived**, never written by a
    /// client: it is the node holding the guest that uses the port, copied from
    /// that instance by the port controller.
    ///
    /// It is here because the access rule needs it. "The fact wins while it
    /// exists; the assignee may claim only when nobody holds it" leaves a port
    /// with neither unclaimable by anybody, which is what it was: every node's
    /// attempt to report on a port it was carrying was refused, and the port sat
    /// at `programmed: false` for ever while the guest ran perfectly. Same shape
    /// as `AttachmentSpec::node`, and derived the same way, so a port naming the
    /// wrong node is not something anybody can write.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Allocated by the IPAM controller, then never changed — an address that
    /// moves under a running guest is an outage.
    pub address: Option<String>,
    pub mac: Option<String>,
    pub security_groups: Vec<String>,
    /// Egress and ingress ceilings, in megabits. Multi-tenancy without these is
    /// one noisy neighbour away from an incident.
    pub rate_limit_mbit: Option<u32>,
}

/// Whether a port is waiting on anybody.
///
/// A port is declared before it is used: nothing programs one until a guest that
/// names it is running on a node, so a port on no guest sits at
/// `observedGeneration: 0` with no conditions — and every reader that treats
/// that as "waiting" is wrong about it. On a fresh cell that put a port on the
/// attention list the moment it was created and left it there, together with the
/// operation that made it, which could never finish.
///
/// It is the same argument `security::group_condition` already makes about a
/// group no node carries: reporting it as pending would be an alarm about
/// nothing — the kind that teaches people to ignore the real one.
///
/// Computed on read, like a group's, because no writer owns it: the node that
/// would report is precisely the node that does not exist yet.
pub fn port_condition(generation: u64, node: Option<&str>, programmed: bool) -> Condition {
    match (node, programmed) {
        (Some(node), true) => Condition::new(
            "Ready",
            crate::ConditionStatus::True,
            "Programmed",
            &format!("carried by {node}"),
            generation,
        ),
        (Some(node), false) => Condition::new(
            "Ready",
            crate::ConditionStatus::False,
            "NotProgrammed",
            &format!("{node} has the guest that uses it and has not programmed it yet"),
            generation,
        ),
        (None, _) => Condition::new(
            "Ready",
            crate::ConditionStatus::True,
            "Unused",
            "declared, and no guest is on it yet — nothing programs a port until \
             something uses it",
            generation,
        ),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PortStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    /// The node whose datapath carries it.
    pub node: Option<String>,
    /// True when the Velstra agent has the port in its maps.
    pub programmed: bool,
    pub tap_device: Option<String>,
    /// TCP ports on this guest that accepted a connection when the node last
    /// looked, of the ports something asked about.
    ///
    /// Written by the node holding the port, because it is the only party that
    /// can reach a guest on a tenant overlay — the control plane cannot, which
    /// is why this platform had no health checking at all. Only the ports a
    /// load balancer names are probed: a node that scanned its guests would be
    /// doing something nobody asked for, and slowly.
    ///
    /// Absent is not "unhealthy". A port nobody has asked about, a node too
    /// old to answer, a probe that has not run yet — all of them read as an
    /// empty list, and the balancer treats a pool it knows nothing about as a
    /// pool to send traffic to. Failing open is deliberate; see
    /// [`crate::loadbalancer::serving`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answering: Vec<u32>,
    /// What this port's firewall has turned away, as the node last counted.
    ///
    /// The question "why can my guest not reach that" had no answer anywhere
    /// on this platform: the rules were visible, what they *did* was not, and
    /// somebody debugging had to guess between a firewall, a route and a
    /// service that was not listening. A drop counter tells the three apart in
    /// one look.
    ///
    /// Absent means nothing is filtering this port — no rules, or a datapath
    /// that counts elsewhere. Deliberately not zero: zero says "nothing was
    /// dropped", and the truth there is "nothing was judged".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<Dropped>,
}

/// What one port's firewall has turned away, counted by the node.
///
/// Both directions, because they answer different questions: inbound is
/// somebody being kept out, outbound is the guest being kept in, and a person
/// debugging knows which one they meant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dropped {
    pub inbound_packets: u64,
    pub inbound_bytes: u64,
    pub outbound_packets: u64,
    pub outbound_bytes: u64,
}

impl Observed for PortStatus {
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

pub type Port = Resource<PortSpec, PortStatus>;

// ---- operation -----------------------------------------------------------

/// AIP-151: a long-running operation is a resource an operator can look at,
/// not a connection they must hold open.
///
/// While pending, its result is computed from the target's convergence. The
/// controller stores the first terminal result so later changes to the same
/// target cannot rewrite this request's history.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OperationSpec {
    /// The resource this operation is about.
    pub target: String,
    /// The generation of the target this operation is waiting for.
    pub target_generation: u64,
    pub verb: String,
    pub requested_by: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OperationStatus {
    pub observed_generation: u64,
    pub conditions: Vec<Condition>,
    pub done: bool,
    pub error: Option<String>,
    pub finished_at: Option<Timestamp>,
}

impl Observed for OperationStatus {
    fn observed_generation(&self) -> u64 {
        self.observed_generation
    }
    fn conditions(&self) -> &[Condition] {
        &self.conditions
    }
    fn owner(&self) -> Option<&str> {
        None
    }
    /// `done` is the whole of it: an operation reports it for exactly this
    /// reason, and it is set once whether the request succeeded or failed.
    fn settled(&self) -> bool {
        self.done
    }
}

pub type Operation = Resource<OperationSpec, OperationStatus>;

impl Assigned for ProjectSpec {}

impl Assigned for NodeSpec {}

impl Assigned for ImageSpec {}

impl Assigned for InstanceSpec {
    fn assigned_owner(&self) -> Option<&str> {
        self.node.as_deref()
    }
}

impl Assigned for AttachmentSpec {
    fn assigned_owner(&self) -> Option<&str> {
        Some(self.node.as_str())
    }
}

impl Assigned for NetworkSpec {}

impl Assigned for SubnetSpec {}

impl Assigned for PortSpec {
    fn assigned_owner(&self) -> Option<&str> {
        self.node.as_deref()
    }
}

impl Assigned for OperationSpec {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::{ConditionStatus, Placement, ResourceName};

    fn image(id: &str, family: &str, made_at: u64, state: ImageState) -> Image {
        let mut meta = Meta::new(
            ResourceName::parse(&format!("images/{id}")).unwrap(),
            Placement::new("eu-central", "cell-1"),
        );
        meta.created_at = crate::meta::Timestamp(made_at);
        Resource::new(
            meta,
            ImageSpec {
                family: family.into(),
                state,
                ..Default::default()
            },
            ImageStatus::default(),
        )
    }

    /// Whatever its status says: there is nowhere to fetch it from.
    #[test]
    fn an_image_that_names_no_place_is_not_verified() {
        let mut image = image("a", "", 100, ImageState::Active);
        image.spec.digest = format!("sha256:{}", "a".repeat(64));
        for (url, is_verified) in [("https://example.org/a", true), ("", false)] {
            image.spec.source_url = url.into();
            image.status.was_verified(&image.spec, 7);
            assert_eq!(image.status.is_verified_for(&image.spec), is_verified);
        }
    }

    /// The newest of a family is the newest one still in service. Publishing a
    /// replacement is the whole mechanism, and it only works if the family
    /// stops resolving to what it replaced.
    #[test]
    fn a_family_skips_an_image_that_was_superseded() {
        let old = image("a", "debian-13", 100, ImageState::Active);
        let new = image("b", "debian-13", 200, ImageState::Active);
        assert_eq!(
            newest_of_family([&old, &new], "debian-13").map(|i| i.meta.name.id()),
            Some("b")
        );

        let old = image("a", "debian-13", 100, ImageState::Active);
        let new = image("b", "debian-13", 200, ImageState::Deprecated);
        assert_eq!(
            newest_of_family([&old, &new], "debian-13").map(|i| i.meta.name.id()),
            Some("a"),
            "a family resolved to an image that had been deprecated"
        );
    }

    /// And a family with nothing in service resolves to nothing rather than to
    /// something retired — the caller is told there is no such family, which
    /// is true and actionable, instead of being handed bytes nobody maintains.
    #[test]
    fn a_family_of_only_retired_images_resolves_to_nothing() {
        let one = image("a", "debian-13", 100, ImageState::Obsolete);
        let two = image("b", "debian-13", 200, ImageState::Deprecated);
        assert!(newest_of_family([&one, &two], "debian-13").is_none());
    }

    /// Deprecating stops a family choosing it and nothing else; retiring is
    /// what closes the door.
    #[test]
    fn the_two_rungs_mean_different_things() {
        assert!(ImageState::Active.chosen_by_family());
        assert!(!ImageState::Deprecated.chosen_by_family());
        assert!(
            ImageState::Deprecated.usable(),
            "a deprecated image stopped being usable, which breaks every pinned digest"
        );
        assert!(!ImageState::Obsolete.usable());
    }

    fn instance(generation: u64, observed: u64) -> Instance {
        let mut meta = Meta::new(
            ResourceName::parse("projects/p1/instances/i1").unwrap(),
            Placement::new("eu-central", "cell-1"),
        );
        meta.generation = generation;
        Resource::new(
            meta,
            InstanceSpec {
                start_order: 0,
                machine_type: None,
                start_delay_s: 0,
                on_node_loss: Default::default(),
                console: false,
                devices: Vec::new(),
                vcpus: 2,
                memory_mib: 4096,
                ..Default::default()
            },
            InstanceStatus {
                running_size: None,
                hypervisor: None,
                console_tail: String::new(),
                console_bytes: 0,
                devices: Vec::new(),
                observed_generation: observed,
                ..Default::default()
            },
        )
    }

    #[test]
    fn convergence_is_the_only_thing_in_progress_means() {
        assert!(instance(3, 3).converged());
        let behind = instance(4, 3);
        assert!(!behind.converged());
        assert_eq!(behind.drift(), 1);
    }

    #[test]
    fn an_instance_that_was_never_reported_is_unknown_not_pending() {
        // The distinction matters: `Unknown` says nobody has looked yet, and it
        // is replaced by an observation. A `Pending` would be a claim about the
        // world made by something that cannot see it.
        let i = instance(1, 0);
        assert_eq!(i.status.state, InstanceState::Unknown);
        assert!(i.status.node.is_none());
    }

    #[test]
    fn only_the_reporting_node_owns_an_instances_status() {
        let mut i = instance(1, 1);
        i.status.node = Some("node-a".into());
        assert_eq!(i.status.owner(), Some("node-a"));
    }

    #[test]
    fn an_attachment_carries_its_own_truth() {
        // Neither the volume nor the instance says whether it is attached —
        // this object does, and only the node writes it.
        let a = Attachment::new(
            Meta::new(
                ResourceName::parse("projects/p1/attachments/a1").unwrap(),
                Placement::new("eu-central", "cell-1"),
            ),
            AttachmentSpec {
                volume: "projects/p1/volumes/v1".into(),
                instance: "projects/p1/instances/i1".into(),
                node: "node-a".into(),
                at: String::new(),
                read_only: false,
                limits: Default::default(),
                only_on: None,
            },
            AttachmentStatus::default(),
        );
        assert!(!a.status.attached);
        assert!(a.status.node.is_none(), "nobody has reported yet");
    }

    #[test]
    fn a_condition_carries_the_reason_onto_the_object() {
        let mut i = instance(2, 1);
        crate::meta::set_condition(
            &mut i.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::False,
                "NoCapacity",
                "no node in cell-1 has 4096 MiB free on one NUMA node",
                2,
            ),
        );
        let c = crate::meta::condition(&i.status.conditions, "Ready").unwrap();
        assert_eq!(c.reason, "NoCapacity");
        assert!(
            c.message.contains("NUMA"),
            "the sentence an operator reads is on the object"
        );
    }
}

#[cfg(test)]
mod pending_tests {
    use super::*;
    use crate::meta::{Meta, Placement, ResourceName};

    fn guest(spec_vcpus: u32, running: Option<RunningSize>) -> Instance {
        Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/instances/i1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            InstanceSpec {
                vcpus: spec_vcpus,
                memory_mib: 4096,
                root_disk_gib: 20,
                ..Default::default()
            },
            InstanceStatus {
                state: InstanceState::Running,
                running_size: running,
                ..Default::default()
            },
        )
    }

    /// The bug this exists for: a resize of a running guest used to be
    /// accepted, do nothing, and read as applied.
    #[test]
    fn resizing_a_running_guest_is_reported_rather_than_silently_ignored() {
        let g = guest(
            8,
            Some(RunningSize {
                vcpus: 4,
                memory_mib: 4096,
                root_disk_gib: 20,
            }),
        );
        let pending = pending_changes(&g);
        assert_eq!(pending.len(), 1, "{pending:?}");
        assert_eq!(pending[0].field, "vcpus");
        // The sentence carries both numbers, because "pending" without them is
        // a badge somebody dismisses.
        assert_eq!(pending[0].to_string(), "vcpus: 4 → 8");
    }

    #[test]
    fn a_guest_running_what_was_asked_for_has_nothing_pending() {
        let g = guest(
            4,
            Some(RunningSize {
                vcpus: 4,
                memory_mib: 4096,
                root_disk_gib: 20,
            }),
        );
        assert!(pending_changes(&g).is_empty());
    }

    /// A guest that is not running has nothing to differ from.
    ///
    /// Its next start gives it whatever the spec says, by construction — so
    /// reporting a pending change would be reporting one that does not exist.
    #[test]
    fn a_stopped_guest_has_nothing_pending_whatever_the_spec_says() {
        assert!(pending_changes(&guest(64, None)).is_empty());
    }

    #[test]
    fn every_size_field_is_compared_not_just_the_first() {
        let mut g = guest(
            8,
            Some(RunningSize {
                vcpus: 4,
                memory_mib: 2048,
                root_disk_gib: 10,
            }),
        );
        g.spec.memory_mib = 4096;
        g.spec.root_disk_gib = 20;
        let fields: Vec<&str> = pending_changes(&g).iter().map(|c| c.field).collect();
        assert_eq!(fields, ["vcpus", "memoryMib", "rootDiskGib"]);
    }
}
