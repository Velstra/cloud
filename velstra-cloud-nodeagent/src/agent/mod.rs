//! The loop on the node.
//!
//! One shape, and everything else in this crate exists to serve it:
//!
//! ```text
//! observe this machine → ask the pure function what to do → do it → report status
//! ```
//!
//! Three properties fall out of that and are worth stating, because each one is
//! a thing the systems this replaces do differently and pay for:
//!
//! 1. **The node is the only source of what is on the node.** Nothing here
//!    remembers what it did. `observed` is re-derived from the VMM and the
//!    datapath on every pass, so an agent that is killed mid-action, restarted,
//!    upgraded or moved to a different binary comes back knowing exactly as much
//!    as it did before: whatever the machine says. There is no local database to
//!    disagree with the machine, and therefore no reconciliation between two
//!    local truths.
//! 2. **Nothing is a command.** The agent receives objects, not RPCs. No
//!    controller ever calls a node — which is why a controller may die at any
//!    point without leaving a half-delivered instruction, and why an agent that
//!    was unreachable for an hour needs no catch-up protocol. It reads the
//!    objects and closes the gap.
//! 3. **Work is proportional to this node's own objects.** A pass is a loop over
//!    the objects assigned to *this* node. Nothing here scales with the number
//!    of nodes, instances or tenants in the cell.
//!
//! On (3) there is one honest caveat in this build: [`velstra_cloud_store`]
//! offers a prefix `list` and a prefix `watch`, so the *fetch* is cell-wide even
//! though the work is not. The seam for fixing that is [`Agent::concerns_me`]
//! and the list calls in [`Agent::resync`] — when the cell gateway grows a
//! node-scoped list and watch, they move there and nothing else in this file
//! changes.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub use deadline::Deadline;
use velstra_cloud_model::{
    access::Writer,
    disk_id,
    meta::{Condition, ConditionStatus, Placement, set_condition},
    migration::{MigrationSpec, MigrationStatus},
    reconcile::{Action, instance_condition, reconcile_attachment, reconcile_instance},
    references::stranger_in,
    resources::{
        Attachment, AttachmentSpec, AttachmentStatus, Instance, InstanceSpec, InstanceStatus,
        NODE_RELEASE_FINALIZER, NodeSpec, NodeStatus, Port, PortSpec, PortStatus,
    },
    root_disk as guests_disk,
};
use velstra_cloud_store::{Store, TypedStore};
use which_disk::{Files, InPlace};

use crate::{
    cell::{CellReader, StoreCell},
    clock::{self, Moment},
    guests,
    guests::GuestRegistry,
    host::{CloudInitSeed, Datapath, HostError, HostState, Nic, ProgrammedPort, VmRequest, Vmm},
    lease::Lease,
    progress::{self, Progress},
};

mod arrival;
mod asked;
mod ceph;
mod closed;
mod deadline;
mod firewall;
mod guarding;
mod hardware;
mod known;
mod left_disks;
mod members;
mod migrate;
mod open_disks;
mod power_button;
mod reading;
mod remembered;
mod returned;
mod room;
mod root_disk;
mod status;
mod taking;
mod volumes;
mod which_disk;
mod whose;
mod wiring;
mod writing;

use closed::Closed;
use migrate::Moving;
use reading::{CellView, Known, NoWire};
use status::{
    attachment_condition, fetching_condition, has_let_go, host_condition, not_let_go,
    observe_instance, release_condition,
};

/// How often a single object may be pushed forward within one pass.
///
/// Convergence is deliberately allowed to take several rounds inside a pass —
/// image, disk, ports, then the guest — because a create that needed four
/// resync intervals to boot would make the interval a latency knob, and a
/// latency knob is how a cluster ends up resyncing every 200ms. The cap is
/// there because a host that reports the work as undone after doing it would
/// otherwise spin forever; hitting it is a fault on the object, not a retry.
const ROUNDS: usize = 4;

/// How soon an agent that was started after its fencing deadline asks again.
const TRY_AGAIN_AFTER: Duration = Duration::from_secs(4);

/// What one pass did. Counters rather than a log, so a test can state a
/// property ("a converged node does nothing") as an assertion.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pass {
    /// Actions performed on this machine.
    pub actions: usize,
    /// Status writes accepted.
    pub reports: usize,
    /// Writes that lost a compare-and-swap. Not an error: somebody changed the
    /// object while we were acting, and the next pass sees the new one.
    pub conflicts: usize,
    /// Writes the store refused on ownership grounds. Always worth an
    /// operator's attention — it means two parties disagree about who runs
    /// this object.
    pub refused: usize,
    /// Actions the machine could not carry out. The reason is on the object.
    pub failures: usize,
}

/// Who this agent is, and how eagerly it re-reads the world.
#[derive(Clone, Debug)]
pub struct AgentConfig {
    pub node: String,
    pub placement: Placement,
    /// The full sweep interval. Watch events drive the common case; this is the
    /// floor under everything a watch can miss — a dropped connection, a
    /// compaction, a change made while the process was not running.
    pub resync: Duration,
    pub agent_version: String,
    /// Where this node answers a console attach, as `host:port`.
    ///
    /// The address actually bound and actually reachable, filled in by the
    /// process once its listener is up — not what was asked for on a command
    /// line, because a node that could not have the port it wanted must
    /// advertise what it got. Empty means this node serves no console, which is
    /// a real answer: the API then says so rather than offering a button that
    /// leads nowhere.
    pub console_endpoint: String,
    /// Whether the console listener above speaks TLS. See
    /// [`Agent::set_console_tls`].
    pub console_tls: bool,
    /// Whether this machine's state directory is storage every node reaches.
    /// Told, never worked out — see the flag's own documentation.
    pub shared_state: bool,
    /// How often to look at a live transfer that involves this node.
    pub transfer_poll: Duration,
    /// How often to ask whether a guest that is on its way here runs by now.
    /// This is how long it may have no network after it moved, so it is short.
    pub arrival_poll: Duration,
    /// How long after beginning a transfer it may be begun again.
    pub resend_after: Duration,
    pub disk_transfer: Option<crate::disk_transfer::Config>,
    /// The keys an image's signature must verify under before this node fetches
    /// it. Judged here as well as at the API, because a node's copy of the
    /// cell is what it acts on, and a store written around the API is still a
    /// store this node reads.
    pub image_signing_keys: Vec<velstra_cloud_model::images::SigningKey>,
    /// Refuse to fetch an image that carries no signature at all.
    pub require_signed_images: bool,
    /// How this node fetches the images its guests are made from.
    pub fetching: crate::image_fetch::Fetching,
    /// How long a cached image nothing here needs is kept, in seconds.
    ///
    /// Zero keeps everything, which is what this node did before there was a
    /// sweep at all: the cache grew with every distinct image ever booted here
    /// and never shrank, on the filesystem the guests' disks live on.
    pub image_keep_seconds: u64,
    /// Where this node writes the Ceph client files the cell publishes —
    /// `ceph.conf` and `keyring` — for QEMU to open volumes with. `None`
    /// writes nothing, which is right for a test and wrong for a machine.
    pub ceph_client_dir: Option<std::path::PathBuf>,
    /// Where a build this machine is told to run is fetched to before it is
    /// verified and applied. Under the state directory: a gigabyte that is
    /// not on the volatile root of an appliance.
    pub updates: crate::update::Place,
    /// Where this node keeps what it has to know about its guests while the cell
    /// does not answer. `None` keeps it for as long as the agent lives.
    pub guests_file: Option<std::path::PathBuf>,
    /// How often a guest's utilisation is *reported*, in milliseconds.
    ///
    /// Five minutes, which is what every cloud calls basic monitoring. It is a
    /// separate cadence from the resync on purpose: every counter in a reading
    /// moves on every pass, so reporting one per resync would be a status
    /// write per guest per pass — a hundred guests on a thirty-second loop is
    /// three writes a second of traffic counters, waking every watcher in the
    /// cell. The reading is worth having and it is not worth that.
    pub usage_every_ms: u64,
    /// How long a pass may be at one thing without getting further, or all of them
    /// give up before they have done anything, until this node says that it is not
    /// ready. See [`crate::progress`].
    pub stuck_after: Duration,
    /// See [`velstra_cloud_model::resources::NodeStatus::reached_at`].
    pub reached_at: Vec<String>,
}

impl AgentConfig {
    pub fn new(node: &str, region: &str, cell: &str) -> Self {
        Self {
            node: node.to_string(),
            placement: Placement::new(region, cell),
            resync: Duration::from_secs(30),
            agent_version: env!("CARGO_PKG_VERSION").to_string(),
            console_endpoint: String::new(),
            console_tls: false,
            shared_state: false,
            transfer_poll: Duration::from_secs(2),
            arrival_poll: Duration::from_millis(50),
            resend_after: Duration::from_secs(30),
            disk_transfer: None,
            image_signing_keys: Vec::new(),
            require_signed_images: false,
            fetching: Default::default(),
            // A month. Long enough that a base image booted now and then is
            // never re-fetched in practice; short enough that a node does not
            // carry a year of one-off images.
            image_keep_seconds: 30 * 24 * 60 * 60,
            usage_every_ms: 5 * 60 * 1000,
            // Longer than anything takes that does not say how far it is.
            stuck_after: Duration::from_secs(5 * 60),
            reached_at: Vec::new(),
            ceph_client_dir: None,
            updates: crate::update::Place::new("/var/lib/velstra/updates".as_ref(), node, false),
            guests_file: None,
        }
    }
}

/// Why a node is not ready that is heard and does nothing.
const PASS_IS_STUCK: &str = "PassIsStuck";

impl Agent {
    /// Make this node the first hop for the segments its guests are on.
    ///
    /// Off by default, and that is the safe default rather than the useful one:
    /// a node that starts routing and translating a tenant's frames because
    /// nobody said otherwise is a node that quietly overrode the cell's network
    /// design. `quickstart` turns it on, because a home cell has no fabric and a
    /// guest nobody can reach is not a guest.
    pub fn as_first_hop(mut self, prefix: &str) -> Self {
        self.localnet = Some(crate::localnet::LocalNet::new(prefix));
        self
    }

    /// The same, with the first hop handed over — see [`crate::localnet::LocalNet::in_dir`].
    pub fn with_first_hop(mut self, localnet: crate::localnet::LocalNet) -> Self {
        self.localnet = Some(localnet);
        self
    }

    /// Make the far end of every wire this node carries.
    ///
    /// Idempotent and computed whole every time — see [`crate::localnet`] — so
    /// calling it twice in a pass costs a handful of `ip` calls and leaves the
    /// machine where it was. That matters, because it is called at two moments
    /// on purpose: once before this node's guests are acted on, and again the
    /// instant a port is programmed.
    ///
    /// The second call is the fix for a race that looked like a metadata bug for
    /// a long time. A guest starts in the **same pass** as the tap it runs on,
    /// so a picture of the segments built before that pass acted cannot contain
    /// the tap — and the bridge, the gateway address and the route to
    /// `169.254.169.254` all arrived a resync later. A stock cloud image does
    /// its entire cloud-init inside fifteen seconds, finds nothing, and comes up
    /// with no user and no SSH key.
    /// Answers whether the machine now looks the way it should, so a caller with
    /// a pass to count against can count it. A node that could not make the far
    /// end has guests that will boot and reach nothing, which is a failure of
    /// the pass and not a detail of it.
    /// Hold a listener for every balancer this node can serve, and let go of
    /// the ones it cannot.
    ///
    /// **Only on the local datapath.** A cell with a fabric has its balancers
    /// programmed there, by the controller, and a second one here would be two
    /// things answering for one address. `self.localnet` is what says which
    /// cell this is.
    ///
    /// Started and stopped rather than reconfigured: a listener is cheap to
    /// replace and a half-updated one is a bug nobody can see. The plan is
    /// stable across passes, so an unchanged world starts nothing.
    async fn balance(&self, cell: &CellView) {
        // Nor when it cannot be said what there is to answer for, or whom a
        // member lets in: the listeners that are up stay up.
        if self.localnet.is_none() || !cell.knows_balancers() || !cell.rules.is_known() {
            return;
        }
        let ports = &cell.judged_ports();
        let answering: BTreeMap<String, Vec<u32>> = ports
            .iter()
            .map(|(name, port)| (name.clone(), port.status.answering.to_vec()))
            .collect();
        // Only a segment leads to a guest here, so no wire is asked for.
        let no_wires = BTreeMap::new();
        let ways = self.ways_to_guests(cell, &no_wires);
        let way = |name: &str, port: &Port| ways.to(name, port);
        // The same resolution the firewall gets, so what a member admits
        // through the VIP and what it admits on the wire are one answer.
        let allowed = |port: &Port| {
            // Not reached for the ports in `judged`; closed if it ever is.
            let closed = |_| velstra_cloud_model::security::Allowed {
                restricted: [velstra_cloud_model::security::Direction::Ingress].into(),
                ..Default::default()
            };
            cell.rules.allowed_for(&port.spec).unwrap_or_else(closed)
        };
        let want = crate::balancer::plan(&cell.balancers(), ports, &way, &answering, &allowed);

        let wanted: BTreeMap<std::net::SocketAddr, crate::balancer::Service> =
            want.into_iter().map(|s| (s.at, s)).collect();
        // Let go first: an address on its way out may be the one an address on
        // its way in needs. The lock is not held across the bind below — an
        // await inside it would make this future non-Send, and the reason to
        // want that is only convenience.
        let stale: Vec<std::net::SocketAddr> = {
            let held = self.balancing.lock().expect("the map is never poisoned");
            held.iter()
                .filter(|(at, running)| wanted.get(at) != Some(&running.service))
                .map(|(at, _)| *at)
                .collect()
        };
        for at in stale {
            let running = {
                let mut held = self.balancing.lock().expect("the map is never poisoned");
                held.remove(&at)
            };
            if let Some(running) = running {
                tracing::info!(%at, balancer = %running.service.balancer, "no longer balancing");
                running.stop();
            }
        }
        for (at, service) in wanted {
            if let Some(running) = self
                .balancing
                .lock()
                .expect("the map is never poisoned")
                .get(&at)
            {
                running.take(&service);
                continue;
            }
            // Only what actually bound goes in the map, because the map is what
            // this node reports as served. A listener that could not take its
            // address is not a service, and saying it is sends somebody looking
            // at the wrong end of the problem.
            if let Some(running) = crate::balancer::start(service).await {
                self.balancing
                    .lock()
                    .expect("the map is never poisoned")
                    .insert(at, running);
            }
        }
    }

    /// The far end of every wire on this machine, and what may cross it.
    ///
    /// What cannot be worked out for one port is held for that port, with the
    /// segment it is on, and written like the rest: see [`firewall`].
    async fn ensure_first_hop(&self, cell: &CellView, taps: &BTreeMap<String, String>) -> bool {
        let Some(localnet) = &self.localnet else {
            return true;
        };
        // Whether the kernel can track a bridged flow. Asked until it can, and
        // said once that it cannot.
        if !localnet.filters_same_segment()
            && !localnet.verify_same_segment_filtering().await
            && !self.said_no_tracking.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                "nf_conntrack_bridge is not loaded, so guests with security-group rules do not \
                 start on this node, and those that run exchange nothing with their neighbours"
            );
        }
        let judged = match self.guarded(cell, taps) {
            Ok(judged) => judged,
            Err(why) => {
                tracing::error!(
                    "this node's bridges, addresses and firewall are left as they are, \
                     because what they should be cannot be worked out: {why}"
                );
                return false;
            }
        };
        // Which segments are up with a guest on them, so an arrival whose range
        // overlaps one of them is the one refused, never the tenant already here.
        let standing = localnet.standing_now(cell.subnets.keys()).await;
        let itself = cell.place.itself.as_ref();
        let mut held = localnet
            .recorded()
            .map(|recorded| recorded.segments_of(&judged.held))
            .unwrap_or_default();
        for segment in &mut held {
            let may_stay = |at: &std::net::IpAddr| cell.place.is_needed(*at).is_none();
            segment.vips.retain(may_stay);
            segment.public.retain(may_stay);
        }
        let (balancers, unsure) = cell.balancers_for_addresses();
        // A guest on its way here needs its segment before it arrives, and its ports
        // are the other node's until then.
        let arriving = cell.arriving_ports.iter();
        let ports: BTreeMap<_, _> = arriving
            .chain(&cell.ports)
            .map(|(name, port)| (name.clone(), port.clone()))
            .collect();
        let (subnets, kept) = self.as_set_up_here(cell, localnet);
        let mut layout = crate::localnet::layout_beside(
            &ports,
            &subnets,
            &cell.networks,
            taps,
            &balancers,
            // The routed public addresses this node's guests hold: the segment
            // holding such a guest answers for its next hop and routes back in.
            &cell.floating_for_ports(),
            &crate::localnet::Here {
                standing: &standing,
                held: &held,
                networks: itself.map(|itself| itself.networks.as_slice()),
                kept: &cell.place.kept,
            },
        );
        for (name, port) in ports.iter().filter(|(name, _)| taps.contains_key(*name)) {
            if let Some(in_use) = kept.get(&port.spec.subnet) {
                let refused = layout.refused.entry(name.clone());
                refused.or_insert_with(|| in_use.clone());
            }
        }
        self.note_ranges_in_use(layout.refused);
        let segments = layout.segments;
        self.known.reads.held(judged.why);
        match localnet.apply(&segments, &judged.guarded, &unsure).await {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, "could not make this node the first hop");
                false
            }
        }
    }
}

/// Whether this agent may touch an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ownership {
    /// The stored status says this node owns it. Act.
    Mine,
    /// A controller assigned it here, but the status is owned by nobody or by
    /// another node. Report — the store's answer to that report is how this
    /// node learns whether the handover has completed — and do nothing else.
    Claim,
    /// Not ours in any sense.
    Skip,
}

/// Just the tap devices, for the many places that need to know a port is
/// carried and nothing more.
fn taps_of(programmed: &BTreeMap<String, ProgrammedPort>) -> BTreeMap<String, String> {
    programmed
        .iter()
        .map(|(port, p)| (port.clone(), p.tap.clone()))
        .collect()
}

/// Three answers with a store read behind each — the node's declared CPU
/// baseline, the PCI addresses this guest is to be given, and where its root
/// disk is — carried together so that [`Agent::vm_request`] stays a pure
/// builder over what the pass already holds. Separating them is the point:
/// everything else that function reads is on the objects it was handed, and a
/// builder that went looking would be one nothing could test.
pub(super) struct Resolved {
    pub baseline: Option<velstra_cloud_model::cpu::CpuLevel>,
    pub devices: Vec<String>,
    pub boot_disk: Option<String>,
    pub machine_type: Option<String>,
}

pub struct Agent {
    config: AgentConfig,
    writer: Writer,
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
    ports: TypedStore<PortSpec, PortStatus>,
    /// Written, not read: what this node reports about a capture it is making.
    captures: TypedStore<
        velstra_cloud_model::capture::CaptureSpec,
        velstra_cloud_model::capture::CaptureStatus,
    >,
    nodes: TypedStore<NodeSpec, NodeStatus>,
    /// Written, not read: the destination of a migration owns its status and
    /// reports on it. What this node is *told* about migrations comes through
    /// `cell`, which hands it only the ones naming it.
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    /// Written, not read: what this gateway reports about the sessions it
    /// speaks. What it is told comes through `cell`, like everything else.
    bgp_peers: TypedStore<
        velstra_cloud_model::resources::BgpPeerSpec,
        velstra_cloud_model::resources::BgpPeerStatus,
    >,
    /// Everything this node *reads* about the cell, and the only thing that ever
    /// grew with the cell rather than with this node's own work. See
    /// [`crate::cell`] for the two ways it can be answered and why it matters.
    cell: Arc<dyn CellReader>,
    /// What the reads through `cell` last said, for the passes in which one of
    /// them does not answer. See [`known`].
    known: Known,
    /// Whether the guests here are still this node's, after it was away.
    returned: Arc<returned::Returned>,
    /// The CPU baseline this node's own object last declared; `None` until it
    /// has been read once.
    baseline: std::sync::Mutex<Option<Option<velstra_cloud_model::cpu::CpuLevel>>>,
    /// Moving this machine to what it is wanted to run. See `update`.
    updater: crate::update::Updater,
    vmm: Arc<dyn Vmm>,
    datapath: Arc<dyn Datapath>,
    /// The far end of the wire, when this node is it. `None` is the fabric case
    /// and the deliberate dead end — see [`crate::localnet`], which is also
    /// where the reason a guest on a first-hop-less node cannot be logged into
    /// is written down.
    localnet: Option<crate::localnet::LocalNet>,
    /// Whether it has been said that this node cannot track what two guests on
    /// one bridge exchange. See
    /// [`crate::localnet::LocalNet::verify_same_segment_filtering`].
    said_no_tracking: AtomicBool,
    /// What this node keeps its guests from. See [`guarding`].
    guarding: Option<guarding::Guarding>,
    /// What it keeps free of them beside the networks it is on. See [`wiring`].
    keeping: Arc<crate::keeping::Keeping>,
    /// The ports the local datapath last refused a segment, by name, because
    /// their range overlaps one already on this node or a network of the node
    /// itself. Written by the pass that
    /// lays the segments out and read by the two that must agree with it: the
    /// port's own report, and the guests the metadata service and DHCP answer.
    /// See [`crate::localnet::layout`].
    range_in_use: std::sync::Mutex<BTreeMap<String, crate::localnet::InUse>>,
    closed_ports: closed::ClosedPorts,
    /// The networks this node is on itself, as it last could tell. See [`wiring`].
    host_networks: std::sync::Mutex<Vec<velstra_cloud_model::resources::HostNetwork>>,
    /// The objects whose address this node does not carry, and why. For the log, which
    /// says it once.
    turned_away: std::sync::Mutex<BTreeMap<String, String>>,
    /// What this machine is said to be instead of looking. For tests.
    pretended: Option<crate::localnet::Itself>,
    /// The PCI devices it gave to guests that have not ended since. See [`hardware`].
    given: hardware::Given,
    guests: GuestRegistry,
    /// How this node runs Ceph's own tools. A field so a test can point it at
    /// something that is not `cephadm`, and so the pass does not construct one
    /// per call.
    cephadm: crate::cephadm::CephAdmin,
    /// An agent whose Ceph reads come back filtered says so once. A
    /// configuration mistake repeated every resync would bury everything else.
    warned_about_ceph_reads: AtomicBool,
    /// Whether the "can this agent read the cell at all" probe has been made.
    /// Once per process: it tests a configuration fact, not a runtime one.
    probed_ceph_reads: AtomicBool,
    /// An agent that cannot write its own node object says so once. Repeating
    /// it every resync would bury everything else in the journal.
    warned_about_node: AtomicBool,
    /// Where status reports go. `None` is the direct-store default — this agent
    /// writes to the store as `Writer::agent`, and the store judges it. `Some` is
    /// `--api` mode: reports go through the API as this node's own token, which
    /// authenticates them rather than trusting a self-declared identity. See
    /// [`crate::sink`].
    sink: Option<Arc<dyn crate::sink::StatusSink>>,
    /// When this agent last managed to report its own node object.
    ///
    /// The watchdog's only input, and the reason it needs nothing from anybody:
    /// a node that cannot reach the control plane cannot be *told* to stop, so
    /// it has to decide by itself, against its own clock. Milliseconds since
    /// the epoch, in an atomic because the pass that updates it and the loop
    /// that reads it are not the same task.
    ///
    /// Starts at the moment the agent was built. An agent that has never
    /// managed to report is one that has not been trusted with anything yet,
    /// and giving it a grace period from startup is what stops a control plane
    /// that is merely slow to come up from taking every guest down with it.
    lease: Lease,
    /// Whether the guests here are about to be stopped and this agent has only
    /// just begun. Then it asks again at once. See [`ha::may_try_again`].
    ///
    /// [`ha::may_try_again`]: velstra_cloud_model::ha::may_try_again
    try_again: AtomicBool,
    /// How far the pass is that is under way.
    progress: Progress,
    /// The cell's names, refreshed every pass and read by the resolver.
    names: crate::dns::Names,
    /// The balancer listeners this node is holding open, by the socket they
    /// bound. Kept because a listener is a running task and the pass has to be
    /// able to tell "already serving this" from "serve this now".
    balancing: std::sync::Mutex<BTreeMap<std::net::SocketAddr, crate::balancer::Running>>,
    /// The guests this node asked to power down for a cold move, by instance.
    /// See [`power_button`].
    ///
    /// Process-local on purpose, and the same shape as the `sending` guard: it
    /// is an observation about what this machine has already done, not a fact
    /// about the cell. An agent restarted mid-handover asks again, which is
    /// right — level-triggered, and a power button pressed twice costs nothing
    /// where pressing it four times a second for ever does.
    handover_asked: std::sync::Mutex<BTreeMap<String, power_button::Asked>>,
    /// What cold moves have left here, as the last pass has found it. `None` until one
    /// has looked.
    left_disks: std::sync::Mutex<Option<left_disks::LeftDisks>>,
    /// Files called like a root disk that are not known to be one of the guest.
    other_disks: which_disk::OtherDisks,
    disk_copies: std::sync::Mutex<BTreeMap<String, tokio::task::JoinHandle<Result<(), String>>>>,
    /// The last reason a moving guest was warned about, so that a pass every
    /// two seconds does not repeat it.
    said_about: std::sync::Mutex<BTreeMap<String, String>>,
    /// Since when this node has known, by migration, that nothing more comes
    /// from the source. Forgotten when the agent is replaced, which waits longer
    /// and ends nothing early.
    asked_at: std::sync::Mutex<BTreeMap<String, Moment>>,
    /// When a transfer was last begun, by migration uid. Only so that it is not
    /// begun again a second later; an agent that forgets it loses nothing.
    sent_at: std::sync::Mutex<BTreeMap<String, (std::time::Instant, u32)>>,
    /// Whether a live transfer involves this node, and the next pass should not
    /// wait for an event: a hypervisor that is done does not write to the cell.
    transfer_open: AtomicBool,
    /// The guests on their way here, watched between the passes. See [`arrival`].
    arrivals: arrival::Arrivals,
    /// Which guests it is over for, and what ends them.
    deadline: Arc<Deadline>,
    /// The half of the host that speaks BGP, when it has one. `None` — the
    /// default, and every test's — makes the whole pass a no-op: a machine
    /// with no routing daemon must never be asked to reload one.
    bgp: Option<Arc<dyn crate::bgp::BgpSpeaker>>,
    /// What the speaker was last asked to say, so a settled cell reloads
    /// nothing. Process-local like `handover_asked`: an observation about what
    /// this machine already did.
    bgp_applied: std::sync::Mutex<Option<crate::bgp::BgpDesired>>,
}

impl Agent {
    /// Reads the store directly, which is what this did from the beginning.
    /// [`Agent::reading`] is the same agent pointed at something that hands it
    /// only its own share.
    pub fn new(
        store: Arc<dyn Store>,
        config: AgentConfig,
        vmm: Arc<dyn Vmm>,
        datapath: Arc<dyn Datapath>,
    ) -> Self {
        let reader = Arc::new(StoreCell::new(
            store.clone(),
            &config.placement.cell,
            &config.node,
        ));
        Self::reading(store, config, vmm, datapath, reader)
    }

    pub fn reading(
        store: Arc<dyn Store>,
        config: AgentConfig,
        vmm: Arc<dyn Vmm>,
        datapath: Arc<dyn Datapath>,
        reader: Arc<dyn CellReader>,
    ) -> Self {
        let cell = config.placement.cell.clone();
        let deadline = Arc::new(Deadline::open(
            config.guests_file.clone(),
            &cell,
            &config.node,
        ));
        Self {
            writer: Writer::agent(&config.node),
            balancing: std::sync::Mutex::new(BTreeMap::new()),
            instances: TypedStore::new(store.clone(), &cell, "instances"),
            attachments: TypedStore::new(store.clone(), &cell, "attachments"),
            ports: TypedStore::new(store.clone(), &cell, "ports"),
            captures: TypedStore::new(store.clone(), &cell, "captures"),
            nodes: TypedStore::new(store.clone(), &cell, "nodes"),
            bgp_peers: TypedStore::new(store.clone(), &cell, "bgp-peers"),
            migrations: TypedStore::new(store, &cell, "migrations"),
            cell: reader,
            known: Known::new(),
            baseline: std::sync::Mutex::new(None),
            updater: crate::update::Updater::new(config.updates.clone()),
            config,
            vmm,
            datapath,
            localnet: None,
            said_no_tracking: AtomicBool::new(false),
            guarding: None,
            keeping: Arc::default(),
            range_in_use: std::sync::Mutex::new(BTreeMap::new()),
            closed_ports: closed::ClosedPorts::default(),
            host_networks: std::sync::Mutex::new(Vec::new()),
            turned_away: std::sync::Mutex::new(BTreeMap::new()),
            pretended: None,
            given: hardware::Given::default(),
            guests: GuestRegistry::new(),
            cephadm: crate::cephadm::CephAdmin::default(),
            warned_about_ceph_reads: AtomicBool::new(false),
            probed_ceph_reads: AtomicBool::new(false),
            warned_about_node: AtomicBool::new(false),
            sink: None,
            handover_asked: std::sync::Mutex::new(BTreeMap::new()),
            left_disks: std::sync::Mutex::new(None),
            other_disks: Default::default(),
            disk_copies: std::sync::Mutex::new(BTreeMap::new()),
            said_about: std::sync::Mutex::new(BTreeMap::new()),
            asked_at: std::sync::Mutex::new(BTreeMap::new()),
            sent_at: std::sync::Mutex::new(BTreeMap::new()),
            transfer_open: AtomicBool::new(false),
            arrivals: arrival::Arrivals::default(),
            lease: deadline.lease(),
            try_again: AtomicBool::new(false),
            progress: Progress::default(),
            names: crate::dns::Names::new(),
            returned: deadline.returned.clone(),
            deadline,
            bgp: None,
            bgp_applied: std::sync::Mutex::new(None),
        }
    }

    /// Take the deadline that is being watched already, instead of one of its own.
    pub fn with_deadline(mut self, deadline: Arc<Deadline>) -> Self {
        self.lease = deadline.lease();
        self.returned = deadline.returned.clone();
        self.deadline = deadline;
        self
    }

    /// Give this agent a routing daemon to keep honest. Production hands it
    /// FRR; a test hands it a fake; most machines never get one at all.
    pub fn with_bgp(mut self, speaker: Arc<dyn crate::bgp::BgpSpeaker>) -> Self {
        self.bgp = Some(speaker);
        self
    }

    /// Route this agent's status reports through `sink` — the API — instead of
    /// straight to the store.
    ///
    /// This is what makes `--api` mode a trust boundary: with it, a report is
    /// authenticated as this node's own token and the API refuses anything that
    /// is not this node's, so the credential a node holds can write only its own
    /// objects. Without it (the default), the agent writes to the store directly
    /// and the store judges a self-declared identity — the single-operator phase.
    ///
    /// Reads follow the same seam through [`Agent::reading`]; a `--api` agent uses
    /// the API for both.
    pub fn with_status_sink(mut self, sink: Arc<dyn crate::sink::StatusSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Point the Ceph pass at different binaries.
    ///
    /// Exists for the tests, and it is the honest seam: `cephadm` and `ceph` are
    /// the entire interface to Ceph, so a test that substitutes them is testing
    /// the real argv the real pass builds — rather than a trait that could
    /// drift from what the commands actually are.
    pub fn with_ceph_tools(mut self, admin: crate::cephadm::CephAdmin) -> Self {
        self.cephadm = admin;
        self
    }

    /// How often this node writes its heartbeat, which is **not** how often it
    /// reconciles.
    ///
    /// The two used to be the same number, and that was the bug. A node's
    /// heartbeat happens to be written by the reconcile pass, and the platform
    /// judges a node gone after
    /// [`velstra_cloud_model::ceph::NODE_STALE_AFTER_MS`] — so an operator who
    /// lengthened the interval to quieten a large cell made every node in it
    /// permanently dead. The Ceph deployment then blocks on the first stale
    /// node it walks, and a blocked step halts everything behind it: total,
    /// silent, and survivable only on a single-node cluster, so it fails in
    /// exactly the configuration least likely to be tested.
    ///
    /// The first fix was to shorten the reconcile interval to match, which is
    /// the wrong end. An operator who asked for a long interval asked to cut
    /// *list* load, and overriding that would hand them twenty times the load
    /// they were avoiding — in a cell that may have no Ceph cluster and never
    /// will. So the cadences are separate instead: the reconcile keeps the
    /// interval it was given, and the heartbeat runs at whatever is short
    /// enough to stay true, which is O(1) — one read and one write of this
    /// node's own object, and none of the list calls that make a pass cost
    /// anything.
    pub fn heartbeat_interval(&self) -> std::time::Duration {
        let longest =
            std::time::Duration::from_millis(velstra_cloud_model::ceph::longest_useful_resync_ms());
        let wanted = self.config.resync.min(longest);
        match self.lease.fence_after_s() {
            0 => wanted,
            // A few of them have to be missed before guests are ended for it.
            fence_after_s => wanted.min(Duration::from_secs(fence_after_s.into()) / 4),
        }
    }

    /// Say this node is still here, and nothing else.
    ///
    /// Deliberately not a small reconcile: it reads one object and writes one
    /// field. A conflict is not worth reporting — the other writer is this same
    /// agent's own pass, which has just written a fresher heartbeat than this
    /// one would have.
    async fn touch_heartbeat(&self) {
        let stored = match self.own_node().await {
            Ok(Some(stored)) => stored,
            // A node that is not there is not this agent's to invent, and is
            // silent by design. A read that *failed* is different — the store is
            // unreachable and the heartbeat is missed — so it gets a line rather
            // than passing for "nothing to do".
            Ok(None) => return,
            Err(e) => {
                tracing::debug!(error = %e, "could not read this node's own object for a heartbeat");
                return;
            }
        };
        self.look_back(Ok(Some(&stored)));
        let mut next = stored.clone();
        let sent = Moment::now();
        next.status.last_heartbeat = clock::time_of_day();
        self.say_what_cannot_be_read(&mut next);
        self.returned.say(&mut next);
        self.returned.say_whether_they_can_be_ended(&mut next);
        self.say_what_is_not_filtered(&mut next);
        self.say_whether_it_is_stuck(&mut next);
        if let Some(sink) = &self.sink {
            let value = serde_json::to_value(&next).expect("a node always serialises");
            match sink.write_status("nodes", &value, &self.writer).await {
                crate::sink::SinkOutcome::Wrote => self.heard(&next, Some(sent)),
                crate::sink::SinkOutcome::Failed(why) => {
                    tracing::debug!(error = %why, "could not write this node's heartbeat through the API");
                }
                _ => {}
            }
            return;
        }
        match self.nodes.update(&next, &self.writer).await {
            // The deadline a node stops its guests by is about whether it is
            // heard from, and this is it being heard from, whatever becomes of
            // the rest of the pass.
            Ok(_) => self.heard(&next, Some(sent)),
            Err(e) => tracing::debug!(error = %e, "could not write this node's heartbeat"),
        }
    }

    /// A pass that hangs or gives up leaves the guests as they are, and does nothing
    /// for them or for new ones. So the node is not ready until it goes on. It is heard all
    /// the same: its guests run, and to end them would help nobody.
    fn say_whether_it_is_stuck(&self, node: &mut velstra_cloud_model::resources::Node) {
        let longest = self.config.stuck_after;
        let was_stuck = velstra_cloud_model::meta::condition(&node.status.conditions, "Ready")
            .is_some_and(|c| c.reason == PASS_IS_STUCK);
        let (status, reason, message) = match self.progress.stuck_at(longest) {
            Some(doing) => (
                ConditionStatus::False,
                PASS_IS_STUCK,
                format!(
                    "this node has not got any further for {} s, with this: {doing}. Its guests \
                     run, and nothing is started, stopped or changed until it goes on",
                    longest.as_secs()
                ),
            ),
            None if was_stuck => (
                ConditionStatus::True,
                "Ready",
                "the agent is running and answering".to_string(),
            ),
            None => return,
        };
        let generation = node.meta.generation;
        set_condition(
            &mut node.status.conditions,
            Condition::new("Ready", status, reason, &message, generation),
        );
    }

    /// The registry the metadata service and the DHCP responder both answer
    /// from. Handed out so all three share one map rather than three that can
    /// differ — a guest leased an address the metadata service does not think
    /// it has is a guest nobody can debug.
    /// Every guest in the cell that has a name and an address, for the
    /// resolver. Cell-wide rather than this node's: a name that resolved only
    /// for guests sharing a hypervisor would be a name nobody could rely on.
    pub fn names(&self) -> crate::dns::Names {
        self.names.clone()
    }

    pub fn guests(&self) -> GuestRegistry {
        self.guests.clone()
    }

    /// What this agent reads the cell through, for the console service, which
    /// checks a ticket against the same sessions the pass would see.
    pub fn cell(&self) -> Arc<dyn CellReader> {
        self.cell.clone()
    }

    /// Where this agent reports status, for the console service, which has one
    /// thing to say: that a ticket has been spent.
    ///
    /// `None` on an agent writing straight to a store, which is the developer
    /// cell — there is no second writer there to go through.
    pub fn status_sink(&self) -> Option<Arc<dyn crate::sink::StatusSink>> {
        self.sink.clone()
    }

    /// Where this node answers a console attach, once its listener is up.
    pub fn set_console_endpoint(&mut self, endpoint: &str) {
        self.config.console_endpoint = endpoint.to_string();
    }

    /// Whether this node's console stream is private.
    ///
    /// Reported so the API knows to connect with `wss://` — and so a console
    /// screen can tell somebody, before they type a root password into it,
    /// whether their keystrokes cross the management network in the clear.
    pub fn set_console_tls(&mut self, on: bool) {
        self.config.console_tls = on;
    }

    /// Whether a port here stays closed until its filter is confirmed. Nobody writes to
    /// the cell when it is, so the next pass comes soon.
    pub fn waits_for_a_filter(&self) -> bool {
        !self.closed_ports.is_empty()
    }

    /// The interval this agent reconciles at — exactly what it was asked for.
    /// The heartbeat runs separately; see [`Agent::heartbeat_interval`].
    pub fn resync_interval(&self) -> std::time::Duration {
        self.config.resync
    }

    pub fn node(&self) -> &str {
        &self.config.node
    }

    // ---- the loop --------------------------------------------------------

    /// Watch, and resync on a timer, until `shutdown` completes.
    ///
    /// The watch is an optimisation over the timer, never a replacement for it:
    /// every event is answered with the same full pass a timer tick would run,
    /// so a missed event costs latency and nothing else. That is what lets the
    /// stream be a plain unreliable channel instead of a protocol.
    pub async fn run(self: Arc<Self>, shutdown: impl std::future::Future<Output = ()> + Send) {
        // Watch first, then list. The other order has a gap in it exactly one
        // change wide, and that change is invisible until the next resync.
        let mut wake = self.cell.wake().await;
        tracing::info!(node = %self.config.node, reads = %self.cell.describe(), "watching");

        self.resync_apart().await;

        // The ticker runs at the *heartbeat* cadence, which is the shorter of
        // the two, and a full pass happens when the reconcile interval has
        // elapsed. While a pass is under way it is that one which is waited for,
        // and it sees to the heartbeats: see `while_heard`.
        //
        // Asked for anew each time: the node's deadline is part of it.
        let mut tick = self.heartbeat_interval();
        let mut next_tick = std::pin::pin!(tokio::time::sleep(tick));
        let mut since_swept = std::time::Duration::ZERO;
        let mut shutdown = std::pin::pin!(shutdown);
        loop {
            enum Next {
                Tick,
                /// By the cell, or by an image that has arrived or will not.
                Woken,
                Nothing,
            }
            let next = tokio::select! {
                _ = &mut shutdown => return,
                _ = &mut next_tick => Next::Tick,
                _ = tokio::time::sleep(self.config.transfer_poll),
                    if self.transfer_open.load(Ordering::Relaxed) => Next::Woken,
                _ = tokio::time::sleep(TRY_AGAIN_AFTER),
                    if self.try_again.load(Ordering::Relaxed) => Next::Woken,
                _ = tokio::time::sleep(self.config.transfer_poll),
                    if self.waits_for_a_filter() => Next::Woken,
                _ = self.arrivals.landed() => Next::Woken,
                woken = wake.recv() => {
                    if woken.is_some() { Next::Woken } else { Next::Nothing }
                }
                () = self.config.fetching.has_ended_one() => Next::Woken,
            };
            // A pass is level-triggered, so a burst collapses into one sweep
            // rather than one sweep each.
            while wake.try_recv().is_ok() {}
            match next {
                Next::Woken => {
                    self.resync_apart().await;
                    since_swept = std::time::Duration::ZERO;
                }
                Next::Tick => {
                    since_swept += tick;
                    if since_swept >= self.config.resync {
                        self.resync_apart().await;
                        since_swept = std::time::Duration::ZERO;
                    } else {
                        // Between sweeps, say this node is still here. One read
                        // and one write; none of the list calls that are what a
                        // long interval was chosen to avoid.
                        self.touch_heartbeat().await;
                    }
                }
                Next::Nothing => continue,
            }
            // Also when a deadline was set that this wait is too long for.
            if next_tick.is_elapsed() || self.heartbeat_interval() < tick {
                tick = self.heartbeat_interval();
                next_tick.as_mut().reset(tokio::time::Instant::now() + tick);
            }
        }
    }

    /// Where this guest's root disk is, when it boots from a volume.
    ///
    /// `None` is the older shape and still the common one: the root disk is a
    /// file this agent writes in its own state directory, sized by the flavor.
    /// `Some(place)` is a volume in a pool, and the string is the same one an
    /// attached disk is opened by — a path, or an `rbd:` image.
    ///
    /// Read here, beside the PCI assignment, and for the same reason: choosing
    /// is a decision with a store read behind it, and `vm_request` stays a pure
    /// builder. The place comes off the **attachment**, because that is the one
    /// object in the cell that carries it: the pool says where it put the bytes
    /// on the volume's status, and the attachment controller copies it across.
    /// A boot volume with no attachment yet, or one whose pool has not said
    /// where it is, is not an error here — it is a guest that cannot start
    /// yet, and the sentence says which half is missing.
    async fn boot_disk_for(&self, instance: &Instance) -> Result<Option<String>, String> {
        if instance.spec.boot_volume.is_empty() {
            return Ok(None);
        }
        let name = instance.meta.name.to_string();
        let attachments = self
            .cell
            .attachments()
            .await
            .map_err(|e| format!("could not read this cell's attachments: {e}"))?;
        let mine = match attachments
            .into_iter()
            .find(|a| a.spec.instance == name && a.spec.volume == instance.spec.boot_volume)
        {
            Some(mine) => self.attachment_now(&mine).await?,
            None => {
                let volume =
                    velstra_cloud_model::meta::ResourceName::parse(&instance.spec.boot_volume)
                        .map_err(|e| e.to_string())?;
                let parent = instance
                    .meta
                    .name
                    .parent()
                    .ok_or("instance has no project")?;
                let attachment = format!(
                    "{parent}/attachments/{}-{}",
                    instance.meta.name.id(),
                    volume.id()
                );
                let mine = self
                    .cell
                    .attachment(&attachment)
                    .await
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| {
                        format!(
                            "{} boots from {} and nothing has attached it yet",
                            name, instance.spec.boot_volume
                        )
                    })?;
                if mine.spec.instance != name
                    || mine.spec.volume != instance.spec.boot_volume
                    || mine.meta.is_deleting()
                {
                    return Err("boot attachment does not match the instance".into());
                }
                // Only shared RBD may be opened before the source releases it.
                if crate::ceph_access::split(&mine.spec.at).is_none() {
                    return Err("the boot disk is not shared Ceph storage".into());
                }
                mine
            }
        };
        if mine.spec.at.is_empty() {
            return Err(format!(
                "{} has not said where it put {} yet, so there is nothing to boot from",
                mine.spec.volume, instance.spec.boot_volume
            ));
        }
        crate::places::may_attach(&mine)?;
        if let Some(only_on) = &mine.spec.only_on {
            only_on.may_be_opened_on(&mine.spec.volume, &self.config.node)?;
        }
        Ok(Some(mine.spec.at.clone()))
    }

    /// Stop the guests that can be started on another machine, because nobody has
    /// heard from this one.
    ///
    /// The mechanism the whole of recovery rests on. A node that has gone quiet
    /// is not a node that has stopped — it may be unreachable and still running
    /// everything it holds — so before anything may be started elsewhere, *this*
    /// has to have happened.
    ///
    /// It needs nothing from anybody, which is the point: an agent that cannot
    /// reach the control plane cannot be told to stop. It reads its own clock,
    /// its own last successful report, and its own node object's deadline.
    ///
    /// The deadline comes from the node's spec, which this agent last read while
    /// it could still read anything. A node that has never been given one does
    /// not fence — and is never recovered from, which is the honest pair.
    /// Pretend the last successful report was this long ago.
    ///
    /// For tests only, and there is no other way in: `last_report` is stamped
    /// by a report landing, so a test that wanted to exercise fencing would
    /// otherwise have to sleep out the deadline.
    #[doc(hidden)]
    pub fn pretend_last_report_was(&self, ago: std::time::Duration) {
        self.lease
            .heard_at(Moment::now().earlier_by(ago.as_millis() as u64));
    }

    /// Move the beginning of a doubt into the past. For tests.
    #[doc(hidden)]
    pub fn pretend_doubted_for(&self, ago: std::time::Duration) {
        self.returned.pretend_doubted_for(ago);
    }

    /// Pretend that everything this agent remembers a moment for was this much
    /// longer ago. For tests, which move what is stored by as much.
    #[doc(hidden)]
    pub fn pretend_time_passed(&self, by: std::time::Duration) {
        let by = by.as_millis() as u64;
        let last = self.lease.last_heard();
        self.lease.heard_at(last.earlier_by(by));
        for at in self.asked_at.lock().unwrap().values_mut() {
            *at = at.earlier_by(by);
        }
        self.returned.pretend_time_passed(by);
        self.progress.pretend_time_passed(by);
    }

    /// Pretend that this machine is on no network at all. For tests that go
    /// through so many passes that asking it each time is most of what they do.
    #[doc(hidden)]
    pub fn pretend_no_networks(mut self) -> Self {
        self.pretended = Some(Default::default());
        self
    }

    /// How long ago this node was last heard from, as it counts it. For tests.
    #[doc(hidden)]
    pub fn quiet_for(&self) -> std::time::Duration {
        Duration::from_millis(self.lease.quiet_ms(Moment::now()))
    }

    /// Pretend every object missing from a list has been asked for by name for
    /// long enough. For tests, like the one above.
    #[doc(hidden)]
    pub fn pretend_doubts_are_over(&self) {
        self.known.instances.stop_doubting();
    }

    /// See [`returned`]. From this node's own object, or from what is known
    /// without it.
    fn look_back(&self, own: Result<Option<&velstra_cloud_model::resources::Node>, ()>) {
        let last = self.lease.last_heard();
        let now = Moment::now();
        match own {
            Ok(node) => {
                if let Some(node) = node {
                    self.lease.lasts(node.spec.fence_after_s, now);
                    self.returned.remember_deadline(node.spec.fence_after_s);
                }
                if let Some(heard) = self.returned.judge(node, last, now) {
                    self.lease.heard_at(heard);
                }
            }
            Err(()) => {
                self.returned
                    .judge_unread(self.lease.fence_after_s(), last, now);
            }
        }
    }

    /// Move what this node was asked about its receivers into the past. For
    /// tests.
    #[doc(hidden)]
    pub fn pretend_it_was_asked(&self, ago: std::time::Duration) {
        for at in self.asked_at.lock().unwrap().values_mut() {
            *at = at.earlier_by(ago.as_millis() as u64);
        }
    }

    /// End the guests this node may have lost, as [`Deadline`] does it in time
    /// whatever this pass is held up by, and clean up after them.
    async fn self_fence_pass(&self, host: &crate::host::HostState, pass: &mut Pass) {
        let now = Moment::now();
        let again = self.deadline.may_try_again(now);
        self.try_again.store(again, Ordering::Relaxed);
        if again {
            tracing::warn!(
                node = %self.config.node,
                quiet_s = self.lease.quiet_ms(now) / 1000,
                fence_after_s = self.lease.fence_after_s(),
                "this agent was started after its fencing deadline and has not been heard yet; \
                 it tries again for a moment before it stops guests"
            );
        }
        self.deadline.enforce(&*self.vmm);
        self.returned.keep();
        // Asked of the machine as well, for a guest the kernel does not show.
        let due = self.deadline.due(now);
        let running = returned::running_here(host);
        let arriving = returned::arriving_here(host);
        let ended: Vec<(&String, bool)> = running
            .iter()
            .map(|guest| (guest, false))
            .chain(arriving.iter().map(|guest| (guest, true)))
            .filter(|(guest, is_arriving)| due.includes(guest, *is_arriving))
            .collect();
        // All at once. Ending one that hangs takes a minute and a half, and the
        // others would have to wait for it while recovery does not.
        let ended =
            futures::future::join_all(ended.into_iter().map(|(guest, arriving)| async move {
                (guest, arriving, self.vmm.kill(guest).await)
            }));
        for (instance, is_arriving, ended) in ended.await {
            if let Err(e) = ended {
                // Reported and carried on. A guest that will not stop is worse
                // than one that will, and the remaining ones are still worth
                // stopping — leaving them running because a neighbour was
                // stubborn would be the wrong half of a bad situation.
                tracing::error!(instance = %instance, error = %e, "could not stop a guest while fencing");
                pass.failures += 1;
            } else if !due.unheard && !is_arriving {
                self.returned.was_stopped(instance);
            }
        }
        self.returned.keep();
    }

    /// What a killed guest leaves behind: a unit that failed, and sockets nobody
    /// answers on.
    async fn clean_up_after_the_deadline(&self, pass: &mut Pass) {
        for guest in self.deadline.take_ended(&*self.vmm) {
            if let Err(e) = self.vmm.kill(&guest).await {
                tracing::warn!(instance = %guest, error = %e, "could not clean up after a guest that was killed");
                pass.failures += 1;
            }
        }
    }

    /// Do `work`, and keep saying that this node is there for as long as it
    /// takes. A pass can make a disk or fetch an image for minutes, and a node
    /// that is silent for its deadline ends guests.
    ///
    /// The pass writes this node's object as well. Whoever of the two has read it
    /// before the other wrote is refused, and says it with the next one.
    async fn while_heard<T>(&self, work: impl std::future::Future<Output = T>) -> T {
        let mut work = std::pin::pin!(work);
        let quiet = Duration::from_millis(self.lease.quiet_ms(Moment::now()));
        // The one before was sent before this began. Not at once, though: a short
        // pass says it with everything else.
        let mut wait = self.heartbeat_interval().saturating_sub(quiet);
        wait = wait.max(Duration::from_secs(1));
        loop {
            tokio::select! {
                done = &mut work => return done,
                _ = tokio::time::sleep(wait) => self.touch_heartbeat().await,
            }
            wait = self.heartbeat_interval();
        }
    }

    /// Say on a guest nothing may be done to that it does not run, and why:
    /// because this node stopped it, or because it ended by itself and may not be
    /// started again. In the second case it may also have left with a migration
    /// nobody can read.
    async fn say_it_does_not_run(
        &self,
        stored: &Instance,
        host: &HostState,
        cell: &CellView,
        untouchable: &str,
        pass: &mut Pass,
    ) {
        use velstra_cloud_model::resources::{DesiredState, InstanceState};

        let name = stored.meta.name.to_string();
        let is_here = host.unanswered.contains(&name)
            || host.sending.contains(&name)
            || host.runs(&name)
            || host.receivers.contains_key(&name);
        let (state, why) = match self.returned.why_stopped(&name) {
            Some(why) => (InstanceState::Stopped, why.to_string()),
            None if !is_here
                && !cell.is_stale_guest(&name)
                && stored.spec.desired_state == DesiredState::Running =>
            {
                (
                    InstanceState::Unknown,
                    format!("this guest does not run here and is not started: {untouchable}"),
                )
            }
            None => return,
        };
        let mut next = stored.clone();
        next.status.state = state;
        next.status.vmm_pid = None;
        next.status.started_at = None;
        for kind in ["Ready", "HostActions"] {
            velstra_cloud_model::meta::set_condition(
                &mut next.status.conditions,
                velstra_cloud_model::meta::Condition::new(
                    kind,
                    velstra_cloud_model::meta::ConditionStatus::False,
                    velstra_cloud_model::ha::OWNERSHIP_UNKNOWN,
                    &why,
                    stored.meta.generation,
                ),
            );
        }
        self.report(&self.instances, stored, next, pass).await;
    }

    /// Whether this guest may start yet, given the rest of this node.
    ///
    /// Built here because the question is about the machine, not the guest: it
    /// needs every instance on this node and how far along each one is, which
    /// only the agent holding them has.
    ///
    /// The peers are taken from the *store's* view of each instance rather than
    /// from this pass's observation, for one reason: a guest on this node that
    /// this agent has not visited yet in this pass still counts, and leaving it
    /// out would let the group behind it go early exactly once per restart.
    fn start_gate_for(
        instance: &Instance,
        all: &[Instance],
        host: &crate::host::HostState,
    ) -> velstra_cloud_model::reconcile::StartGate {
        use velstra_cloud_model::reconcile::{StartGate, StartPeer, start_gate};

        // Nothing to work out for the first group with no wait — which is
        // every guest in every cell that has not asked for an order, so it is
        // the path that has to cost nothing.
        if instance.spec.start_order == 0 && instance.spec.start_delay_s == 0 {
            return StartGate::Go;
        }

        let here = instance
            .status
            .node
            .clone()
            .or_else(|| instance.spec.node.clone());
        let peers: Vec<StartPeer> = all
            .iter()
            .filter(|other| other.meta.name != instance.meta.name)
            .filter(|other| {
                let theirs = other
                    .status
                    .node
                    .clone()
                    .or_else(|| other.spec.node.clone());
                theirs.is_some() && theirs == here
            })
            .filter(|other| !other.meta.is_deleting())
            // Nobody knows when that one starts.
            .filter(|other| !open_disks::is_held_down(other, host))
            .map(|other| {
                let name = other.meta.name.to_string();
                // What this machine sees, falling back to what was last
                // reported: a guest this agent has looked at already is more
                // current than the stored copy, and one it has not is not
                // therefore absent.
                let seen = host.vms.get(&name);
                StartPeer {
                    order: other.spec.start_order,
                    state: seen.map(|vm| vm.state).unwrap_or(other.status.state),
                    desired: other.spec.desired_state,
                    started_at: seen
                        .and_then(|vm| vm.started_at)
                        .or(other.status.started_at),
                    name,
                }
            })
            .collect();

        start_gate(
            instance.spec.start_order,
            instance.spec.start_delay_s,
            &peers,
            velstra_cloud_model::meta::Timestamp::now(),
        )
    }

    /// The baseline this node has been told to present, from its own object.
    ///
    /// Read from the node's spec rather than from local configuration so an
    /// operator can declare it through the API instead of editing files on
    /// every machine, and so what a node presents is visible to the same
    /// people who decide it. None declared: the host's own processor, which is
    /// the default everywhere else too.
    ///
    /// A node object that cannot be read is what it last said. One that never
    /// could be is an error and not "none declared": a guest started on the
    /// host's own processor in a cell that promised less cannot be moved for as
    /// long as it runs.
    pub(super) async fn declared_baseline(
        &self,
    ) -> Result<Option<velstra_cloud_model::cpu::CpuLevel>, String> {
        self.baseline_of(self.own_node().await)
    }

    fn baseline_of(
        &self,
        own: crate::host::Result<Option<velstra_cloud_model::resources::Node>>,
    ) -> Result<Option<velstra_cloud_model::cpu::CpuLevel>, String> {
        let mut last = self.baseline.lock().expect("the value is never poisoned");
        match own {
            Ok(node) => {
                let declared = node.and_then(|n| n.spec.cpu_baseline);
                *last = Some(declared);
                Ok(declared)
            }
            Err(e) => last.ok_or_else(|| {
                format!("this node's own object cannot be read, so which CPU to give is open: {e}")
            }),
        }
    }

    /// Apply the declared baseline to what the VMM reported.
    ///
    /// One place, deliberately. The node's status and every guest's recorded
    /// CPU are both derived from this value, and two call sites applying it
    /// separately is how a node comes to report one CPU and hand out another.
    fn present_baseline(
        host: &mut crate::host::HostState,
        baseline: Option<velstra_cloud_model::cpu::CpuLevel>,
    ) {
        let Some(cpu) = host.cpu.as_mut() else {
            return;
        };
        match baseline {
            Some(level) => {
                cpu.presents = level.to_string();
                cpu.presented_flags = level.flags();
            }
            None => {
                cpu.presents = "host".to_string();
                cpu.presented_flags = cpu.flags.clone();
            }
        }
    }

    /// Safe to call as often as anyone likes, and on a converged node it
    /// One full pass over everything this node owns.
    ///
    /// performs no actions and writes nothing — which is the property that
    /// makes the resync interval a matter of taste rather than of load.
    /// One pass over this machine: read it, reconcile it, report it — and,
    /// whatever happened, decide whether to fence itself.
    ///
    /// The fence is out here rather than at the end of the pass, and that is
    /// the whole point: the pass gives up early whenever a control-plane read
    /// fails, which is *exactly* the outage self-fencing exists for. With the
    /// call inside, a node partitioned from the control plane kept every guest
    /// running while the recovery controller started them somewhere else.
    /// One reading of what a guest is using, from this host's own view.
    ///
    /// The process for CPU and memory, and the guest's taps for its traffic.
    /// Both are the **host's** numbers: what the kernel charged the VMM and
    /// what crossed the wires this node programmed. What the guest believes
    /// about itself would need an agent inside it, and no cloud gets that from
    /// outside.
    ///
    /// `None` when the guest is not running here or has no process to read —
    /// absence rather than zero, because a zero reads as idle and idle is
    /// something people decide on.
    async fn sample_guest(
        &self,
        host: &crate::host::HostState,
        name: &str,
        stored: &velstra_cloud_model::resources::Instance,
        taps: &BTreeMap<String, String>,
    ) -> Option<crate::agent::status::Sampled> {
        let vm = host.vms.get(name)?;
        if vm.state != velstra_cloud_model::resources::InstanceState::Running {
            return None;
        }
        let process = crate::hostfs::sample_process(vm.pid?)?;
        let mut sample = crate::agent::status::Sampled {
            cpu_ms: process.cpu_ms,
            memory_mib: process.memory_mib,
            // The VMM's own answer. A backend that will not give one leaves
            // the disk numbers at nothing, which is what they are: unknown,
            // and the field says so by being zero across the board rather
            // than by a separate flag nobody would read.
            disk: self.vmm.disk_traffic(name).await.unwrap_or_default(),
            ..Default::default()
        };
        // Summed across the guest's wires, because a guest with two is one
        // guest. Counted at the host end of each tap, so what the host
        // *received* is what the guest sent — the names are swapped back here,
        // once, rather than in every reader.
        for port in &stored.spec.ports {
            let Some(device) = taps.get(port) else {
                continue;
            };
            let Some(counters) = crate::hostfs::link_counters(device) else {
                continue;
            };
            sample.rx_bytes = sample.rx_bytes.saturating_add(counters.tx_bytes);
            sample.tx_bytes = sample.tx_bytes.saturating_add(counters.rx_bytes);
            sample.rx_packets = sample.rx_packets.saturating_add(counters.tx_packets);
            sample.tx_packets = sample.tx_packets.saturating_add(counters.rx_packets);
        }
        Some(sample)
    }

    pub async fn resync(&self) -> Pass {
        self.while_heard(self.work_once()).await
    }

    /// The same on a thread of its own, with the heartbeats on this one.
    ///
    /// Much of what a pass does with files waits in the kernel when their storage
    /// hangs, and takes the thread with it. A heartbeat in the same task would
    /// wait as well, and the guests would be ended although nothing is wrong
    /// between this node and the cell.
    async fn resync_apart(self: &Arc<Self>) -> Pass {
        let this = self.clone();
        let runtime = tokio::runtime::Handle::current();
        let pass = tokio::task::spawn_blocking(move || runtime.block_on(this.work_once()));
        match self.while_heard(pass).await {
            Ok(pass) => pass,
            // As if it had been done here.
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }

    async fn work_once(&self) -> Pass {
        let mut pass = Pass::default();
        // What is read before a heartbeat and what is read after it are kept
        // apart where that matters, see [`Agent::settle_doubt`].
        //
        // On the heap: a pass is far too large for the stack of a thread.
        let work = Box::pin(self.one_pass(&mut pass));
        let seen = self.progress.during(work).await;
        // A pass that could not go on, as without the controller of the datapath,
        // has said nothing. This node is there all the same.
        let quiet = Duration::from_millis(self.lease.quiet_ms(Moment::now()));
        if seen.is_none() || quiet >= self.heartbeat_interval() {
            self.touch_heartbeat().await;
        }
        // Last, and unconditionally. If the report inside landed, the deadline
        // has just been pushed out and nothing here fires; if it did not — or
        // if the pass never got that far — this is what notices.
        if let Some(seen) = seen {
            self.self_fence_pass(&seen, &mut pass).await;
        }
        pass
    }

    /// One pass, and what it found on this machine. `None` if that could not be
    /// read.
    async fn one_pass(&self, pass: &mut Pass) -> Option<HostState> {
        // Before anything that can end the pass early: this one depends on nothing
        // the cell says.
        if !self.guard_host().await {
            pass.failures += 1;
        }
        self.clean_up_after_the_deadline(pass).await;
        self.look_at_what_it_needs().await;

        let mut host = match self.look().await {
            Ok(host) => host,
            Err(e) => {
                // Without a picture of the machine there is nothing honest to
                // do: acting blind is how two copies of a guest happen.
                tracing::error!(error = %e, "could not read this machine; skipping the pass");
                progress::gave_up(format!("reading this machine: {e}"));
                pass.failures += 1;
                return None;
            }
        };
        // Before anything is done or said: whether this node was away for so long
        // that its guests may be another one's by now.
        let own = self.own_node().await;
        self.returned.compare(
            &host,
            &self.vmm.guests_alive(),
            &self.vmm.guests_out_of_reach(),
        );
        self.returned.begin(&host);
        if self.config.shared_state {
            self.returned.may_say_that_it_shares();
        }
        self.look_back(own.as_ref().map(Option::as_ref).map_err(|_| ()));
        let reported = match &own {
            Ok(Some(node)) => node.status.images.iter().cloned().collect(),
            _ => BTreeSet::new(),
        };
        let baseline = self.baseline_of(own);
        Self::present_baseline(&mut host, baseline.ok().flatten());
        let host = host;
        // The view the fence judges by, taken before the pass so it survives
        // an early exit. One clone per pass, against the cost of not fencing.
        let seen = host.clone();
        self.reconcile_pass(host, reported, pass).await;
        Some(seen)
    }

    /// Everything one pass does, once the machine has been read.
    ///
    /// `reported` are the images this node had said it holds before the cell was read.
    async fn reconcile_pass(
        &self,
        host: crate::host::HostState,
        reported: BTreeSet<String>,
        pass: &mut Pass,
    ) {
        progress::step("reading the datapath");
        let programmed = match self.datapath.observe().await {
            Ok(programmed) => programmed,
            Err(e) => {
                tracing::error!(error = %e, "could not read the datapath; skipping the pass");
                progress::gave_up(format!("reading the datapath: {e}"));
                pass.failures += 1;
                return;
            }
        };

        let carried = programmed.keys().cloned().collect();
        let held = host.vms.keys().cloned().collect();
        let Some(mut cell) = self.read_cell(&carried, &held, pass).await else {
            // Still here, and still able to say so: what did not answer is said
            // on the node, and a node that is heard from has no reason to stop
            // its guests.
            self.touch_heartbeat().await;
            return;
        };
        if !self.settle_doubt(&cell, &host).await {
            progress::gave_up("finding out whose the guests here are".to_string());
            pass.failures += 1;
            self.touch_heartbeat().await;
            return;
        }
        progress::goes_on();
        progress::step("looking at where the disks of the guests are");
        cell.misplaced = self.out_of_place(&host, &cell.instances, pass).await;
        cell.reported_images = reported;
        Box::pin(self.work_through(host, programmed, &cell, pass)).await;
    }

    async fn work_through(
        &self,
        host: crate::host::HostState,
        programmed: BTreeMap<String, ProgrammedPort>,
        cell: &CellView,
        pass: &mut Pass,
    ) {
        let CellView {
            ports,
            networks,
            instances,
            migrations,
            ..
        } = cell;
        self.transfer_open.store(
            migrations.iter().any(|m| {
                let me = self.config.node.as_str();
                let state = m.status.receiver_state;
                velstra_cloud_model::handover::is_open(m)
                    && velstra_cloud_model::handover::is_transfer(m)
                    && (m.source() == me || m.destination() == me)
                    && state != velstra_cloud_model::handover::ReceiverState::Closed
            }),
            Ordering::Relaxed,
        );

        // Sending comes first in the pass because a send that lands changes
        // what the instance loop below is looking at: the guest is gone from
        // this machine, and the only right thing to do about that is to report
        // it, not to start it again.
        let mut moving = self.source_pass(cell, &host, pass).await;
        // Both halves of "leave this instance alone", in one place and before
        // any instance is acted on: what this node is giving up, and what is on
        // its way here.
        self.freeze_arrivals(migrations, instances, &host, &mut moving);
        let host = if moving.released.is_empty() {
            host
        } else {
            match self.look().await {
                Ok(host) => host,
                Err(e) => {
                    tracing::error!(error = %e, "could not re-read this machine after a handover");
                    pass.failures += 1;
                    return;
                }
            }
        };

        let mut host = host;
        self.mark_held_devices(&mut host, cell);
        self.closed_ports.forget_all();

        // Before a single guest is acted on. A port programmed on an earlier
        // pass — after a restart, say — has a tap and no bridge until somebody
        // makes one, and the guest on it is already running.
        progress::step("connecting the networks of the guests");
        let taps_now = taps_of(&programmed);
        if !self.ensure_first_hop(cell, &taps_now).await {
            pass.failures += 1;
        }
        // And the listeners in front of them, once the addresses are held. What a
        // guest may reach on this node follows from the listeners there are.
        let before = self.listening_on();
        self.balance(cell).await;
        if self.listening_on() != before && !self.guard_host().await {
            pass.failures += 1;
        }

        progress::step("looking at the disks of the guests");
        self.look_at_disks(cell).await;
        let mut mine = Vec::new();
        // This node's too, and nothing is done about them. See
        // [`CellView::untouchable`].
        let mut left_alone = Vec::new();
        for instance in instances {
            if moving.released.contains(&instance.meta.name.to_string()) {
                // Handed over. Not this node's to act on any more — and in
                // particular not to claim back, which is what the ownership
                // rule below would otherwise have it do the moment the status
                // says nobody owns it.
                //
                // Letting go is said once, by the node that was holding it.
                // Afterwards there is nothing left here to report, and saying
                // it again would be this node writing about an object it no
                // longer owns — which the store would rightly refuse.
                if instance.status.node.as_deref() == Some(self.config.node.as_str()) {
                    self.release_instance(instance, &moving, &host, cell, pass)
                        .await;
                }
                continue;
            }
            let holder = instance.status.node.as_deref();
            let assigned = instance.spec.node.as_deref();
            // The entry of a node that was fenced does not count any more. See
            // `ha::FENCED_FROM_LABEL`.
            let taken = holder.is_some_and(|holder| {
                velstra_cloud_model::ha::taken_from(&instance.meta.labels, assigned, holder)
            });
            let ownership = self.ownership(holder.filter(|_| !taken), assigned);
            if let Some(why) = cell.untouchable(&instance.meta.name.to_string()) {
                tracing::warn!(instance = %instance.meta.name, "left as it is: {why}");
                if ownership == Ownership::Mine {
                    self.say_it_does_not_run(instance, &host, cell, &why, pass)
                        .await;
                    left_alone.push(instance);
                }
                continue;
            }
            // Also once its new node holds it: this one may have been away for
            // longer than that took. After the check above: what cannot be read
            // ends nothing.
            if self.was_fenced_from(instance) {
                self.end_a_fenced_guest(instance, &host, pass).await;
                continue;
            }
            match ownership {
                Ownership::Mine => {
                    progress::step(&format!("looking after {}", instance.meta.name));
                    self.instance_pass(instance, &host, &programmed, cell, &moving, pass)
                        .await;
                    mine.push(instance);
                }
                Ownership::Claim => {
                    let me = self.config.node.clone();
                    let mut taken = (*instance).clone();
                    disk_id::note_taken(&mut taken, &me, cell.has_moved_here(instance, &me));
                    self.claim(
                        &self.instances,
                        instance,
                        |status| {
                            status.conditions = taken.status.conditions;
                            status.node = Some(me);
                            status.on_node_loss = Some(instance.spec.on_node_loss);
                            // What the last holder said about moving it.
                            status.transfer = None;
                        },
                        pass,
                    )
                    .await
                }
                Ownership::Skip => {}
            }
        }

        let held = mine.iter().chain(&left_alone);
        let held = held.map(|guest| guest.meta.name.to_string()).collect();
        self.other_disks.keep_only(&held);
        self.forget_deleted_disks(cell).await;

        // Missing records can follow a store restore or a schema rollback.
        // Preserve the workloads and report them for operator reconciliation;
        // only the explicit deletion pipeline may destroy a guest.
        let known: BTreeSet<String> = instances.iter().map(|i| i.meta.name.to_string()).collect();
        let mut has_unknown_guest = false;
        for name in host.vms.keys() {
            // One nobody can read is known by name, and its wires with it.
            if known.contains(name) || cell.is_unread_guest(name) {
                continue;
            }
            // Not in this node's share any more because it was given to another
            // one after this one was fenced. That is written on the instance,
            // unlike everything below, which is only the absence of a record.
            // Before the next check, which would pass it over: it is another
            // node's guest, and it runs here.
            if (host.runs(name) || host.unanswered.contains(name))
                && cell.untouchable(name).is_none()
                && let Ok(Some(instance)) = self.cell.instance(name).await
                && self.was_fenced_from(&instance)
            {
                self.end_a_fenced_guest(&instance, &host, pass).await;
                continue;
            }
            // Another node's guest is none of this one's business: where the
            // guests' directory is shared, this machine sees every one of them.
            if self.known.instances.is_elsewhere(name) {
                continue;
            }
            has_unknown_guest = true;
            // An absent object may be a restored snapshot. That is no
            // instruction to destroy a workload, whatever it boots from.
            tracing::warn!(instance = %name,
                "guest has no instance in this cell; preserving it for operator reconciliation");
        }

        match self.cell.attachments().await {
            Ok(attachments) => {
                for attachment in &attachments {
                    progress::step(&format!("attaching {}", attachment.spec.volume));
                    let assigned = Some(attachment.spec.node.as_str());
                    match self.ownership(whose::holder_of(attachment), assigned) {
                        Ownership::Mine
                            if self.goes_along(attachment, &host, cell, &moving).await => {}
                        Ownership::Mine => {
                            self.attachment_pass(attachment, &host, cell, pass).await
                        }
                        Ownership::Claim => {
                            let me = self.config.node.clone();
                            self.claim(
                                &self.attachments,
                                attachment,
                                |status| {
                                    status.node = Some(me);
                                    // What the last holder said it had open.
                                    status.attached = false;
                                    status.device = None;
                                    status.device_options.clear();
                                },
                                pass,
                            )
                            .await
                        }
                        Ownership::Skip => {}
                    }
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "could not list attachments");
                pass.failures += 1;
            }
        }

        // The instances above have been programming and unprogramming ports, so
        // the snapshot this pass started with is out of date. Ports are
        // reported from what the datapath says *now*, or a port would always be
        // one pass behind the guest that uses it.
        let taps = match self.datapath.observe().await {
            Ok(programmed) => taps_of(&programmed),
            Err(e) => {
                tracing::error!(error = %e, "could not re-read the datapath");
                pass.failures += 1;
                return;
            }
        };

        // A port is this node's business either because it says so or because
        // one of this node's guests is plugged into it.
        let held: Vec<&Instance> = mine.iter().chain(&left_alone).copied().collect();
        let referenced: BTreeSet<&str> = held
            .iter()
            .flat_map(|i| i.spec.ports.iter().map(String::as_str))
            .collect();
        // Every port of every guest that concerns this node — assigned here,
        // still reported here, or named by an open migration with this node at
        // either end. The source releases its wire at handover; the destination
        // may prepare its wire before the guest lands.
        let me = self.config.node.as_str();
        let in_my_share: BTreeSet<&str> = instances
            .iter()
            .filter(|i| {
                !moving.released.contains(&i.meta.name.to_string())
                    && (i.spec.node.as_deref() == Some(me)
                        || i.status.node.as_deref() == Some(me)
                        || migrations.iter().any(|m| {
                            // Only an unfinished arrival reserves a wire.
                            // Historical requests must not retain source ports.
                            // Nor does one that will bring nothing any more.
                            velstra_cloud_model::handover::is_open(m)
                                && m.status.receiver_state
                                    != velstra_cloud_model::handover::ReceiverState::Closed
                                && m.guest() == i.meta.name.to_string()
                                && m.destination() == me
                        }))
            })
            .flat_map(|i| i.spec.ports.iter().map(String::as_str))
            .collect();
        // Taps for nobody. A cold move stops the guest here and starts it
        // there — and left this node's half of the wire standing: the tap
        // stayed programmed, the port went on reporting `node=<here>`, and the
        // node actually running the guest politely refused to claim a port
        // another machine spoke for. Found live as a write ping-pong on one
        // port object. Once the guest stops concerning this node (the
        // migration record is gone), its tap does too.
        //
        // The same for what the datapath does not count as a port of this node:
        // the guest was started on another one while nobody heard this one.
        let wired = taps.keys().cloned().chain(self.datapath.left_over());
        for port_name in wired.collect::<Vec<_>>() {
            // Without the instance record we cannot identify its ports.
            // Preserve the wire as well until the inventory is reconciled.
            // One that names another project's network, or one without a number of
            // its own, is taken out all the same, whoever's guest is on it.
            let is_wireless = cell.is_wireless(&port_name);
            if !is_wireless
                && (has_unknown_guest
                    || in_my_share.contains(port_name.as_str())
                    || cell.may_be_in_use(&port_name))
            {
                continue;
            }
            // A deleting port's teardown is the owner path's below — it is the
            // one that reports `Released`, and a second unprogram here would
            // count the same failure twice.
            if ports.get(&port_name).is_some_and(|p| p.meta.is_deleting()) {
                continue;
            }
            tracing::info!(port = %port_name, is_wireless,
                "tearing down a tap for a port that gets none here");
            if let Err(e) = self.datapath.unprogram(&port_name).await {
                tracing::warn!(port = %port_name, error = %e, "the leftover tap would not go");
                pass.failures += 1;
            } else {
                pass.actions += 1;
            }
        }
        let taps = match self.datapath.observe().await {
            Ok(programmed) => taps_of(&programmed),
            Err(e) => {
                tracing::error!(error = %e, "could not re-read the datapath after the sweep");
                pass.failures += 1;
                return;
            }
        };
        // What answers, for the members something is actually sending traffic
        // to. Before the ports are reported on, so the reading lands in the
        // same write as everything else this node says about them.
        //
        // Nothing is probed for balancers nobody could read, and the ports keep
        // the last reading: the balancer fails open.
        let answering = self.probe_members(cell, &taps).await;

        // What each port's firewall turned away, read once for the pass. Empty
        // on a datapath that does not filter here, which is what makes the
        // status absent rather than zero.
        let guarded = self.guarded(cell, &taps);
        let turned_away = match &guarded {
            Ok(judged) => self.turned_away(&judged.guarded).await,
            Err(_) => BTreeMap::new(),
        };
        // The wire a guest's frame leaves this node on, when this node is its
        // first hop — for the one check that can only be made here: does the
        // network's MTU fit it. Read once per pass.
        let uplink = match &self.localnet {
            Some(_) => crate::mtu::uplink_mtu("ip").await,
            None => None,
        };
        let same_segment = self.localnet.as_ref().map(|l| l.filters_same_segment());
        let range_in_use = self
            .range_in_use
            .lock()
            .expect("the map is never poisoned")
            .clone();

        for port in ports.values() {
            progress::made();
            let name = port.meta.name.to_string();
            let owner = port.status.node.as_deref();
            // …but reporting on it is a different question from carrying it. A
            // port whose status belongs to another node stays that node's to
            // speak for, even when a guest of this one is plugged into it —
            // which is the ordinary state of affairs for the few moments after
            // a guest arrives here and before its port object is moved. Writing
            // it anyway would be refused, and being refused every pass is how a
            // real disagreement about ownership gets lost in the noise.
            let mine_to_report = owner == Some(self.config.node.as_str())
                || (owner.is_none() && referenced.contains(name.as_str()));
            if mine_to_report {
                let network_mtu = networks.get(&port.spec.network).map(|n| n.mtu).unwrap_or(0);
                let has_rules = match &guarded {
                    Ok(judged) => judged
                        .guarded
                        .iter()
                        .any(|g| g.port == name && g.is_restricted()),
                    Err(_) => !port.spec.security_groups.is_empty(),
                };
                self.port_pass(
                    port,
                    &taps,
                    in_my_share.contains(name.as_str()),
                    PortFacts {
                        answering: answering.get(name.as_str()),
                        dropped: turned_away.get(name.as_str()).copied(),
                        same_segment,
                        range_in_use: range_in_use.get(name.as_str()),
                        no_wire: cell.no_wire(port),
                        has_rules,
                        network_mtu,
                        uplink: uplink.as_ref(),
                    },
                    pass,
                )
                .await;
            }
        }

        // The routing daemon, after the wires: what this cell announces is a
        // statement about addresses the passes above have just made true.
        progress::step("announcing the networks of the guests");
        self.bgp_pass(cell, pass).await;

        // Receiving comes last, so that on the pass where a guest arrives and
        // is claimed above, the receiver it came through is taken down in the
        // same sweep. A receiver left listening holds a memory reservation on a
        // node that is not running the guest.
        self.destination_pass(&taps, cell, &host, pass).await;

        // After the guests, because a capture is of a stopped guest and the
        // pass above is what stops one: asked for and acted on in the same
        // sweep rather than a resync later.
        self.capture_pass(&mine, &host, cell, pass).await;

        self.refresh_guests(&held, &taps, cell);
        // What this node keeps that nothing needs any more. After the guests,
        // because a guest that started this pass is what keeps its image.
        self.forget_unneeded_images(&host, cell, &held, pass).await;

        // And the cell's names. Asked for separately from `instances`, which
        // is only what this node holds: a name is only useful if the machine
        // next door can use it, and that machine is usually on another node.
        match self.cell.directory().await {
            Ok(names) => self.names.replace(names),
            Err(e) => {
                // Kept rather than cleared. A resolver that forgot every name
                // because one read failed would take the cell's DNS down for
                // a hiccup; the names it holds are still the names it had.
                tracing::warn!(error = %e, "could not read the cell's names; keeping the last set");
                pass.failures += 1;
            }
        }
        // Before the node status is written, because the status is where this
        // node's Ceph report goes and the pass fills it in.
        self.mark_held_devices(&mut host, cell);
        progress::step("looking after Ceph");
        self.ceph_pass(&mut host, pass).await;
        self.node_pass(&held, cell, &host, pass).await;
    }

    /// Ask for the disks of all guests that are this node's, together. One that does
    /// not answer is waited for once, and refused at once when its guest is looked
    /// after. Asked for one by one, a hundred of them would hold up the rest of the
    /// pass for minutes.
    async fn look_at_disks(&self, cell: &CellView) {
        let me = Some(self.config.node.as_str());
        let mine = cell.instances.iter().filter(|instance| {
            let holder = instance
                .status
                .node
                .as_deref()
                .or(instance.spec.node.as_deref());
            holder == me
                && instance.spec.boot_volume.is_empty()
                && cell.untouchable(&instance.meta.name.to_string()).is_none()
        });
        let looks = mine.map(|instance| async move {
            let name = instance.meta.name.to_string();
            let _ = self.vmm.root_disk_gib(&name).await;
        });
        futures::future::join_all(looks).await;
    }

    fn ownership(&self, owner: Option<&str>, assigned: Option<&str>) -> Ownership {
        let me = self.config.node.as_str();
        // The stored status wins over the spec on purpose. A scheduler that
        // has re-assigned an instance does not thereby make it ours: the node
        // that holds it has to let go first, and until it has, acting here
        // would mean two machines running one guest.
        if owner == Some(me) {
            Ownership::Mine
        } else if assigned == Some(me) {
            Ownership::Claim
        } else {
            Ownership::Skip
        }
    }

    /// See [`velstra_cloud_model::ha::FENCED_FROM_LABEL`].
    fn was_fenced_from(&self, instance: &Instance) -> bool {
        velstra_cloud_model::ha::taken_from(
            &instance.meta.labels,
            instance.spec.node.as_deref(),
            &self.config.node,
        )
    }

    /// This node was fenced and the guest given to another one. Usually it was
    /// powered off and there is nothing left; if the guest is still here, the
    /// fencing did not do what somebody confirmed it had.
    async fn end_a_fenced_guest(&self, instance: &Instance, host: &HostState, pass: &mut Pass) {
        let name = instance.meta.name.to_string();
        // Also one that does not answer: here it has been said, by whoever fenced
        // this machine, that nothing of it is left.
        if !host.runs(&name) && !host.unanswered.contains(&name) {
            return;
        }
        // Asked for by name, because a list may be half a minute old. The guest may
        // have been moved back here since, and what runs here is then the only copy.
        match self.cell.instance(&name).await {
            Ok(Some(now)) if self.was_fenced_from(&now) => {}
            Ok(_) => return,
            Err(e) => {
                tracing::warn!(error = %e, instance = %name,
                    "could not ask whether this guest is still another node's; it is left alone");
                pass.failures += 1;
                return;
            }
        }
        tracing::error!(instance = %name,
            "this node was fenced and this guest given to another one, and it still runs here; \
             ending it. Check that fencing really stops this machine");
        // It is one of two on one disk, and not asked to end.
        if let Err(e) = self.vmm.pull_the_plug(&name) {
            tracing::error!(error = %e, instance = %name, "could not kill it at once");
        }
        match self.vmm.kill(&name).await {
            Ok(()) => pass.actions += 1,
            Err(e) => {
                tracing::error!(error = %e, instance = %name, "could not end it");
                pass.failures += 1;
            }
        }
    }

    // ---- instances -------------------------------------------------------

    async fn instance_pass(
        &self,
        stored: &Instance,
        host: &HostState,
        programmed: &BTreeMap<String, ProgrammedPort>,
        cell: &CellView,
        moving: &Moving,
        pass: &mut Pass,
    ) {
        let ports = &cell.ports;
        // Owned, because the loop below acts and then looks again: the decision
        // it makes on the second round has to be made against what the datapath
        // says *then*, not against the snapshot this pass opened with.
        let mut programmed = programmed.clone();
        let mut taps = taps_of(&programmed);
        let name = stored.meta.name.to_string();
        let acted_on = stored.meta.generation;
        let mut host = host.clone();
        let mut outcome = Ok(());
        // What it waits for that ends by itself. Not a failure, and as little ready.
        let mut waits = None;
        // Its root disk. Not asked of one that boots from a volume.
        let mut disk = None;
        let mut is_disk_elsewhere = false;
        // Of one that is being deleted: whether its files are, and why not.
        let mut files = Files::Untouched;
        let mut unread = None;
        let mut previous: Option<Vec<Action>> = None;
        let mut closed: BTreeMap<String, Closed> = BTreeMap::new();
        // Outside the round loop: the note has to survive to the report below,
        // which is where the status this pass publishes is assembled.
        let mut asked_to_stop_at: Option<velstra_cloud_model::meta::Timestamp> =
            stored.status.stop_requested_at;
        // A guest that is missing while a migration of it is open is the one
        // case where this node reports and does nothing else. Tearing down is
        // still allowed: a delete is a decision somebody made about the object,
        // and it outranks a migration that is on its way to being abandoned.
        //
        // Not during a live transfer, though. There it could tear down the wrong
        // copy, or say that nothing is left while the guest runs elsewhere.
        let transferring = moving.transferring.contains(&name);
        let frozen = transferring || (!stored.meta.is_deleting() && moving.stalled.contains(&name));

        for round in 0..=ROUNDS {
            if frozen {
                break;
            }
            // The status the pure function judges is what this machine says,
            // never what the store remembers. This one line is the difference
            // between an agent that re-derives and an agent that repeats a
            // start it already performed but never got to report.
            let mut observed = stored.clone();
            observe_instance(
                &mut observed.status,
                &host,
                &name,
                stored.meta.is_deleting(),
                stored.spec.console,
                // No reading on the deciding pass: what a guest is *using* is
                // reported, never acted on, so taking one here would be work
                // done once per round for a number nothing in the loop reads.
                None,
                stored.spec.vcpus,
                self.config.usage_every_ms,
            );

            let disk_gib = if stored.spec.boot_volume.is_empty() {
                match self.look_for_its_disk(stored, &host, cell).await {
                    Ok(found) => {
                        found.note_on(&mut observed);
                        let gib = found.gib();
                        is_disk_elsewhere = guests_disk::is_elsewhere(&observed, gib.is_some());
                        disk = Some(found);
                        gib
                    }
                    // It can be ended without its disk, and its ports can go.
                    Err(why) if stored.meta.is_deleting() => {
                        unread = Some(why.to_string());
                        None
                    }
                    Err(why) => {
                        outcome = Err(why.to_string());
                        break;
                    }
                }
            } else {
                None
            };
            let actions = reconcile_instance(
                &observed,
                // By digest, because that is what the bytes are stored under:
                // an image may be called `debian-13` and a node's copy of it is
                // the same file as every other object carrying those bytes.
                cell.image(stored.spec.image.as_str())
                    .ok()
                    .and_then(|i| crate::hostfs::stored_as(&i.digest))
                    .is_some_and(|name| host.images.contains(&name)),
                // Not "is there a tap": a port whose group gained a member is
                // carried and out of date, and a check that only asked whether
                // it was present would never notice.
                &stored
                    .spec
                    .ports
                    .iter()
                    .map(|p| match (programmed.get(p.as_str()), ports.get(p)) {
                        (Some(have), Some(port)) => self.in_force(cell, p, have, &port.spec),
                        // Carried, but its object has not reached this cell yet:
                        // there is nothing to compare against, and asking for it
                        // to be programmed again would fail for want of the very
                        // object that is missing.
                        (Some(_), None) => true,
                        (None, _) => closed.contains_key(p),
                    })
                    .collect::<Vec<_>>(),
                !stored.spec.boot_volume.is_empty() || disk_gib.is_some(),
                // And how big it actually is, so a growth the API accepted and
                // the quota charged for reaches the disk.
                disk_gib,
                // What else is on this machine, and how far along it is. The
                // order is a property of the node rather than of any guest, so
                // it can only be answered here — with the whole list in hand.
                Self::start_gate_for(stored, &cell.instances, &host),
                velstra_cloud_model::meta::Timestamp::now(),
            );

            // Letting go of the finalizer is a metadata write, which belongs to
            // a controller (see `access::judge`). What the node can do is make
            // the fact observable, and it does that in the status below.
            let work: Vec<Action> = actions.into_iter().filter(|a| !is_release(a)).collect();
            if work.is_empty() {
                break;
            }
            // Before anything of a start is done: what is left of its hypervisor says
            // where the other disk is.
            let starts =
                |a: &Action| matches!(a, Action::StartVm { .. } | Action::RestartCrashedVm { .. });
            if work.iter().any(starts)
                && let Some(why) = cell.misplaced.keeps_down(stored)
            {
                outcome = Err(why);
                break;
            }
            // Doing it again asks for exactly the same thing: this is as far as
            // the machine goes right now. Whether that is a problem is settled
            // by the status below, not by trying harder.
            if previous.as_ref() == Some(&work) {
                break;
            }
            if round == ROUNDS {
                outcome = Err(format!(
                    "this node did the same work {ROUNDS} times and the machine still asks for it"
                ));
                break;
            }
            previous = Some(work.clone());

            let mut undone = None;
            for action in &work {
                let done = match action {
                    Action::DeleteVm { .. } => {
                        let found = match unread.take() {
                            Some(why) => Err(why),
                            None => Ok(disk.as_ref()),
                        };
                        let deleted = self.end_and_delete(stored, found).await;
                        deleted.map(|left| files = left).map_err(Undone::from)
                    }
                    _ => self.perform_instance(action, stored, &taps, cell).await,
                };
                match done {
                    Ok(()) => {
                        pass.actions += 1;
                        // The button was pressed; note when, so the next pass
                        // can tell a guest that is shutting down from one that
                        // is never going to. Written here rather than inside
                        // `perform_instance`, which does not own a status.
                        if matches!(action, Action::StopVm { .. }) {
                            asked_to_stop_at
                                .get_or_insert_with(velstra_cloud_model::meta::Timestamp::now);
                        }
                    }
                    Err(Undone::Unfiltered(port, shut)) => {
                        self.closed_ports.note(&port, &shut.why);
                        if !self.vmm.leaves_ports_down() {
                            let why = format!(
                                "{port} stays closed for now: {}. The guest waits for it, because \
                                 {} opens the ports of a guest as soon as it starts",
                                shut.why,
                                self.vmm.vmm_name()
                            );
                            undone = Some(Undone::Failed(why));
                            break;
                        }
                        taps.insert(port.clone(), shut.tap.clone());
                        closed.insert(port, shut);
                    }
                    Err(why) => {
                        // The order in `reconcile_instance` is load-bearing, so
                        // a failed step stops the rest: a guest started without
                        // the port that failed to program is worse than a guest
                        // that has not started.
                        undone = Some(why);
                        break;
                    }
                }
            }
            match undone {
                None => {}
                Some(Undone::Waits(what)) => {
                    waits = Some(what);
                    break;
                }
                Some(Undone::Failed(why)) => {
                    outcome = Err(why);
                    break;
                }
                Some(Undone::Unfiltered(_, shut)) => {
                    outcome = Err(shut.why);
                    break;
                }
            }

            host = match self.look().await {
                Ok(host) => host,
                Err(e) => {
                    outcome = Err(e.to_string());
                    break;
                }
            };
            programmed = match self.datapath.observe().await {
                Ok(fresh) => fresh,
                Err(e) => {
                    outcome = Err(e.to_string());
                    break;
                }
            };
            taps = taps_of(&programmed);
            for (port, shut) in &closed {
                taps.entry(port.clone()).or_insert_with(|| shut.tap.clone());
            }
        }
        if let (Ok(()), Files::Left(why)) = (&outcome, &files) {
            outcome = Err(why.clone());
        }
        if let (Ok(()), None, Some(why)) = (&outcome, &waits, closed::runs_without(&closed)) {
            outcome = Err(why);
        }
        if outcome.is_ok() && is_disk_elsewhere && !stored.meta.is_deleting() {
            outcome = Err(match &disk {
                Some(InPlace::Another(id)) => self.says_it_is_another(stored, &host, id),
                _ => guests_disk::what_is_wrong(stored, host.may_run(&name)),
            });
        }

        // This node holds nothing of the object when no guest of it is here, none of its
        // ports are in the datapath, and the delete of its files has succeeded, now or
        // before. That no process is left says nothing of its disk.
        let deleting = stored.meta.is_deleting();
        let is_down = deleting
            && !transferring
            && !host.may_run(&name)
            && stored.spec.ports.iter().all(|p| !taps.contains_key(p));
        let is_deleted = outcome.is_ok() && matches!(files, Files::Deleted);
        let has_let_go = is_down
            && !host.vms.contains_key(&name)
            && (is_deleted || has_let_go(&stored.status.conditions));
        let released = match &outcome {
            Err(why) if deleting && !has_let_go => {
                let only_files = is_down && matches!(files, Files::Left(_));
                let disk = self.vmm.disk_path(&name);
                let dir = disk.as_deref().and_then(Path::parent);
                not_let_go(&self.config.node, dir, why, only_files, acted_on)
            }
            _ => release_condition(has_let_go, deleting, acted_on),
        };

        let mut next = stored.clone();
        next.status.node = Some(self.config.node.clone());
        next.status.observed_generation = acted_on;
        next.status.on_node_loss = Some(stored.spec.on_node_loss);
        if let Some(disk) = &disk {
            disk.note_on(&mut next);
        }
        // Set before the observation, which clears it again the moment the
        // guest is actually gone — so the note lives exactly as long as
        // somebody is waiting on a shutdown.
        next.status.stop_requested_at = asked_to_stop_at;
        observe_instance(
            &mut next.status,
            &host,
            &name,
            stored.meta.is_deleting(),
            stored.spec.console,
            // The reading that is reported. Taken once, on the pass that
            // writes the status, from the host's own view of the guest's
            // process and its wires.
            self.sample_guest(&host, &name, stored, &taps).await,
            stored.spec.vcpus,
            self.config.usage_every_ms,
        );
        if let Some(said) = moving.transfer.get(&name) {
            next.status.transfer = said.clone();
        }
        if next
            .status
            .transfer
            .as_ref()
            .is_some_and(|t| t.state == velstra_cloud_model::handover::TransferState::Gone)
        {
            // Not `Stopped`: it may be running on the destination.
            next.status.state = velstra_cloud_model::resources::InstanceState::Unknown;
        }
        next.status.addresses = if stored.meta.is_deleting() {
            Vec::new()
        } else {
            stored
                .spec
                .ports
                .iter()
                .filter_map(|p| ports.get(p))
                .filter_map(|p| p.spec.address.clone())
                .collect()
        };
        // A transfer this node could not start is reported here, on the object
        // an operator is already looking at. The source may not write the
        // migration's status — that belongs to the destination — so this is the
        // only place the sentence can go, and a failure nobody can read is a
        // failure nobody fixes.
        if let (Ok(()), Some(why)) = (&outcome, moving.trouble.get(&name)) {
            outcome = Err(why.clone());
            waits = None;
        }

        let copying = moving.progress.get(&name).filter(|_| outcome.is_ok());
        if copying.is_some() || waits.is_some() {
            for kind in ["Ready", "HostActions"] {
                let said = match (copying, &waits) {
                    (None, Some(what)) => fetching_condition(kind, what, acted_on),
                    (what, _) => velstra_cloud_model::meta::Condition::new(
                        kind,
                        velstra_cloud_model::meta::ConditionStatus::Unknown,
                        "CopyingDisk",
                        what.map_or("", String::as_str),
                        acted_on,
                    ),
                };
                set_condition(&mut next.status.conditions, said);
            }
        } else {
            set_condition(
                &mut next.status.conditions,
                host_condition(&outcome, acted_on),
            );
            let ready = instance_condition(&next);
            set_condition(&mut next.status.conditions, ready);
        }
        cell.misplaced.say_on_guest(&mut next);
        open_disks::say_what_is_missing(&mut next, &host);
        set_condition(&mut next.status.conditions, released);
        if outcome.is_err() {
            pass.failures += 1;
        }

        self.report(&self.instances, stored, next, pass).await;
    }

    /// What each port's firewall turned away, from the kernel's own counters.
    ///
    /// Empty unless this node is the first hop: on any other datapath the
    /// rules are enforced somewhere else, and inventing a zero here would
    /// claim a firewall this node does not have.
    async fn turned_away(
        &self,
        guarded: &[crate::nftfilter::Guarded],
    ) -> BTreeMap<String, crate::nftfilter::Dropped> {
        let Some(localnet) = &self.localnet else {
            return BTreeMap::new();
        };
        if !guarded.iter().any(crate::nftfilter::Guarded::is_restricted) {
            return BTreeMap::new();
        }
        match localnet.filter_counters().await {
            Ok(listing) => crate::nftfilter::counters(&listing, guarded),
            Err(e) => {
                // A reading this node could not take is not a failed pass:
                // everything else it says about the port is still true, and
                // the previous reading stays where it is.
                tracing::debug!(error = %e, "could not read the firewall's counters");
                BTreeMap::new()
            }
        }
    }

    async fn perform_instance(
        &self,
        action: &Action,
        instance: &Instance,
        taps: &BTreeMap<String, String>,
        cell: &CellView,
    ) -> Result<(), Undone> {
        let ports = &cell.ports;
        may_be_given(action, instance)?;
        let guest = instance;
        let result = match action {
            // Resolved from the cell, exactly as ProgramPort resolves its port:
            // the decision names what must be present, the agent looks up what
            // it needs to make that true.
            Action::PullImage { digest } => match cell.verified_image(digest) {
                // `digest` is the image's *name* — what the decision refers to.
                // What verifies the download is `spec.digest`, which is why it
                // is passed separately: the two used to be the same string, and
                // that forced every image to be called `sha256-<64 hex>` in
                // every list an operator reads.
                Ok(image) => match self.image_may_be_used(digest, image) {
                    Ok(()) => self.fetch(digest, &image.digest, &image.source_url).await,
                    Err(why) => Err(crate::host::HostError::failed(why)),
                },
                Err(why) => Err(crate::host::HostError::failed(why)),
            },
            Action::GrowDisk { instance, gib } => self.vmm.grow_disk(instance, *gib).await,
            Action::CreateDisk {
                instance,
                gib,
                image,
            } => {
                // The image's declared format, taken from the object rather
                // than assumed: the disk is handed to the VMM as raw, so a
                // qcow2 image has to be converted and not copied.
                //
                // A guest that names no image gets an empty disk. One that
                // names an image this pass knows nothing about gets none: an
                // empty disk under its name would be there on the next pass,
                // and nothing would ever fill it.
                let (digest, format) = if image.is_empty() {
                    ("", Default::default())
                } else {
                    let spec = cell.verified_image(image)?;
                    // The same judgement the fetch makes, here too. A cached
                    // image is one no `PullImage` is ever emitted for, so this
                    // is the only door left: without it, turning signature
                    // enforcement on stopped nothing that was already on the
                    // disk.
                    self.image_may_be_used(image, spec)?;
                    // The bytes are on disk under their digest, so that is what
                    // finds them.
                    (spec.digest.as_str(), spec.format)
                };
                self.is_to_get_a_disk(guest).await?;
                self.vmm.create_disk(instance, *gib, digest, format).await
            }
            Action::ProgramPort { port } => match ports.get(port) {
                Some(p) => {
                    // Said out loud rather than guessed at: a datapath that
                    // programmed the port without knowing its segment would be
                    // putting a tenant's frames somewhere nobody chose.
                    let network = cell.network_for(p)?;
                    self.may_wire(cell, taps, port)?;
                    let rules = match self.rules_to_program(cell, port, &p.spec) {
                        Ok(rules) => rules,
                        // A port that has never been made begins with no
                        // allowances, where that means closed. One that has been
                        // is not here at all: what it was given stands.
                        Err(why) if self.datapath.denies_by_default() => {
                            tracing::warn!(%port, "made with no allowances for now: {why}");
                            Vec::new()
                        }
                        Err(why) => return Err(format!("{port} gets no wire yet: {why}").into()),
                    };
                    // Its last node was fenced and cannot give the port back. From
                    // every node the cell has written on the guest: the last one may
                    // have been lost before it had taken the port from the one before.
                    let fenced: Vec<&str> =
                        velstra_cloud_model::ha::fenced_from(&instance.meta.labels)
                            .filter(|node| *node != self.config.node)
                            .collect();
                    if !fenced.is_empty()
                        && let Err(why) = self
                            .datapath
                            .take_over(port, &p.spec, network, &fenced)
                            .await
                    {
                        // Making it fails as well then, and says so.
                        tracing::debug!(%port, ?fenced, "not taken over: {why}");
                    }
                    match self.datapath.program(port, &p.spec, network, &rules).await {
                        Ok(_) => return Ok(self.far_end(cell, port).await?),
                        Err(HostError::Unfiltered { tap, why }) => {
                            return Err(Undone::Unfiltered(port.clone(), Closed { tap, why }));
                        }
                        Err(e) => Err(e),
                    }
                }
                // The port object has not reached this cell's store yet. Not an
                // error on the machine — a thing to wait for, said out loud on
                // the instance so nobody has to guess which half is late.
                None => Err(crate::host::HostError::failed(format!(
                    "{port} is not in the store yet"
                ))),
            },
            Action::UnprogramPort { port } => self.datapath.unprogram(port).await,
            Action::StartVm { .. } | Action::RestartCrashedVm { .. } => {
                if let Some(why) = self.returned.may_not_start(&instance.meta.name.to_string()) {
                    return Err(why.to_string().into());
                }
                self.still_holds(instance).await?;
                self.all_filtered(cell, &instance.spec.ports, taps)?;
                let devices = match self.devices_for(instance, cell).await {
                    Ok(devices) => devices,
                    // Said on the instance rather than logged: an operator
                    // asking why their guest will not start should not have to
                    // find the agent's log on whichever machine ran it.
                    Err(why) => return Err(why.into()),
                };
                let image_digest = cell
                    .image(instance.spec.image.as_str())
                    .map(|i| i.digest.clone())
                    .unwrap_or_default();
                let boot_disk = match self.boot_disk_for(instance).await {
                    Ok(disk) => disk,
                    // Said on the instance, like the devices above: a guest
                    // whose root disk is not open yet is waiting for the pool,
                    // and the operator should read that on the object rather
                    // than in an agent's journal.
                    Err(why) => return Err(why.into()),
                };
                let cloud_init = self.cloud_init_seed(instance, ports, taps, cell)?;
                match self.vm_request(
                    instance,
                    taps,
                    ports,
                    &image_digest,
                    Resolved {
                        baseline: self.declared_baseline().await?,
                        devices,
                        boot_disk,
                        machine_type: instance.spec.machine_type.clone(),
                    },
                    cloud_init,
                ) {
                    Ok(request) => self.vmm.start(&request).await,
                    Err(why) => Err(crate::host::HostError::failed(why)),
                }
            }
            // The ACPI button, and a note that it was pressed — the model needs
            // the second half to know when asking has stopped being useful.
            Action::StopVm { instance } => self.vmm.stop(instance).await,
            // The note is written by the caller of `perform`, which owns the
            // status it will report; see where the pass records it.
            Action::KillVm { instance } => self.vmm.kill(instance).await,
            other => Err(crate::host::HostError::failed(format!(
                "{other:?} is not an instance action"
            ))),
        };
        result.map_err(Undone::from)
    }

    fn vm_request(
        &self,
        instance: &Instance,
        taps: &BTreeMap<String, String>,
        ports: &BTreeMap<String, Port>,
        // What identifies the bytes, as against what identifies the object. A
        // VMM needs the first: the disk it boots was made from a file filed
        // under the digest, and an image called `debian-13` says nothing about
        // which bytes that is.
        image_digest: &str,
        resolved: Resolved,
        cloud_init: Option<CloudInitSeed>,
    ) -> Result<VmRequest, String> {
        let mut wanted = Vec::with_capacity(instance.spec.ports.len());
        for port in &instance.spec.ports {
            match taps.get(port) {
                Some(tap) => wanted.push(Nic {
                    tap: tap.clone(),
                    // From the object, so the guest comes up as the NIC the
                    // rest of the platform already knows. A port whose object
                    // has not arrived yet still starts the guest — the tap is
                    // what it cannot boot without.
                    mac: match ports.get(port) {
                        Some(stored) => firewall::mac_of(port, stored)?,
                        None => None,
                    },
                }),
                None => return Err(format!("{port} is not programmed on this node")),
            }
        }
        Ok(VmRequest {
            instance: instance.meta.name.to_string(),
            vcpus: instance.spec.vcpus,
            memory_mib: instance.spec.memory_mib,
            image: image_digest.to_string(),
            root_disk_gib: instance.spec.root_disk_gib,
            boot_disk: resolved.boot_disk,
            boot_volume: (!instance.spec.boot_volume.is_empty())
                .then(|| instance.spec.boot_volume.clone()),
            nics: wanted,
            // What this guest is to be given, as declared on this node right
            // now. A guest already running is unaffected: it keeps the CPU it
            // booted with, and adopts this one the next time it starts.
            cpu_baseline: resolved.baseline,
            machine_type: resolved.machine_type,
            devices: resolved.devices,
            cloud_init,
        })
    }

    /// Whether a public address handed to a guest leads anywhere from here.
    ///
    /// Only where this node answers for the next hop a routed address is told to
    /// default through: its own bridges, or a fabric. A bare tap node handing
    /// out that route would take the guest off the network.
    pub(super) fn delivers_public(&self) -> bool {
        self.localnet.is_some() || self.datapath.datapath_name() == "fabric"
    }

    /// What the guest is told on its first boot.
    ///
    /// Its first boot is the only one that asks, so an address left out here is
    /// left out for good. A guest that may have a public address nobody could
    /// read waits for the next pass.
    fn cloud_init_seed(
        &self,
        instance: &Instance,
        ports: &BTreeMap<String, Port>,
        taps: &BTreeMap<String, String>,
        cell: &CellView,
    ) -> Result<Option<CloudInitSeed>, String> {
        let delivers = self.delivers_public();
        if delivers && !instance.spec.ports.is_empty() && !cell.knows_floating() {
            return Err(
                "this cell's public addresses cannot be read, and the guest is told of its own \
                 only once"
                    .to_string(),
            );
        }
        if delivers && let Some(address) = cell.doubted_address(&instance.spec.ports) {
            return Err(format!(
                "{address} may be this guest's public address and cannot be read, and the \
                 guest is told of its own only once"
            ));
        }
        let public = guests::public_addresses(&cell.floating_for_ports(), delivers);
        Ok(guests::derive(
            &[instance],
            ports,
            &cell.subnets,
            &cell.network_objects,
            taps,
            &public,
        )
        .into_iter()
        .next()
        .and_then(|view| {
            crate::metadata::render_network_config(&view).map(|network_config| CloudInitSeed {
                meta_data: crate::metadata::render_meta_data(&view),
                user_data: view.user_data.unwrap_or_default(),
                network_config,
            })
        }))
    }

    // ---- attachments -----------------------------------------------------

    /// Turning a guest that somebody built by hand into an image.
    ///
    /// The half nothing did: a `Capture` was created, assigned to the node
    /// holding the disk, and no agent ever claimed it — so the controller that
    /// makes an image out of a finished one never had a finished one to act on.
    ///
    /// What a capture is, concretely: copy the guest's disk somewhere it will
    /// survive, hash the bytes, and report the hash. The hash is not decoration
    /// — an image's *name* carries its digest and the agent that later fetches
    /// one refuses a name without it, which is what makes a pull verifiable.
    async fn capture_pass(
        &self,
        mine: &[&Instance],
        host: &HostState,
        cell: &CellView,
        pass: &mut Pass,
    ) {
        let captures = match self.cell.captures().await {
            Ok(captures) => captures,
            Err(e) => {
                tracing::error!(error = %e, "could not list captures");
                pass.failures += 1;
                return;
            }
        };
        let wanted: Vec<&velstra_cloud_model::resources::Capture> = captures
            .iter()
            .filter(|c| !c.meta.is_deleting())
            // Already done. Every pass after the first takes this path, so it
            // has to cost one comparison and no reads.
            .filter(|c| c.status.digest.is_none())
            .collect();
        if wanted.is_empty() {
            return;
        }
        let targets = match self.cell.backup_targets().await {
            Ok(targets) => targets,
            Err(e) => {
                tracing::error!(error = %e, "could not list backup targets");
                pass.failures += 1;
                return;
            }
        };
        for capture in wanted {
            match self.ownership(
                capture.status.node.as_deref(),
                Some(capture.spec.node.as_str()),
            ) {
                Ownership::Mine => {
                    progress::step(&format!("copying the disk of {}", capture.spec.instance));
                    let guest = mine
                        .iter()
                        .find(|i| i.meta.name.to_string() == capture.spec.instance);
                    let has_its_disk = match guest {
                        Some(guest) => self.may_be_captured(guest, host, cell).await,
                        None => true,
                    };
                    self.one_capture(capture, guest.copied(), has_its_disk, &targets, pass)
                        .await
                }
                Ownership::Claim => {
                    let me = self.config.node.clone();
                    self.claim(
                        &self.captures,
                        capture,
                        |status| status.node = Some(me),
                        pass,
                    )
                    .await
                }
                Ownership::Skip => {}
            }
        }
    }

    /// One capture: refuse what the model refuses, copy, hash, report.
    async fn one_capture(
        &self,
        capture: &velstra_cloud_model::resources::Capture,
        guest: Option<&Instance>,
        has_its_disk: bool,
        targets: &[velstra_cloud_model::resources::BackupTarget],
        pass: &mut Pass,
    ) {
        if let Err(why) =
            velstra_cloud_model::capture::is_of_its_own(&capture.meta.name, &capture.spec.instance)
        {
            let (no, why) = (ConditionStatus::False, why.to_string());
            return self
                .say_about_capture(capture, no, "Refused", &why, pass)
                .await;
        }
        let name = capture.meta.name.to_string();
        let view = velstra_cloud_model::capture::GuestView {
            name: capture.spec.instance.clone(),
            running: guest
                .map(|g| g.status.state == velstra_cloud_model::resources::InstanceState::Running)
                .unwrap_or(false),
            // This node holds the guest — that is what being assigned here
            // means — so a guest it cannot find in its own list is one that has
            // gone, not one that is unplaced.
            node: guest.map(|_| self.config.node.clone()),
            deleting: guest.map(|g| g.meta.is_deleting()).unwrap_or(false),
        };
        let target = targets
            .iter()
            .find(|t| t.meta.name.to_string() == capture.spec.target);
        let usable = target
            .map(|t| t.spec.accepting && t.status.writable != Some(false))
            .unwrap_or(false);

        // The model's own rule, asked here rather than re-derived. A running
        // guest is the refusal this exists for: a disk copied from under one is
        // crash-consistent, which a template stamped out a hundred times must
        // not be.
        if let Err(why) =
            velstra_cloud_model::capture::may_capture(&view, usable, &capture.spec.target)
        {
            self.say_about_capture(
                capture,
                ConditionStatus::False,
                "Refused",
                &why.to_string(),
                pass,
            )
            .await;
            return;
        }
        let Some(target) = target else { return };

        if !has_its_disk {
            let why = format!(
                "the root.raw of {} on this node is not known to be its root disk; its condition \
                 HostActions says what to do",
                capture.spec.instance
            );
            return self
                .say_about_capture(capture, ConditionStatus::False, "NoDisk", &why, pass)
                .await;
        }

        let from = match self.disk_to_read(&capture.spec.instance).await {
            Ok(from) => from,
            Err(why) => {
                return self
                    .say_about_capture(capture, ConditionStatus::False, "NoDisk", &why, pass)
                    .await;
            }
        };

        // Written under a temporary name and hashed *there*. The final name
        // carries the digest, and a digest cannot be known before the bytes
        // exist — so the copy is made, read back, and only then given the name
        // an image will be fetched by.
        let staging = format!(
            "{}/{}.capturing",
            target.spec.path.trim_end_matches('/'),
            name.replace('/', "~")
        );
        let copy = tokio::fs::copy(&from, &staging);
        let copied = progress::while_written(std::path::Path::new(&staging), copy).await;
        if let Err(e) = copied {
            tracing::warn!(capture = %name, error = %e, "the disk could not be copied out");
            pass.failures += 1;
            self.say_about_capture(
                capture,
                ConditionStatus::False,
                "CopyFailed",
                &e.to_string(),
                pass,
            )
            .await;
            return;
        }
        let digest = match crate::hostfs::sha256_file(std::path::Path::new(&staging)).await {
            // Prefixed here rather than in the hasher: `sha256_file` answers
            // what the bytes hash to, and *which* algorithm that was is part of
            // the name an image is fetched by — `capture::image_id` and
            // `image_url` both split on the colon.
            Ok(digest) => format!("sha256:{digest}"),
            Err(e) => {
                let _ = std::fs::remove_file(&staging);
                tracing::warn!(capture = %name, error = %e, "the copy could not be read back");
                pass.failures += 1;
                self.say_about_capture(
                    capture,
                    ConditionStatus::False,
                    "Unreadable",
                    &e.to_string(),
                    pass,
                )
                .await;
                return;
            }
        };
        let final_path = velstra_cloud_model::capture::image_url(&target.spec.path, &digest)
            .trim_start_matches("file://")
            .to_string();
        if let Err(e) = std::fs::rename(&staging, &final_path) {
            let _ = std::fs::remove_file(&staging);
            self.say_about_capture(
                capture,
                ConditionStatus::False,
                "CopyFailed",
                &format!("{staging} could not be moved into place: {e}"),
                pass,
            )
            .await;
            return;
        }
        let size = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        pass.actions += 1;

        let mut next = capture.clone();
        next.status.digest = Some(digest);
        next.status.size_bytes = size;
        next.status.finished_at = Some(velstra_cloud_model::meta::Timestamp::now());
        next.status.observed_generation = capture.meta.generation;
        set_condition(
            &mut next.status.conditions,
            Condition::new(
                "Ready",
                ConditionStatus::True,
                "Captured",
                &format!("copied to {final_path}"),
                capture.meta.generation,
            ),
        );
        self.report(&self.captures, capture, next, pass).await;
    }

    /// Say on the capture why it has not happened.
    async fn say_about_capture(
        &self,
        capture: &velstra_cloud_model::resources::Capture,
        status: ConditionStatus,
        reason: &str,
        message: &str,
        pass: &mut Pass,
    ) {
        let mut next = capture.clone();
        next.status.observed_generation = capture.meta.generation;
        set_condition(
            &mut next.status.conditions,
            Condition::new("Ready", status, reason, message, capture.meta.generation),
        );
        self.report(&self.captures, capture, next, pass).await;
    }

    async fn attachment_pass(
        &self,
        stored: &Attachment,
        host: &HostState,
        cell: &CellView,
        pass: &mut Pass,
    ) {
        if stored.spec.node != self.config.node {
            let volume = &stored.spec.volume;
            if host.volumes.contains_key(volume) {
                if let Err(e) = self.vmm.close_volume(&stored.spec.instance, volume).await {
                    tracing::warn!(%e, %volume, "could not release a moved attachment");
                    pass.failures += 1;
                    return;
                }
                // Observe on the next pass; never hand over an open handle.
                return;
            }
            if let Err(why) = open_disks::is_answered(host, &stored.spec.instance) {
                tracing::warn!(%why, %volume, "a moved attachment is not released yet");
                pass.failures += 1;
                return;
            }
            let mut next = stored.clone();
            next.status.node = None;
            next.status.attached = false;
            next.status.device = None;
            next.status.device_options.clear();
            self.report(&self.attachments, stored, next, pass).await;
            return;
        }
        let acted_on = stored.meta.generation;
        let volume = stored.spec.volume.clone();
        let mut host = host.clone();
        // Left as it is until somebody asks for the volume to be let go of.
        let misplaced = cell
            .misplaced
            .of(&stored.spec.instance)
            .filter(|_| !stored.meta.is_deleting())
            .filter(|_| {
                cell.misplaced
                    .is_out_of_place(&stored.spec.instance, &volume)
            });
        let mut outcome = misplaced.clone().map_or(Ok(()), Err);
        let mut previous: Option<Vec<Action>> = None;

        for round in 0..=ROUNDS {
            if misplaced.is_some() {
                break;
            }
            let mut observed = stored.clone();
            observed.status.attached = host.volumes.contains_key(&volume);

            let actions = reconcile_attachment(&observed);
            let work: Vec<Action> = actions.into_iter().filter(|a| !is_release(a)).collect();
            if work.is_empty() || previous.as_ref() == Some(&work) {
                break;
            }
            if round == ROUNDS {
                outcome = Err(format!(
                    "this node did the same work {ROUNDS} times and the machine still asks for it"
                ));
                break;
            }
            previous = Some(work.clone());

            let mut failed = None;
            for action in &work {
                match self.perform_attachment(action, stored).await {
                    Ok(()) => pass.actions += 1,
                    Err(why) => {
                        failed = Some(why);
                        break;
                    }
                }
            }
            if let Some(why) = failed {
                outcome = Err(why);
                break;
            }
            host = match self.look().await {
                Ok(host) => host,
                Err(e) => {
                    outcome = Err(e.to_string());
                    break;
                }
            };
        }

        // An open volume with other limits than its own is not finished, however it
        // came to have them.
        if outcome.is_ok()
            && !stored.meta.is_deleting()
            && let Some(limits) = host.limits.get(&volume)
            && *limits != stored.spec.limits
        {
            let guest = &stored.spec.instance;
            match self
                .vmm
                .limit_volume(guest, &volume, stored.spec.limits)
                .await
            {
                Ok(()) => pass.actions += 1,
                Err(e) => outcome = Err(e.to_string()),
            }
        }

        // A disappearing QEMU device does not prove that its block node has
        // closed the backing image. Retry that second cleanup step even when
        // query-block no longer lists the attachment; a failed attempt must
        // keep the finalizer until the storage handle is really gone.
        if stored.meta.is_deleting()
            && !host.volumes.contains_key(&volume)
            && host.vms.get(&stored.spec.instance).is_some_and(|vm| {
                vm.state == velstra_cloud_model::resources::InstanceState::Running
            })
            && let Err(e) = self
                .vmm
                .cleanup_detached_volume(&stored.spec.instance, &volume)
                .await
        {
            outcome = Err(e.to_string());
        }

        // That the volume is not in the list says nothing where nobody answered.
        let answered = open_disks::is_answered(&host, &stored.spec.instance);
        let is_answered = answered.is_ok();
        let attached = match is_answered {
            true => host.volumes.contains_key(&volume),
            false => stored.status.attached,
        };
        if stored.meta.is_deleting() {
            outcome = outcome.and(answered);
        }

        // The same observation as for an instance: the node has let go when
        // the volume is not open here. Two nodes with one volume open is the
        // failure the whole finalizer dance exists to prevent, so the signal a
        // controller acts on is a fact rather than an inference.
        let released = stored.meta.is_deleting() && !attached && outcome.is_ok();

        let mut next = stored.clone();
        next.status.node = Some(self.config.node.clone());
        next.status.observed_generation = acted_on;
        next.status.attached = attached;
        if is_answered {
            next.status.device = host.volumes.get(&volume).cloned();
            let options = host.device_options.get(&volume).cloned();
            next.status.device_options = options.unwrap_or_default();
        }
        let ready = match &misplaced {
            Some(why) => {
                let (no, reason) = (ConditionStatus::False, open_disks::WRONG_PLACE);
                Condition::new("Ready", no, reason, why, acted_on)
            }
            None => attachment_condition(&next),
        };
        set_condition(&mut next.status.conditions, ready);
        set_condition(
            &mut next.status.conditions,
            host_condition(&outcome, acted_on),
        );
        set_condition(
            &mut next.status.conditions,
            release_condition(released, stored.meta.is_deleting(), acted_on),
        );
        if outcome.is_err() {
            pass.failures += 1;
        }

        self.report(&self.attachments, stored, next, pass).await;
    }

    async fn perform_attachment(
        &self,
        action: &Action,
        attachment: &Attachment,
    ) -> Result<(), String> {
        let instance = attachment.spec.instance.as_str();
        let result = match action {
            Action::OpenVolume { volume, read_only } => {
                // From the attachment, because a node is not told about volumes
                // — the pool's own answer, mirrored here by a controller. Empty
                // means the pool has not placed it yet, and waiting is the
                // honest thing: the version that guessed built a path out of the
                // guest's directory and failed for ever with `No such file`.
                if attachment.spec.at.is_empty() {
                    return Err(format!(
                        "{volume} has not been placed by its pool yet, so there is nothing to open"
                    ));
                }
                crate::places::may_attach(attachment)?;
                if let Some(only_on) = &attachment.spec.only_on {
                    only_on.may_be_opened_on(volume, &self.config.node)?;
                }
                self.is_still_attached(attachment).await?;
                self.vmm
                    .open_volume(
                        instance,
                        volume,
                        &attachment.spec.at,
                        *read_only,
                        attachment.spec.limits,
                    )
                    .await
                    .map(|_| ())
            }
            Action::CloseVolume { volume } => self.vmm.close_volume(instance, volume).await,
            other => Err(crate::host::HostError::failed(format!(
                "{other:?} is not an attachment action"
            ))),
        };
        result.map_err(|e| e.to_string())
    }

    // ---- bgp -------------------------------------------------------------

    /// Keep the routing daemon saying what the cell claims, and report what
    /// the far end made of it.
    ///
    /// A no-op on any machine without a speaker or without a session assigned
    /// to it — which is every machine on most cells — so the ordinary cost is
    /// one list read. See [`crate::bgp`] for what gets announced and why it is
    /// derived rather than listed.
    async fn bgp_pass(&self, cell: &CellView, pass: &mut Pass) {
        let Some(speaker) = &self.bgp else { return };
        let peers = match self.cell.bgp_peers().await {
            Ok(peers) => peers,
            Err(e) => {
                tracing::error!(error = %e, "could not list bgp peers");
                pass.failures += 1;
                return;
            }
        };
        // A session nobody can read may be this gateway's, and "none of them
        // names this machine" is what silences the daemon.
        if !peers.is_whole() {
            tracing::error!(
                unreadable = peers.unreadable.len(),
                "some bgp peers cannot be read; the routing daemon keeps what it has"
            );
            pass.failures += 1;
            return;
        }
        let me = self.config.node.as_str();
        let mine: Vec<_> = peers.iter().filter(|p| p.spec.node == me).collect();
        if mine.is_empty() {
            // Nothing to say — which is different from nothing to do. A
            // `bgp-peers` object has no finalizer, so the last one naming this
            // machine vanishes between two passes, and the daemon it
            // programmed is still up, still announcing the cell to a router
            // that was told to stop trusting it. The one write this branch
            // may make is the empty file; whether it has to is asked of the
            // daemon (a machine that never spoke is not written to).
            let held = self
                .bgp_applied
                .lock()
                .expect("nothing panics holding the applied-config lock")
                .clone();
            let still_speaking = match &held {
                Some(applied) => !applied.sessions.is_empty(),
                None => speaker.is_speaking().await,
            };
            if still_speaking {
                let silence = crate::bgp::desired_for(me, &[], &[], &[], &[], &[], &[], false);
                match speaker.apply(&silence).await {
                    Ok(()) => {
                        pass.actions += 1;
                        *self
                            .bgp_applied
                            .lock()
                            .expect("nothing panics holding the applied-config lock") =
                            Some(silence);
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "could not silence the routing daemon");
                        pass.failures += 1;
                    }
                }
            }
            return;
        }
        // A daemon programmed from a half-read cell would announce a half-truth
        // to the router in front of everything.
        let nodes = match self.cell.nodes().await {
            Ok(nodes) if nodes.is_whole() && cell.announces_whole() => nodes,
            Ok(_) => {
                tracing::error!(
                    "not all of the cell can be read; the routing daemon keeps what it has"
                );
                pass.failures += 1;
                return;
            }
            Err(e) => {
                tracing::error!(error = %e, "could not read the cell for the bgp pass");
                pass.failures += 1;
                return;
            }
        };
        let networks: Vec<_> = cell.network_objects.values().cloned().collect();
        let subnets: Vec<_> = cell.subnets.values().cloned().collect();
        let ports: Vec<_> = cell.ports.values().cloned().collect();
        // Whether a `FromGateway` address can reach the guest from here: only
        // over an overlay. A node that is its guests' first hop has none.
        let overlay = self.localnet.is_none() && self.datapath.datapath_name() == "fabric";
        let desired = crate::bgp::desired_for(
            me,
            &peers,
            &networks,
            &subnets,
            &cell.floating(),
            &ports,
            &nodes,
            overlay,
        );
        let outcome = {
            let unchanged = self
                .bgp_applied
                .lock()
                .expect("nothing panics holding the applied-config lock")
                .as_ref()
                == Some(&desired);
            if unchanged {
                Ok(())
            } else {
                match speaker.apply(&desired).await {
                    Ok(()) => {
                        pass.actions += 1;
                        *self
                            .bgp_applied
                            .lock()
                            .expect("nothing panics holding the applied-config lock") =
                            Some(desired.clone());
                        Ok(())
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
        };
        let observed = match speaker.observe().await {
            Ok(observed) => observed,
            Err(e) => {
                tracing::warn!(error = %e, "the routing daemon would not say how its sessions are");
                pass.failures += 1;
                return;
            }
        };
        for stored in mine {
            let mut next = (*stored).clone();
            next.status.observed_generation = stored.meta.generation;
            next.status.node = Some(me.to_string());
            let seen = observed.get(&stored.spec.peer);
            next.status.session = seen.map(|o| o.state.clone()).unwrap_or_default();
            next.status.announced = seen.map(|o| o.announced).unwrap_or(0);
            let condition = match (&outcome, seen) {
                (Err(why), _) => Condition::new(
                    "Ready",
                    ConditionStatus::False,
                    "DaemonRefused",
                    why,
                    stored.meta.generation,
                ),
                (Ok(()), Some(o)) if o.state == "Established" => {
                    Condition::ready(stored.meta.generation)
                }
                (Ok(()), Some(o)) => Condition::new(
                    "Ready",
                    ConditionStatus::False,
                    "SessionDown",
                    &format!("the far end answers {}", o.state),
                    stored.meta.generation,
                ),
                (Ok(()), None) => Condition::new(
                    "Ready",
                    ConditionStatus::False,
                    "NotProgrammed",
                    "the daemon does not know this neighbour yet",
                    stored.meta.generation,
                ),
            };
            velstra_cloud_model::meta::set_condition(&mut next.status.conditions, condition);
            self.report(&self.bgp_peers, stored, next, pass).await;
        }
    }

    // ---- ports -----------------------------------------------------------

    /// A port carries no actions of its own — an instance's reconcile programs
    /// it, because a port exists to be plugged into something. What is left is
    /// to say what the datapath actually has, and to clean up a port that is
    /// being deleted on its own.
    /// Remove cached images this node has no use for.
    ///
    /// A hypervisor's image cache grew with every distinct image ever booted
    /// there and never shrank — on the filesystem that also holds every
    /// guest's root disk. Two rules, in order of how sure they are:
    ///
    /// * an image the **cell no longer has** can never be needed again, so it
    ///   goes as soon as it is unreferenced here. A node is told only of the images
    ///   it needs or has reported, so that is known only of one it had reported
    ///   before the list was read: another one may have come from a node that
    ///   shares this directory;
    /// * an image nothing on this node references and that was fetched longer
    ///   ago than the keep window goes too. It is a cache: the cost of being
    ///   wrong is one download, and the cost of never being wrong is a full
    ///   disk.
    ///
    /// Never an image a guest on this node was made from and never one being
    /// fetched. A guest's root disk is a *copy*, so removing the image it came
    /// from does not touch it — but a guest whose disk is not made yet still
    /// needs it, and that is what the reference check is for.
    async fn forget_unneeded_images(
        &self,
        host: &crate::host::HostState,
        cell: &CellView,
        mine: &[&Instance],
        pass: &mut Pass,
    ) {
        let keep_for = self.config.image_keep_seconds;
        if keep_for == 0 {
            return;
        }
        // Told apart from "the cell has none" only by the read having worked.
        // Without that, every image on this machine is one the cell no longer
        // has.
        if !cell.images.is_whole() {
            return;
        }
        let Some(unread) = cell.images_of_unread_guests() else {
            return;
        };
        // What the guests here are made from, by the name the bytes are filed
        // under. An instance with no disk yet still counts: it is about to be.
        let needed: std::collections::BTreeSet<String> = mine
            .iter()
            // A guest being torn down does not need the image it was made
            // from: its disk is a copy, and the copy is what is being removed.
            .filter(|i| !i.meta.is_deleting())
            .map(|i| i.spec.image.as_str())
            .chain(unread)
            .filter_map(|image| cell.image(image).ok())
            .filter_map(|i| crate::hostfs::stored_as(&i.digest))
            .collect();
        // Every digest the cell still knows, whoever holds it.
        let known: std::collections::BTreeSet<String> = cell
            .images
            .values()
            .filter_map(|i| crate::hostfs::stored_as(&i.spec.digest))
            .collect();

        // The same retention, applied to the half of the image directory
        // nothing ever swept: bytes under `incoming` that nobody is coming back
        // for. One knob, one sweep — a second timer would be a second thing to
        // explain.
        let reclaimed = self.vmm.forget_stale_arrivals(keep_for).await;
        if reclaimed > 0 {
            pass.actions += reclaimed;
        }

        for stored in &host.images {
            if needed.contains(stored) || host.fetching.contains(stored) {
                continue;
            }
            let unknown = !known.contains(stored) && cell.reported_images.contains(stored);
            let old = self
                .vmm
                .image_age_seconds(stored)
                .await
                .is_some_and(|age| age >= keep_for);
            if !unknown && !old {
                continue;
            }
            match self.vmm.forget_image(stored).await {
                Ok(()) => pass.actions += 1,
                Err(e) => {
                    tracing::warn!(image = %stored, error = %e, "could not remove a cached image");
                    pass.failures += 1;
                }
            }
        }
    }

    async fn port_pass(
        &self,
        stored: &Port,
        taps: &BTreeMap<String, String>,
        in_my_share: bool,
        facts: PortFacts<'_>,
        pass: &mut Pass,
    ) {
        let name = stored.meta.name.to_string();
        let mut outcome = Ok(());
        let mut taps = taps.clone();

        // Not gated on the tap still being there, and that guard was not a
        // cheap early exit — it was the bug. `unprogram` has more to undo than
        // the tap: on the fabric datapath it also removes the port and its
        // security group, which hold an address and a MAC. So a pass that
        // deleted the tap and then failed, or an agent replaced between the two,
        // left the rest in place and never came back for it — because on the
        // next pass there was no tap, so the condition that triggers the
        // teardown was false precisely because the teardown had half happened.
        //
        // `unprogram` is idempotent in both implementations, so asking again is
        // asking once.
        if stored.meta.is_deleting() {
            match self.datapath.unprogram(&name).await {
                Ok(()) => {
                    pass.actions += 1;
                    match self.datapath.observe().await {
                        Ok(fresh) => taps = taps_of(&fresh),
                        Err(e) => outcome = Err(e.to_string()),
                    }
                }
                Err(e) => outcome = Err(e.to_string()),
            }
        }

        let mut next = stored.clone();
        // A port whose guest is nobody of this node's is let go of, not
        // re-claimed: writing `node=<here>` back would keep the true holder
        // refusing to speak for it for ever. The sweep above has already taken
        // the tap; clearing the owner is what lets the node running the guest
        // claim the object on its next pass.
        next.status.node = if in_my_share || stored.meta.is_deleting() {
            Some(self.config.node.clone())
        } else {
            None
        };
        next.status.observed_generation = stored.meta.generation;
        next.status.programmed = taps.contains_key(&name);
        next.status.tap_device = taps.get(&name).cloned();
        // Kept rather than cleared when nobody asked: a balancer that was
        // removed leaves the last reading behind, and the next pass that cares
        // replaces it. The balancer fails open either way, so a stale reading
        // costs nothing — and it is still the truest thing this node knows.
        if let Some(up) = facts.answering {
            next.status.answering = up.clone();
        }
        // Same rule as `answering`, and for the same reason: a reading that
        // stops arriving is not a reading of zero.
        if let Some(d) = facts.dropped {
            next.status.dropped = Some(velstra_cloud_model::resources::Dropped {
                inbound_packets: d.inbound_packets,
                inbound_bytes: d.inbound_bytes,
                outbound_packets: d.outbound_packets,
                outbound_bytes: d.outbound_bytes,
            });
        }
        let ready = if let Some(in_use) = facts.range_in_use {
            // Before `programmed`: the tap is there and leads nowhere, which
            // is the refusal working, and "Ready" would be the one false
            // thing this report could say.
            Condition::new(
                "Ready",
                ConditionStatus::False,
                in_use.reason(),
                &in_use.message(),
                stored.meta.generation,
            )
        } else if let Some(NoWire { reason, why }) = &facts.no_wire {
            Condition::new(
                "Ready",
                ConditionStatus::False,
                reason,
                why,
                stored.meta.generation,
            )
        } else if next.status.programmed {
            Condition::ready(stored.meta.generation)
        } else if let Some(closed) = self.closed_ports.condition(&name, stored.meta.generation) {
            closed
        } else {
            Condition::new(
                "Ready",
                ConditionStatus::False,
                "NotProgrammed",
                "this node's datapath does not carry the port",
                stored.meta.generation,
            )
        };
        set_condition(&mut next.status.conditions, ready);
        set_condition(
            &mut next.status.conditions,
            host_condition(&outcome, stored.meta.generation),
        );
        // Two things only this node can say, said here rather than shown as a
        // claim. Both only on the local datapath: a fabric judges elsewhere.
        if let Some(filters_same_segment) = facts.same_segment {
            // "This port's rules are in force" is exactly the claim the
            // console makes, and on a node that cannot apply them to the guest
            // next door it is shut towards that guest instead. Said here, with
            // the reason.
            let condition = if !facts.has_rules || filters_same_segment {
                Condition::new(
                    "SameSegmentFiltered",
                    ConditionStatus::True,
                    if facts.has_rules {
                        "Filtered"
                    } else {
                        "NoRules"
                    },
                    "",
                    stored.meta.generation,
                )
            } else {
                Condition::new(
                    "SameSegmentFiltered",
                    ConditionStatus::False,
                    "ModuleMissing",
                    "this node cannot track a bridged flow (nf_conntrack_bridge is not loaded), \
                     so this port exchanges nothing with a guest on the same segment, whatever \
                     its rules allow. Load the module on the node and the next pass applies \
                     them there as well.",
                    stored.meta.generation,
                )
            };
            set_condition(&mut next.status.conditions, condition);
        }
        if let Some((iface, wire)) = facts.uplink {
            let condition =
                crate::mtu::condition(facts.network_mtu, *wire, 0, iface, stored.meta.generation)
                    .unwrap_or_else(|| {
                        Condition::new(
                            "MtuFits",
                            ConditionStatus::True,
                            "Fits",
                            "",
                            stored.meta.generation,
                        )
                    });
            set_condition(&mut next.status.conditions, condition);
        }
        // "This node holds nothing of it" — an observation, not an inference
        // from the action list, and the fact the port controller waits for
        // before it drops the release guard. It has to include `outcome`: a
        // teardown that failed part way leaves the tap gone and the fabric
        // still holding the port, and saying "released" on the strength of the
        // missing tap alone would drop the guard over exactly that state.
        let released = outcome.is_ok() && !next.status.programmed;
        set_condition(
            &mut next.status.conditions,
            release_condition(released, stored.meta.is_deleting(), stored.meta.generation),
        );
        if outcome.is_err() {
            pass.failures += 1;
        }

        self.report(&self.ports, stored, next, pass).await;
    }
}

/// What this pass knows about a port, gathered once and handed to
/// `port_pass` as one thing rather than as a growing list of arguments.
struct PortFacts<'a> {
    /// Which of this port's listener ports answered, when something is
    /// sending traffic to it. `None` is "nobody asked", which is not the
    /// same as "nothing answered" — see `PortStatus::answering`.
    answering: Option<&'a Vec<u32>>,
    /// What this port's firewall turned away, when something on this node
    /// is filtering it. `None` is "nothing is judging this port", which is
    /// not the same as "nothing was dropped".
    dropped: Option<crate::nftfilter::Dropped>,
    /// `Some` on the local datapath: whether frames between two guests on one
    /// bridge are judged here. `None` where a fabric judges instead.
    same_segment: Option<bool>,
    /// `Some` when the local datapath refused this port a segment, or would
    /// have, because of its range.
    range_in_use: Option<&'a crate::localnet::InUse>,
    /// `Some` when this port gets none, whatever its guest is.
    no_wire: Option<NoWire>,
    /// Whether the port carries any security-group rule at all.
    has_rules: bool,
    /// The network's declared MTU, or 0 when unknown.
    network_mtu: u32,
    /// The interface this node's default route leaves through and its MTU,
    /// when this node is the guest's first hop.
    uplink: Option<&'a (String, u32)>,
}

/// Why the rest of what a guest needs has to wait.
enum Undone {
    /// For something that was begun and ends by itself.
    Waits(String),
    /// Nothing but the filter of this port, which nobody has confirmed.
    Unfiltered(String, Closed),
    Failed(String),
}

impl From<String> for Undone {
    fn from(why: String) -> Self {
        Self::Failed(why)
    }
}

impl From<crate::host::HostError> for Undone {
    fn from(error: crate::host::HostError) -> Self {
        match error {
            HostError::Waiting(what) => Self::Waits(what),
            error => Self::Failed(error.to_string()),
        }
    }
}

/// Whether a guest gets this from its node. One that names something of another
/// project is given nothing. What it has is still taken down when it is asked for.
fn may_be_given(action: &Action, instance: &Instance) -> Result<(), String> {
    let is_given = matches!(
        action,
        Action::PullImage { .. }
            | Action::CreateDisk { .. }
            | Action::ProgramPort { .. }
            | Action::StartVm { .. }
            | Action::RestartCrashedVm { .. }
    );
    match stranger_in(instance).filter(|_| is_given) {
        Some(stranger) => Err(stranger.to_string()),
        None => Ok(()),
    }
}

fn is_release(action: &Action) -> bool {
    matches!(action, Action::ReleaseFinalizer { .. })
}

/// The finalizer this node holds, exposed so a controller and the agent name
/// the same string.
pub const RELEASE_FINALIZER: &str = NODE_RELEASE_FINALIZER;

impl Agent {
    /// Bring an image onto this machine, from where its record says it is.
    async fn fetch(&self, image: &str, digest: &str, url: &str) -> crate::host::Result<()> {
        // The record as it is now, because this pass may have read it a while ago.
        let images = self.cell.images().await?;
        if images.leaves_out(image) {
            return Err(crate::host::HostError::failed(format!(
                "{image} cannot be read at the moment, and is fetched once it can be"
            )));
        }
        let record = images.iter().find(|i| i.meta.name.to_string() == image);
        let record = record.ok_or_else(|| {
            crate::host::HostError::failed(format!("{image} is not in the cell any more"))
        })?;
        // Asked for only when it matters, so an image from the network does not
        // wait for a list it has no use for.
        let local_roots: Vec<std::path::PathBuf> = if url.starts_with("file://") {
            self.cell
                .backup_targets()
                .await?
                .into_iter()
                .map(|target| target.spec.path.into())
                .collect()
        } else {
            Vec::new()
        };
        let source =
            crate::image_fetch::ImageSource::of(record, &local_roots, &self.config.fetching)
                .filter(|_| record.spec.digest == digest && record.spec.source_url == url)
                .ok_or_else(|| {
                    crate::host::HostError::failed(crate::image_fetch::not_verified(record))
                })?;
        self.vmm.pull_image(image, digest, source).await
    }

    /// Whether this node may **use** `image` at all: its signature, if it has
    /// one, verifies under this node's keys; and if the node was told to insist
    /// on signatures, it has one. The sentence names what stopped it, because
    /// "the image never arrived" is how this would otherwise read.
    ///
    /// Asked before a fetch *and* before a disk is made from one, which is not
    /// the same question twice. It used to be asked only where the bytes were
    /// fetched, and `PullImage` is emitted only when the bytes are **absent**
    /// — so every image already in a node's cache went on booting after
    /// `--require-signed-images` was turned on, including through new unsigned
    /// image objects any tenant could register on a cached digest. The
    /// contract says the node "judges again before it fetches"; that was true
    /// and it was not the whole rule.
    fn image_may_be_used(
        &self,
        name: &str,
        image: &velstra_cloud_model::resources::ImageSpec,
    ) -> Result<(), String> {
        use velstra_cloud_model::images::{SignatureVerdict, judge_signature};
        match judge_signature(
            &image.digest,
            image.signature.as_deref(),
            &self.config.image_signing_keys,
        ) {
            SignatureVerdict::Verified { .. } => Ok(()),
            SignatureVerdict::Unsigned if self.config.require_signed_images => Err(format!(
                "{name} carries no signature and this node fetches signed images only \
                 (--require-signed-images)"
            )),
            SignatureVerdict::Unsigned => Ok(()),
            SignatureVerdict::Refused(why) if self.config.image_signing_keys.is_empty() => {
                Err(format!(
                    "{name} carries a signature and this node has no key to check it under \
                     (--image-signing-key); refusing to fetch what it cannot judge: {why}"
                ))
            }
            SignatureVerdict::Refused(why) => Err(format!("{name} is not fetched: {why}")),
        }
    }
}
