//! The node as the guest's first hop.
//!
//! [`crate::datapath`] gives a guest a wire and says so plainly: it creates the
//! tap, brings it up, and connects it to **nothing**. That is the right shape
//! for a cell with a fabric, where the far end of every wire is the fabric's
//! business. It is a dead end for a cell without one, and the dead end is worse
//! than it looks, because it is silent:
//!
//! * The guest DHCPs, is answered with an address and the subnet's gateway, and
//!   the gateway is held by nobody.
//! * The guest's cloud-init reaches for `169.254.169.254`, which lives on this
//!   node, over a link with no route to it. It times out, finds no datasource,
//!   and writes no user, no SSH key and no network configuration. The guest
//!   boots to a login prompt that no key opens.
//!
//! Both were true of every guest this platform started on a node with no
//! fabric — the guest ran, reported `Running`, and could not be reached or
//! logged into by anybody. Nothing failed; there was simply nothing on the other
//! side of the wire.
//!
//! This module is the other side of the wire. Per subnet with a guest on this
//! node: a bridge, the subnet's **gateway address on it**, every tap enslaved,
//! forwarding on, and one NAT rule so the segment reaches whatever the node
//! reaches. Which is to say: what libvirt's default network and every home
//! hypervisor do, expressed as a function of the objects.
//!
//! ## Why it is opt-in
//!
//! Masquerading a tenant's frames out of a node's uplink is a policy, not a
//! detail, and a datacentre that runs a fabric has already decided otherwise. So
//! the node is a first hop only when it was told to be one
//! (`--local-network` / `VELSTRA_LOCAL_NETWORK=1`), which `quickstart` sets and
//! a node joining somebody else's cell does not. With it off, nothing here runs
//! and the behaviour is exactly the dead-end wire above — deliberately, and
//! documented, rather than by omission.
//!
//! ## It remembers nothing
//!
//! Every pass computes the whole picture from the objects and applies it: the
//! bridges are derived from subnet names, the addresses from the subnets, the
//! NAT table is **deleted and rewritten** rather than added to. An agent that
//! crashed mid-change and an agent that has never run reach the same machine,
//! which is the only recovery model this crate has.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

use velstra_cloud_model::network::Cidr;

use crate::{
    host::{HostError, Result},
    hostguard::On,
    keeping::Kept,
    nftfilter::{Choosing, Guarded},
};

mod around;
mod held;

use around::overlapped;
pub use around::{
    InUse, Itself, NODE_NETWORKS_UNKNOWN, RANGE_IN_USE, RANGE_ON_NODE, RANGE_RESERVED, With,
    as_reported,
};
use held::{Before, Wiring, as_it_works};

/// The kernel's limit on an interface name, minus the terminator.
const IFNAMSIZ: usize = 15;

/// The nftables table this module owns, whole. Named so a person reading `nft
/// list ruleset` on a node knows who wrote it and what deleting it would undo.
const TABLE: &str = "velstra-localnet";

/// One of our bridges as the machine has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bridge {
    pub name: String,
    /// As `10.19.136.1/24` or `fd00:1::1/64`. The gateway is the only address
    /// this platform puts on a bridge, so anything else here is something to
    /// remove.
    pub addresses: Vec<String>,
    /// The interfaces enslaved to it — the guests' taps.
    ///
    /// Read for one reason: `removals` promises not to delete a bridge that
    /// still has something on it, and until this field existed it could not
    /// tell. The promise was in prose and the code deleted unconditionally.
    pub members: Vec<String>,
}

/// One segment with a guest on this node: where it is, and who is on it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Segment {
    /// The subnet's resource name. Identity, and the bridge's alias.
    pub subnet: String,
    /// The address this node holds on the segment — the gateway the guests were
    /// handed. Held here or held by nobody.
    ///
    /// Either family. A v6 subnet used to be dropped on the floor here — the
    /// gateway would not parse as a `Ipv4Addr`, the loop `continue`d, and the
    /// segment was never built: no bridge, no gateway, no taps enslaved, and
    /// nothing anywhere saying so. The model, the allocator and the guest's own
    /// netplan have all handled v6 for as long as they have existed; this was
    /// the one place that quietly did not.
    pub gateway: IpAddr,
    /// How much of the world is on the link, from the subnet's CIDR.
    pub prefix_len: u8,
    /// The range, for the one NAT rule.
    pub network: String,
    /// The taps on this node carrying ports on this segment, in port order.
    pub taps: Vec<String>,
    /// Load-balancer addresses this node answers on for this segment.
    ///
    /// Held as host routes on the bridge — `/32`, or `/128` for v6 — because a
    /// VIP belongs to no broadcast domain: it is an address this machine
    /// answers for, not one it hands out. Without them on the bridge the
    /// listener has nothing to bind and the packets never arrive.
    pub vips: Vec<IpAddr>,
    /// Routed public addresses held by guests on this segment.
    ///
    /// A routed address lives *in* the guest — it configures it, and defaults
    /// out through a next hop that is in no subnet. For that to work on this
    /// datapath the node has to answer for the next hop on the bridge and hold
    /// a host route back in for the address, or the guest has an address and
    /// no way to send from it and the world has no way to reach it. Nothing
    /// on this datapath did either: the address appeared in the guest's
    /// netplan and pointed its default route at a next hop nobody answered.
    pub public: Vec<IpAddr>,
}

/// The next hop a guest with a routed public address defaults through, held
/// on every bridge that carries such a guest so the host answers ARP for it.
/// The same constant the metadata service renders — see
/// [`velstra_cloud_model::public`].
const NEXT_HOP_V4: &str = "169.254.1.1/32";

/// One change to the machine: a command and its arguments.
///
/// The plan is a value so that what this module would do is testable without
/// being root and without a machine to do it to — which is the only way the
/// interesting part (that it is the same plan twice, that a segment with no
/// gateway is left alone) gets exercised at all.
pub type Step = Vec<String>;

pub struct LocalNet {
    prefix: String,
    ip: String,
    nft: String,
    /// Where the kernel's network settings are written.
    settings: std::path::PathBuf,
    /// Which bridges have somebody advertising a route on them, and the handle
    /// to stop each.
    ///
    /// One task per segment, started when the segment first appears and left
    /// running: an advertiser is cheap and the alternative — starting one per
    /// pass — is a guest hearing a hundred routers claim the same link. What
    /// the set alone never said was when one *stops*. It never did: the task
    /// outlived its bridge, sending into a deleted device for ever, and — the
    /// sharp half — because the name stayed in the set, a subnet that came
    /// **back** started no new advertiser. The old socket held the old
    /// ifindex; the new bridge had a new one; a re-created v6 segment got no
    /// router advertisements at all, and a v6-only guest booted with no
    /// address and nothing saying why.
    ///
    /// Reconciled every pass now: gone or changed means stopped — with a
    /// lifetime-zero withdrawal, which is the message the module doc promised
    /// and nothing sent — and absent means started.
    advertising: std::sync::Mutex<std::collections::BTreeMap<String, Advertiser>>,
    /// The filter table as last written **and as the kernel then held it**.
    ///
    /// Every other ruleset here is rewritten whole on every pass, on purpose:
    /// a table assembled by adding and removing rules is one whose state
    /// depends on every pass that came before. The filter table is the
    /// exception, and for one reason — **it counts**. `add`/`delete`/rebuild
    /// re-creates the table, which sets every counter back to zero, so a
    /// firewall rewritten every few seconds reports that it has never dropped
    /// anything. Found on a live cell, where the drops were real and the
    /// number stayed at nought.
    ///
    /// Keyed on the kernel's own account, not on the text alone. Comparing
    /// only what was written made the cache blind to the one thing it exists
    /// beside: a table that is *gone* — a `flush ruleset`, an operator's hand
    /// — read as "unchanged" for ever, and the firewall was never written
    /// again. Now the skip needs two things: the intent is unchanged, *and*
    /// the kernel's current account of the table equals the account taken
    /// when it was written (handles and counters removed, because those two
    /// change without anybody having written). Where no account can be taken
    /// at all it falls back to the intent-only comparison — the conservative
    /// direction for the counters, and what a machine whose `nft` has no
    /// `-j` gets.
    filter_in_force: std::sync::Mutex<Option<InForce>>,
    /// The same, for the bridge-family half of the filter.
    bridge_filter_in_force: std::sync::Mutex<Option<InForce>>,
    /// The same, for the anti-spoofing table. Its counters answer "how often
    /// did this guest claim somebody else's address", which a rewrite erases.
    antispoof_in_force: std::sync::Mutex<Option<InForce>>,
    /// What the three tables above were last written from, or `None` when the last
    /// attempt failed: then nobody can say what is in force.
    written: std::sync::Mutex<Option<Written>>,
    /// Whether this node can judge a frame between two guests on one bridge.
    ///
    /// True only once `nf_conntrack_bridge` has been verified present — see
    /// [`LocalNet::verify_same_segment_filtering`]. Until then a port with rules
    /// exchanges nothing with its neighbours, because without that module an
    /// answer on the bridge cannot be told from a question. The port says so.
    same_segment: std::sync::atomic::AtomicBool,
    /// What the last attempt to set up the segments left undone.
    wiring: std::sync::Mutex<Wiring>,
    /// Why the last attempt to make this node the first hop failed, if it did.
    trouble: std::sync::Mutex<Option<Trouble>>,
    modprobe: String,
    /// Where the kernel says which modules it has.
    modules: std::path::PathBuf,
    /// Where [`Recorded`] is kept, next to nothing that outlives a reboot: the
    /// kernel's tables do not either.
    record: Option<std::path::PathBuf>,
    /// `None` until something has been put in force by an agent that records
    /// it, which on a node being upgraded is not the case for what is there.
    recorded: std::sync::Mutex<Option<Recorded>>,
}

/// The segments whose balancer addresses are not all known: those of a load
/// balancer nobody could read. None is taken off such a bridge, because it
/// could be that one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Unsure {
    #[default]
    None,
    /// These subnets.
    On(BTreeSet<String>),
    Everywhere,
}

/// What this node last put in force: every port's rules, and the segments the
/// ports are on.
///
/// Kept because a port that cannot be judged keeps what it had, and each table
/// is written whole: to leave one port's rules alone is to write them again.
/// And kept in a file, because the agent that has to do it may not be the one
/// that wrote them.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Recorded {
    pub guarded: Vec<Guarded>,
    pub segments: Vec<Segment>,
}

impl Recorded {
    pub fn guarded(&self, port: &str) -> Option<&Guarded> {
        self.guarded.iter().find(|g| g.port == port)
    }

    /// The segments these ports are on, with nothing else on them: no balancer,
    /// and of the public addresses only the ones the ports hold.
    pub fn segments_of(&self, held: &[Guarded]) -> Vec<Segment> {
        self.segments
            .iter()
            .filter_map(|segment| {
                let on: Vec<_> = held
                    .iter()
                    .filter(|g| segment.taps.contains(&g.tap))
                    .collect();
                (!on.is_empty()).then(|| Segment {
                    taps: on.iter().map(|g| g.tap.clone()).collect(),
                    vips: Vec::new(),
                    public: segment
                        .public
                        .iter()
                        .filter(|a| on.iter().any(|g| g.addresses.contains(&a.to_string())))
                        .copied()
                        .collect(),
                    ..segment.clone()
                })
            })
            .collect()
    }
}

/// Why this node is not the first hop its guests need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Trouble {
    NotInForce(String),
    /// Everything is in force, except that some ports are shut: `nft` refused their
    /// rules, or they could not be put on their segment.
    PortsShut(String),
    /// Everything is in force, and some segments could not be set up again. They
    /// work as they did before.
    SegmentsHeld(String),
}

impl Trouble {
    pub fn why(&self) -> &str {
        match self {
            Self::NotInForce(why) | Self::PortsShut(why) | Self::SegmentsHeld(why) => why,
        }
    }
}

/// One running router advertiser, and how to stop it.
struct Advertiser {
    stop: tokio::sync::watch::Sender<bool>,
    gateway: std::net::Ipv6Addr,
    prefix_len: u8,
}

/// What was written, and the kernel's own account of it straight afterwards.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InForce {
    wanted: String,
    /// `None` when no account could be taken — an `nft` without `-j`, or the
    /// write happened through something a test substituted for it.
    kernel: Option<String>,
}

/// The ports the firewall was last written for.
#[derive(Clone, Debug)]
struct Written {
    /// All of it as one text, as it was asked for.
    wanted: String,
    /// Every port it judges, as asked for.
    guarded: Vec<Guarded>,
    /// The ports that are shut instead, because `nft` refused their part, with
    /// what it said.
    refused: BTreeMap<String, String>,
    /// The ports that are closed because their wire leads nowhere. See
    /// [`Wiring::closed`].
    unwired: BTreeMap<String, String>,
}

impl Written {
    /// Whether every port got what was asked for, or which ones did not.
    fn complete(&self) -> Result<()> {
        let ports = self.refused.iter().chain(&self.unwired);
        let ports: Vec<String> = ports.map(|(port, why)| format!("{port}: {why}")).collect();
        match ports.is_empty() {
            true => Ok(()),
            false => Err(HostError::failed(format!("shut: {}", ports.join("; ")))),
        }
    }

    /// The taps of the ports that got what was asked for.
    fn open(&self) -> BTreeSet<String> {
        let ports = self.guarded.iter();
        ports
            .filter(|g| !g.closed && self.shut(&g.port).is_none())
            .map(|g| g.tap.clone())
            .collect()
    }

    /// Why this port is shut, if it is.
    fn shut(&self, port: &str) -> Option<&String> {
        self.unwired.get(port).or_else(|| self.refused.get(port))
    }
}

/// One of the tables that judge a guest's frames, and what it is to say.
struct Table<'a> {
    in_force: &'a std::sync::Mutex<Option<InForce>>,
    family: &'static str,
    name: &'static str,
    text: String,
    /// Which bridge each tap is on, for what a guest chose there.
    bridges: BTreeMap<String, String>,
}

/// The file is there whole, or it is the one that was there before.
fn write_whole(file: &std::path::Path, recorded: &Recorded) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if let Some(dir) = file.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
    }
    let beside = file.with_extension("new");
    std::fs::write(&beside, serde_json::to_vec(recorded)?)?;
    std::fs::rename(&beside, file)
}

/// Whether `wanted` is already what the kernel holds.
///
/// Pure, so the decision that used to be one `==` and is now the whole point
/// can be tested without a machine: an unchanged intent with a recorded
/// account and no current one (the table is gone) is **not** in force.
fn already_in_force(wanted: &str, recorded: Option<&InForce>, current: Option<&str>) -> bool {
    let Some(recorded) = recorded else {
        return false;
    };
    if recorded.wanted != wanted {
        return false;
    }
    match (&recorded.kernel, current) {
        // Both accounts exist: the table has to still be the table we wrote.
        (Some(then), Some(now)) => then == now,
        // No account either time: fall back to the intent alone.
        (None, None) => true,
        // One account and not the other: something changed about what can
        // be seen, and the safe answer is to write.
        _ => false,
    }
}

/// An `nft -j list table` answer with everything that changes by itself
/// removed: every `handle`, every counter's packets and bytes, and what a set
/// notes by itself.
fn settled(value: &mut serde_json::Value) {
    let fills_itself = |set: &serde_json::Map<String, serde_json::Value>| {
        let flags = set.get("flags").and_then(|f| f.as_array());
        flags.is_some_and(|flags| flags.iter().any(|f| f == "dynamic"))
    };
    match value {
        serde_json::Value::Object(map) => {
            map.remove("handle");
            if fills_itself(map) {
                map.remove("elem");
            }
            if let Some(counter) = map.get_mut("counter").and_then(|c| c.as_object_mut()) {
                counter.insert("packets".into(), serde_json::json!(0));
                counter.insert("bytes".into(), serde_json::json!(0));
            }
            for v in map.values_mut() {
                settled(v);
            }
        }
        serde_json::Value::Array(items) => {
            for v in items {
                settled(v);
            }
        }
        _ => {}
    }
}

fn without_what_changes(mut listing: serde_json::Value) -> String {
    settled(&mut listing);
    listing.to_string()
}

impl LocalNet {
    pub fn new(prefix: &str) -> Self {
        Self {
            prefix: prefix.to_string(),
            ip: "ip".to_string(),
            nft: "nft".to_string(),
            settings: "/proc/sys/net".into(),
            modprobe: "modprobe".to_string(),
            modules: "/sys/module".into(),
            trouble: std::sync::Mutex::new(None),
            advertising: std::sync::Mutex::new(std::collections::BTreeMap::new()),
            filter_in_force: std::sync::Mutex::new(None),
            bridge_filter_in_force: std::sync::Mutex::new(None),
            antispoof_in_force: std::sync::Mutex::new(None),
            written: std::sync::Mutex::new(None),
            wiring: std::sync::Mutex::new(Wiring::default()),
            same_segment: std::sync::atomic::AtomicBool::new(false),
            record: None,
            recorded: std::sync::Mutex::new(None),
        }
    }

    /// Keep what is put in force in `file`, and begin with what an earlier
    /// agent left there.
    pub fn recording_in(self, file: std::path::PathBuf) -> Self {
        let found = match std::fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .inspect_err(|error| {
                    tracing::warn!(%error, file = %file.display(), "what is in force was not recorded in a way this agent reads");
                })
                .ok(),
            Err(_) => None,
        };
        Self {
            record: Some(file),
            recorded: std::sync::Mutex::new(found),
            ..self
        }
    }

    /// What was last put in force on this machine, by this agent or the one
    /// before it. `None` when nobody can say.
    pub fn recorded(&self) -> Option<Recorded> {
        self.recorded
            .lock()
            .expect("the record is never poisoned")
            .clone()
    }

    /// Note what is about to be put in force. Before it is, so that a table
    /// never holds something for a port that the record does not know.
    ///
    /// A closed port is left out: it has no rules to keep.
    fn note(&self, segments: &[Segment], guarded: &[Guarded]) {
        let now = Recorded {
            guarded: guarded.iter().filter(|g| !g.closed).cloned().collect(),
            segments: segments.to_vec(),
        };
        let mut recorded = self.recorded.lock().expect("the record is never poisoned");
        if recorded.as_ref() == Some(&now) {
            return;
        }
        if let Some(file) = &self.record
            && let Err(error) = write_whole(file, &now)
        {
            // Without one the next agent leaves everything as it is while a
            // port cannot be judged. With an old one it would put old rules
            // back.
            tracing::warn!(%error, file = %file.display(), "could not record what is in force on this node");
            let _ = std::fs::remove_file(file);
        }
        *recorded = Some(now);
    }

    /// The same, on a machine that is not one: `ip`, `nft` and the kernel's
    /// settings are files in `dir`. For a test of what an agent does to a
    /// firewall, which needs a firewall it may be done to.
    pub fn in_dir(prefix: &str, dir: &std::path::Path) -> Self {
        let tool = |name: &str| dir.join(name).display().to_string();
        Self {
            ip: tool("ip"),
            nft: tool("nft"),
            settings: dir.join("settings"),
            modprobe: tool("modprobe"),
            modules: dir.join("modules"),
            ..Self::new(prefix).recording_in(dir.join("in-force.json"))
        }
    }

    /// Whether frames between two guests on one bridge are judged here.
    pub fn filters_same_segment(&self) -> bool {
        self.same_segment.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Load and verify what the bridge-family filter depends on.
    ///
    /// `nf_conntrack_bridge` is what makes `ct state` mean anything on a
    /// bridged frame. Without it the established/related accept never
    /// matches, and the bridge filter shuts every port that has rules. Verified by
    /// asking the kernel whether the module is present, **not** by a probe
    /// ruleset: `nft -c` accepts `ct state` in the bridge family whether or
    /// not the module is loaded (checked on a real Debian 13), so a probe
    /// would say yes about a machine that would drop every reply.
    ///
    /// Best effort on the `modprobe`: a machine without it still gets the honest
    /// answer from `/sys/module`.
    pub async fn verify_same_segment_filtering(&self) -> bool {
        const MODULE: &str = "nf_conntrack_bridge";
        let asked = tokio::process::Command::new(&self.modprobe)
            .arg(MODULE)
            .output()
            .await;
        // It also says yes to one that is built in, which has no directory.
        let loaded = asked.is_ok_and(|asked| asked.status.success());
        let present = loaded || tokio::fs::metadata(self.modules.join(MODULE)).await.is_ok();
        self.same_segment
            .store(present, std::sync::atomic::Ordering::Relaxed);
        present
    }

    /// The bridge carrying `subnet`.
    ///
    /// Derived, not allocated, for the same reason tap names are: the same
    /// subnet is the same bridge on every pass, with nothing written down and
    /// nothing to reconcile after a crash. The digest is what keeps two subnets
    /// whose names agree for the first several characters off one another's
    /// segment.
    pub fn bridge_for(&self, subnet: &str) -> String {
        let leaf = subnet.rsplit('/').next().unwrap_or(subnet);
        let digest = <sha2::Sha256 as sha2::Digest>::digest(subnet.as_bytes());
        let tail = format!("{:02x}{:02x}", digest[0], digest[1]);
        let room = IFNAMSIZ.saturating_sub(self.prefix.len() + tail.len());
        let head: String = leaf
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(room)
            .collect();
        format!("{}{head}{tail}", self.prefix)
    }

    /// What this node would have to become for `segments` to be reachable.
    ///
    /// Pure, and every step idempotent on its own: `addr replace` rather than
    /// `add`, `set master` unconditionally (setting the master a tap already has
    /// is a no-op), and a bridge whose creation is allowed to fail because it is
    /// already there.
    pub fn plan(&self, segments: &[Segment]) -> Vec<Step> {
        let mut steps: Vec<Step> = Vec::new();
        for segment in segments {
            let bridge = self.bridge_for(&segment.subnet);
            // With an address of its own. Without one it has the lowest of its ports'
            // and changes it when a guest joins or leaves, and the others do not find
            // their gateway until they have asked for it anew.
            let mac = velstra_cloud_model::network::mac_for(&segment.subnet);
            steps.push(step([
                "link", "add", "name", &bridge, "address", &mac, "type", "bridge",
            ]));
            // A bridge that learns is a bridge that waits: STP would hold every
            // new tap down for the better part of a minute, which a guest's DHCP
            // client reads as a link with nothing on it.
            steps.push(step([
                "link",
                "set",
                &bridge,
                "type",
                "bridge",
                "stp_state",
                "0",
            ]));
            steps.push(step(["link", "set", &bridge, "alias", &segment.subnet]));
            steps.push(step(["link", "set", &bridge, "up"]));
            steps.push(step([
                "addr",
                "replace",
                &gateway_of(segment),
                "dev",
                &bridge,
            ]));
            for vip in &segment.vips {
                // A host route: the address is answered for, not handed out.
                let width = if vip.is_ipv4() { 32 } else { 128 };
                steps.push(step([
                    "addr",
                    "replace",
                    &format!("{vip}/{width}"),
                    "dev",
                    &bridge,
                ]));
            }
            if segment.public.iter().any(|a| a.is_ipv4()) {
                // The next hop, answered for here. `/32` on the bridge is what
                // makes the host reply to the guest's ARP for it; the address
                // is in no subnet, which is exactly what lets it be right on
                // whichever bridge the guest is behind.
                steps.push(step(["addr", "replace", NEXT_HOP_V4, "dev", &bridge]));
            }
            for public in &segment.public {
                // The way back in. The guest holds the address; the kernel
                // needs to know which bridge to put a packet for it on.
                let width = if public.is_ipv4() { 32 } else { 128 };
                steps.push(step([
                    "route",
                    "replace",
                    &format!("{public}/{width}"),
                    "dev",
                    &bridge,
                ]));
            }
            for tap in &segment.taps {
                steps.push(step(["link", "set", tap, "master", &bridge]));
            }
        }
        steps
    }

    /// Set up one segment. What comes back are the taps that `ip` did not put on it,
    /// or why there is no segment to put them on: a step it refuses ends it before
    /// that.
    async fn build(
        &self,
        segment: &Segment,
    ) -> std::result::Result<BTreeMap<String, String>, String> {
        let mut steps = self.plan(std::slice::from_ref(segment));
        // The last ones, one for each tap.
        let taps = steps.split_off(steps.len() - segment.taps.len());
        for step in steps {
            // Creating a bridge that exists is the expected case on every pass
            // after the first, and it is the one failure that means the machine
            // is already how we want it.
            let may_exist = step.starts_with(&["link".into(), "add".into()]);
            match self.asked(&step).await {
                Err(why) if !(may_exist && why.contains("exists")) => return Err(why),
                _ => {}
            }
        }
        let mut left = BTreeMap::new();
        for (tap, step) in segment.taps.iter().zip(taps) {
            if let Err(why) = self.asked(&step).await {
                left.insert(tap.clone(), why);
            }
        }
        Ok(left)
    }

    /// Set up one segment, or go on with it as it works. What comes back is the
    /// segment as it is in force, if it leads anywhere.
    ///
    /// `works` is `None` when it does not, and an error when nobody could say. Then a
    /// port that had its rules `before` keeps them, because to close it would be to cut
    /// off a guest on a guess, and one that had none is closed.
    async fn set_up(
        &self,
        segment: &Segment,
        works: Result<Option<&Segment>>,
        before: &Before,
        wiring: &mut Wiring,
    ) -> Result<Option<Segment>> {
        let (built, works) = match no_hosts_addresses(segment) {
            Some(why) => (Err(why), Ok(None)),
            None => (self.build(segment).await, works),
        };
        let complete = built.as_ref().is_ok_and(BTreeMap::is_empty);
        let (works, unknown) = match works {
            Ok(works) => (works, None),
            Err(_) if complete => (None, None),
            Err(why) => (None, Some(why)),
        };
        let on_it = |tap: &String| match unknown {
            None => works.is_some_and(|w| w.taps.contains(tap)),
            Some(_) => before.open.contains(tap),
        };
        let (in_force, left) = match built {
            Ok(left) => {
                if let Some(before) = works
                    && before.gateway != segment.gateway
                {
                    self.leave_gateway(before, segment).await;
                }
                (Some(segment), left)
            }
            Err(why) => {
                let taps = segment.taps.iter();
                (works, taps.map(|tap| (tap.clone(), why.clone())).collect())
            }
        };
        let subnet = &segment.subnet;
        for (tap, why) in left {
            if !on_it(&tap) {
                let why = format!("{subnet} cannot be set up here: {why}");
                wiring.closed.insert(tap, why);
            } else if unknown.is_none() {
                wiring.held.insert(subnet.clone(), why);
            }
        }
        if let Some(why) = unknown {
            if let Some(gateway) = before.gateways.get(subnet) {
                wiring.gateways.insert(subnet.clone(), *gateway);
            }
            return Err(why);
        }
        if let Some(held) = in_force.filter(|s| s.gateway != segment.gateway) {
            wiring.gateways.insert(subnet.clone(), held.gateway);
        }
        let leads_somewhere = |s: &&Segment| {
            s.taps.is_empty() || s.taps.iter().any(|t| !wiring.closed.contains_key(t))
        };
        Ok(in_force.filter(leads_somewhere).cloned())
    }

    /// Take the gateway a segment had until now off its bridge, which has the new one.
    ///
    /// With the first address of a range the kernel takes the others of that range
    /// away as well, unless it is told not to. So it is told, and the new one is put
    /// there again in case it did not listen.
    async fn leave_gateway(&self, before: &Segment, now: &Segment) {
        let bridge = self.bridge_for(&now.subnet);
        let keep_others = self
            .settings
            .join(format!("ipv4/conf/{bridge}/promote_secondaries"));
        if let Err(error) = tokio::fs::write(&keep_others, b"1\n").await {
            tracing::debug!(%error, file = %keep_others.display(), "could not be written");
        }
        let (old, new) = (gateway_of(before), gateway_of(now));
        for step in [
            ["addr", "del", &old, "dev", &bridge],
            ["addr", "replace", &new, "dev", &bridge],
        ] {
            if let Err(error) = self.ip(&step).await {
                tracing::warn!(%error, subnet = %now.subnet, "could not move a gateway");
            }
        }
    }

    /// The whole NAT table, rewritten.
    ///
    /// `add` before `delete` so the delete cannot fail on a node where the table
    /// was never there — the standard way to say "this table is mine and this is
    /// all of it" in one atomic load. `oifname != <any bridge of ours>` is what
    /// keeps a guest talking to its neighbour on the same segment from being
    /// translated on the way — and a guest reaching a routed public address on
    /// another segment, the one thing allowed across (see
    /// [`crate::nftfilter::Isolation`]): translated, it would arrive from that
    /// segment's own gateway, and the target's security group would judge the
    /// node instead of the guest. It used to exclude only the segment's own
    /// bridge, so a frame to any other tenant's bridge was masqueraded too and
    /// the far side saw its own gateway as the source.
    /// Only the v4 segments are translated, and that is deliberate rather than
    /// unfinished. Masquerading IPv6 is a thing people do and a thing every
    /// v6 document asks them not to: the address space exists so that a host
    /// can be reached, and a private cloud that hides its guests behind one
    /// address has thrown that away. A v6 segment here gets a bridge, a
    /// gateway and forwarding — routed, as v6 is meant to be — and reaches
    /// whatever the node's own routing can reach.
    pub fn ruleset(&self, segments: &[Segment]) -> String {
        let mut out = String::new();
        out.push_str(&format!("add table ip {TABLE}\n"));
        out.push_str(&format!("delete table ip {TABLE}\n"));
        out.push_str(&format!("table ip {TABLE} {{\n"));
        out.push_str(
            "  chain postrouting {\n    type nat hook postrouting priority srcnat; policy accept;\n",
        );
        let ours = self.isolation(segments, &[]).any_bridge();
        for segment in segments.iter().filter(|s| s.gateway.is_ipv4()) {
            let ours = ours
                .clone()
                .unwrap_or_else(|| format!("\"{}\"", self.bridge_for(&segment.subnet)));
            out.push_str(&format!(
                "    ip saddr {} oifname != {ours} masquerade\n",
                segment.network,
            ));
        }
        out.push_str("  }\n}\n");
        out
    }

    /// What keeps this node's segments apart, for the firewall — see
    /// [`crate::nftfilter::Isolation`]. Every bridge this node holds a segment
    /// on, the prefix all of them share, and the routed public addresses its
    /// guests hold: the one thing a guest may reach on another segment.
    pub fn isolation(
        &self,
        segments: &[Segment],
        guarded: &[Guarded],
    ) -> crate::nftfilter::Isolation {
        let mut routed_public: Vec<IpAddr> = segments
            .iter()
            .flat_map(|s| s.public.iter().copied())
            .collect();
        routed_public.sort();
        routed_public.dedup();
        crate::nftfilter::Isolation {
            prefix: self.prefix.clone(),
            bridges: segments
                .iter()
                .map(|s| self.bridge_for(&s.subnet))
                .collect(),
            routed_public,
            choosing: segments
                .iter()
                .filter_map(|s| self.choosing(s, guarded))
                .collect(),
        }
    }

    fn choosing(&self, segment: &Segment, guarded: &[Guarded]) -> Option<Choosing> {
        let range = choosing_in(&segment.network)?;
        let here = guarded.iter().filter(|g| g.range.as_ref() == Some(&range));
        Some(Choosing {
            bridge: self.bridge_for(&segment.subnet),
            known: here
                .flat_map(|g| &g.addresses)
                .filter(|a| a.contains(':'))
                .cloned()
                .collect(),
            range,
        })
    }

    /// What this node currently has of ours: bridge name, its addresses, and
    /// whether anything is on it.
    ///
    /// Only ours — the prefix is what says so — because a plan that removed
    /// interfaces it did not make would be a plan that takes a machine's own
    /// networking away.
    pub async fn observed(&self) -> Vec<Bridge> {
        self.look().await.unwrap_or_default()
    }

    /// The same, or that `ip` did not say.
    async fn look(&self) -> Result<Vec<Bridge>> {
        let unread = |e: serde_json::Error| HostError::failed(format!("reading `ip -j`: {e}"));
        let out = self
            .ip_output(&["-j", "addr", "show", "type", "bridge"])
            .await?;
        let links = self.ip_output(&["-j", "link", "show"]).await?;
        // Who is enslaved to what, in one call. An `ip link show` entry carries
        // `master` when it has one, so the members of every bridge fall out of a
        // single read rather than one per bridge.
        let mut members: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let links: serde_json::Value = serde_json::from_slice(&links).map_err(unread)?;
        for link in links.as_array().map(Vec::as_slice).unwrap_or_default() {
            let (Some(name), Some(master)) = (
                link.get("ifname").and_then(|v| v.as_str()),
                link.get("master").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            members
                .entry(master.to_string())
                .or_default()
                .push(name.to_string());
        }
        let links: serde_json::Value = serde_json::from_slice(&out).map_err(unread)?;
        let bridges = links
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter_map(|link| {
                let name = link.get("ifname")?.as_str()?.to_string();
                if !name.starts_with(&self.prefix) {
                    return None;
                }
                let addresses = addresses_of_value(link);
                let members = members.get(&name).cloned().unwrap_or_default();
                Some(Bridge {
                    name,
                    addresses,
                    members,
                })
            })
            .collect();
        Ok(bridges)
    }

    /// The IPv6 addresses this node's bridges have. The default route of its guests
    /// is one the kernel gave them, and a gateway that is about to be another one is
    /// still theirs.
    async fn own_addresses(&self) -> Vec<String> {
        let args = ["-6", "-j", "addr", "show"];
        let Ok(out) = self.ip_output(&args).await else {
            return Vec::new();
        };
        let links: Vec<serde_json::Value> = serde_json::from_slice(&out).unwrap_or_default();
        let ours = links.iter().filter(|link| {
            let name = link.get("ifname").and_then(|n| n.as_str());
            name.is_some_and(|n| n.starts_with(&self.prefix))
        });
        ours.flat_map(|link| link.get("addr_info").and_then(|a| a.as_array()))
            .flatten()
            .filter_map(|a| Some(a.get("local")?.as_str()?.to_string()))
            .collect()
    }

    /// [`Self::standing`] as the machine is now. While it does not say, every segment
    /// this node last put in force counts as up: one that is taken for a newcomer could
    /// lose its range to something that came later.
    pub async fn standing_now<'a>(
        &self,
        subnets: impl IntoIterator<Item = &'a String>,
    ) -> BTreeSet<String> {
        if let Ok(observed) = self.look().await {
            return self.standing(subnets, &observed);
        }
        let recorded = self.recorded().unwrap_or_default().segments;
        recorded.into_iter().map(|segment| segment.subnet).collect()
    }

    /// The subnets whose bridge is up here with a guest on it: the segments a
    /// newcomer with an overlapping range must not take over. See [`layout`].
    pub fn standing<'a>(
        &self,
        subnets: impl IntoIterator<Item = &'a String>,
        observed: &[Bridge],
    ) -> BTreeSet<String> {
        subnets
            .into_iter()
            .filter(|subnet| {
                let bridge = self.bridge_for(subnet);
                observed
                    .iter()
                    .any(|b| b.name == bridge && !b.members.is_empty())
            })
            .cloned()
            .collect()
    }

    /// What has to go before the plan runs.
    ///
    /// The plan alone is additive — `addr replace` adds and never takes away —
    /// and additive is not convergent. Found on a live cell in the worst
    /// possible shape: a project's network was remade with a different range,
    /// the bridge kept the *old* gateway beside the new one, and the same
    /// `10.19.136.1/24` ended up on two bridges at once. The kernel picks one
    /// route for the range, it picked the bridge with nothing on it, and every
    /// new guest in that project answered `No route to host` while the control
    /// plane reported it Running with an address.
    ///
    /// Two removals, both keyed on the prefix so nothing outside this platform
    /// is ever touched:
    ///
    /// * an address on one of our bridges that is not the gateway that bridge is
    ///   for — the stale-gateway case above;
    /// * a bridge of ours that no segment names — the network was deleted.
    ///
    /// A bridge with something still on it is left alone and said out loud: a
    /// guest whose port the control plane has forgotten is a guest that is still
    /// running, and cutting its wire is the one mistake here that a person
    /// cannot undo from the console.
    pub fn removals(&self, segments: &[Segment], observed: &[Bridge]) -> Vec<Step> {
        let mut steps = Vec::new();
        for bridge in observed {
            // The prefix is checked *here*, where the decision is made, and not
            // only in `observed` where the list is gathered. Two places is not
            // belt and braces: this function is the one that emits `link del`,
            // and a caller handing it a list from somewhere else — a test, a
            // future observer, a refactor — would otherwise take `docker0` off a
            // machine. Its own test proposed exactly that before this line.
            if !bridge.name.starts_with(&self.prefix) {
                continue;
            }
            let wanted = segments
                .iter()
                .find(|s| self.bridge_for(&s.subnet) == bridge.name);
            match wanted {
                Some(segment) => {
                    // The gateway, and every balancer address this node is
                    // answering for. Anything else on one of our bridges is
                    // something a previous shape left behind.
                    let mut keep = vec![gateway_of(segment)];
                    keep.extend(
                        segment
                            .vips
                            .iter()
                            .map(|vip| format!("{vip}/{}", if vip.is_ipv4() { 32 } else { 128 })),
                    );
                    if segment.public.iter().any(|a| a.is_ipv4()) {
                        keep.push(NEXT_HOP_V4.to_string());
                    }
                    // Compared as parsed `(IpAddr, prefix)`, not as strings.
                    // `keep` is built with Rust's `Display` and `bridge.addresses`
                    // with iproute2's; for v4 the two always agree, for v6 they
                    // agree in the ordinary case and are not guaranteed to for
                    // every spelling — and a disagreement here is not cosmetic,
                    // it deletes the gateway it has just added, every pass.
                    let kept: Vec<_> = keep.iter().filter_map(|a| parse_cidr(a)).collect();
                    for address in &bridge.addresses {
                        let mine = parse_cidr(address);
                        if mine.is_none_or(|m| !kept.contains(&m)) {
                            steps.push(step(["addr", "del", address, "dev", &bridge.name]));
                        }
                    }
                }
                // Nothing wants this bridge — but something is still on it.
                // A guest whose port the control plane has forgotten is a guest
                // that is still running, and cutting its wire is the one mistake
                // here a person cannot undo from the console. Said out loud, and
                // left standing; the next pass looks again.
                None if !bridge.members.is_empty() => {
                    tracing::warn!(
                        bridge = %bridge.name,
                        members = %bridge.members.join(", "),
                        "no segment wants this bridge, but it still carries interfaces; \
                         leaving it alone"
                    );
                }
                None => steps.push(step(["link", "del", &bridge.name])),
            }
        }
        steps
    }

    /// [`Self::removals`], less the ones that would be a guess.
    fn sweep(&self, segments: &[Segment], observed: &[Bridge], unsure: &Unsure) -> Vec<Step> {
        let bridges: BTreeSet<String> = match unsure {
            Unsure::None => BTreeSet::new(),
            Unsure::On(subnets) => subnets.iter().map(|s| self.bridge_for(s)).collect(),
            Unsure::Everywhere => observed.iter().map(|b| b.name.clone()).collect(),
        };
        let mut steps = self.removals(segments, observed);
        steps.retain(|step| {
            let is_address = step.first().is_some_and(|word| word == "addr");
            !(is_address && step.last().is_some_and(|bridge| bridges.contains(bridge)))
        });
        steps
    }

    /// Write the firewall, apply the plan, then the ruleset, then turn forwarding
    /// on.
    ///
    /// In that order on purpose: a segment that is forwarded before it exists is
    /// a window in which the node routes for a range it does not hold.
    ///
    /// `guarded` is what each port on this node is allowed — see
    /// [`crate::nftfilter`]. It goes **first**, before a tap is on its bridge,
    /// and nothing that fails after it can keep it from being written. It holds
    /// nothing up either — the guests that are running need their bridges, and
    /// one that is not waits for its rules, see [`LocalNet::enforces`].
    ///
    /// A segment that cannot be set up is closed, and stays the trouble of its own
    /// ports: the others get theirs. One that works already goes on as it is, see
    /// [`held`].
    ///
    /// `unsure` names the segments that may be missing an address this node
    /// answers on for a load balancer.
    pub async fn apply(
        &self,
        segments: &[Segment],
        guarded: &[Guarded],
        unsure: &Unsure,
    ) -> Result<()> {
        self.note(segments, guarded);
        let before = self.before().await;
        let closed = self.wiring().closed.clone();
        let mut filtered = self.filter(segments, guarded).await;
        let wired = self.wire(segments, unsure, &before).await;
        if self.wiring().closed != closed {
            filtered = self.filter(segments, guarded).await;
        }
        // Written all the same, so what is missing are only the ports it names.
        let only_ports = wired.is_ok() && self.written().is_some();
        let held = self.wiring().said_of_held();
        let trouble = match (wired.and(filtered), held) {
            (Ok(()), None) => None,
            (Ok(()), Some(held)) => Some(Trouble::SegmentsHeld(held)),
            (Err(e), _) if !only_ports => Some(Trouble::NotInForce(e.to_string())),
            (Err(e), None) => Some(Trouble::PortsShut(e.to_string())),
            (Err(e), Some(held)) => Some(Trouble::PortsShut(format!("{e}. And {held}"))),
        };
        *self.trouble.lock().expect("never poisoned") = trouble.clone();
        match trouble {
            None => Ok(()),
            Some(trouble) => Err(HostError::failed(trouble.why())),
        }
    }

    /// What is in force at the moment. When this agent did not write it, or cannot say
    /// whether it did, the table is asked. A tap that is closed there stays closed
    /// until its segment is set up.
    async fn before(&self) -> Before {
        let gateways = self.gateways_in_force();
        let written = self.written().as_ref().map(Written::open);
        if let Some(open) = written {
            return Before { open, gateways };
        }
        let table = self.listed("bridge", crate::antispoof::TABLE).await;
        let (open, closed) = crate::antispoof::taps_in(&table.unwrap_or_default());
        let mut wiring = self.wiring();
        for tap in closed {
            let why = || "it is closed until its segment is set up".to_string();
            wiring.closed.entry(tap).or_insert_with(why);
        }
        Before { open, gateways }
    }

    /// The gateways of the subnets that are to have another one and do not yet.
    pub fn gateways_in_force(&self) -> BTreeMap<String, IpAddr> {
        self.wiring().gateways.clone()
    }

    /// Why the last [`LocalNet::apply`] did not work, if it did not.
    pub fn trouble(&self) -> Option<Trouble> {
        self.trouble.lock().expect("never poisoned").clone()
    }

    /// The bridges, the translation and the forwarding.
    async fn wire(&self, segments: &[Segment], unsure: &Unsure, before: &Before) -> Result<()> {
        // Advertisers before removals: a withdrawal has to go out on a device that
        // still exists.
        let bridges: BTreeSet<String> = segments
            .iter()
            .map(|s| self.bridge_for(&s.subnet))
            .collect();
        self.stop_advertising(|device, _| !bridges.contains(device));
        let observed = self.look().await;
        let there = observed.as_deref().unwrap_or_default();
        let works: BTreeMap<&str, Segment> = segments
            .iter()
            .filter_map(|s| {
                let works = as_it_works(s, &self.bridge_for(&s.subnet), there)?;
                Some((s.subnet.as_str(), works))
            })
            .collect();
        // Removals first: a bridge on its way out may be holding the very
        // address the bridge on its way in needs. Not so the gateway of a segment
        // that works: it goes once there is another.
        for step in self.sweep(segments, there, unsure) {
            if works.values().any(|s| self.takes_gateway(&step, s)) {
                continue;
            }
            let args: Vec<&str> = step.iter().map(String::as_str).collect();
            if let Err(e) = self.ip(&args).await {
                // Not fatal. Something that could not be taken away is a stale
                // interface, and a stale interface is better than a pass that
                // stops before it has built the new one.
                tracing::warn!(error = %e, "could not clear a stale piece of the datapath");
            }
        }
        self.leave_routes(segments).await;
        let mut wiring = Wiring::default();
        let mut set_up = Vec::new();
        let mut undecided = None;
        for segment in segments {
            let works = match &observed {
                Ok(_) => Ok(works.get(segment.subnet.as_str())),
                Err(e) => Err(HostError::failed(e)),
            };
            match self.set_up(segment, works, before, &mut wiring).await {
                Ok(in_force) => set_up.extend(in_force),
                Err(e) => undecided = Some(e),
            }
        }
        *self.wiring() = wiring;
        if let Some(e) = undecided {
            return Err(e);
        }
        // Nobody is on a segment that could not be set up: nothing is translated for
        // it, and nothing claims to be its router. The last guest leaving a node takes
        // its NAT rule along as well.
        self.advertise(&set_up);
        self.nft(&self.ruleset(&set_up)).await?;
        if segments.is_empty() {
            return Ok(());
        }
        self.forwarding_on().await
    }

    /// Whether this step takes the gateway of this segment off its bridge.
    fn takes_gateway(&self, step: &Step, segment: &Segment) -> bool {
        let gateway = (segment.gateway, segment.prefix_len);
        let words: Vec<&str> = step.iter().map(String::as_str).collect();
        matches!(words[..], ["addr", "del", address, "dev", bridge]
            if parse_cidr(address) == Some(gateway) && bridge == self.bridge_for(&segment.subnet))
    }

    /// Turn forwarding on, saying which knob refused.
    ///
    /// Written through `/proc` rather than `sysctl(8)`, which is one fewer binary a
    /// node has to have — and the file is the thing `sysctl` writes anyway.
    async fn forwarding_on(&self) -> Result<()> {
        // Both families. The v4 knob alone was enough for as long as this datapath
        // silently dropped every v6 subnet; now that it carries one, a guest on it
        // would have a gateway that answers and forwards nothing.
        let v4 = self.settings.join("ipv4/ip_forward");
        tokio::fs::write(&v4, b"1\n").await.map_err(|e| {
            HostError::failed(format!(
                "writing {}: {e} — this needs CAP_NET_ADMIN",
                v4.display()
            ))
        })?;
        // Best effort: a kernel built without IPv6 has no such file, and refusing
        // to bring a v4 cell up because of that would be the wrong trade.
        let v6 = self.settings.join("ipv6/conf/all/forwarding");
        if let Err(e) = tokio::fs::write(&v6, b"1\n").await {
            tracing::debug!(error = %e, "{} could not be written; v6 segments will not forward", v6.display());
        }
        Ok(())
    }

    /// Say, on each v6 segment this node holds, that this node is the way out.
    ///
    /// **Only v6, and only here.** IPv4 needs none of this: a guest gets its
    /// address and its gateway from DHCP, or from the netplan the metadata
    /// service hands it. IPv6 has no DHCP in this platform and the metadata
    /// service listens on a v4 address — so a guest with no v4 address at all
    /// cannot reach the thing that would tell it what its v6 address is. A
    /// router advertisement is the one mechanism that breaks that circle.
    ///
    /// **Only on this datapath.** An advertisement has to come from the machine
    /// that holds the gateway. Here it is this node. On a cell whose datapath
    /// is the fabric it is not, and this function is not called there — a
    /// router claiming a link it does not route is worse than no router.
    fn advertise(&self, segments: &[Segment]) {
        let wanted: std::collections::BTreeMap<String, (std::net::Ipv6Addr, u8)> = segments
            .iter()
            .filter_map(|s| match s.gateway {
                std::net::IpAddr::V6(gateway) => {
                    Some((self.bridge_for(&s.subnet), (gateway, s.prefix_len)))
                }
                std::net::IpAddr::V4(_) => None,
            })
            .collect();
        // Stop what nothing wants, or wants differently. A changed gateway or
        // prefix under the same bridge name is the same as gone: the running
        // task holds its frame by value.
        self.stop_advertising(|device, a| {
            wanted
                .get(device)
                .is_none_or(|(g, l)| *g != a.gateway || *l != a.prefix_len)
        });
        // Start what is missing.
        let mut running = self.advertising.lock().expect("the map is never poisoned");
        for (device, (gateway, prefix_len)) in wanted {
            if running.contains_key(&device) {
                continue;
            }
            let (stop, rx) = tokio::sync::watch::channel(false);
            running.insert(
                device.clone(),
                Advertiser {
                    stop,
                    gateway,
                    prefix_len,
                },
            );
            tokio::spawn(crate::ra::serve(device, gateway, prefix_len, rx));
        }
    }

    fn stop_advertising(&self, stale: impl Fn(&str, &Advertiser) -> bool) {
        let mut running = self.advertising.lock().expect("the map is never poisoned");
        running.retain(|device, advertiser| {
            let stale = stale(device, advertiser);
            if stale {
                // The receiver may already be gone (the socket failed to bind
                // and the task returned); nothing to withdraw then.
                let _ = advertiser.stop.send(true);
            }
            !stale
        });
    }

    /// Which bridges are being advertised on right now — for a test, since
    /// the observable effect of `advertise` is the map.
    #[cfg(test)]
    fn advertising_on(&self) -> Vec<String> {
        self.advertising
            .lock()
            .expect("the map is never poisoned")
            .keys()
            .cloned()
            .collect()
    }

    /// The same, keeping what it said.
    async fn ip_output(&self, args: &[&str]) -> Result<Vec<u8>> {
        let output = tokio::process::Command::new(&self.ip)
            .args(args)
            .output()
            .await
            .map_err(|e| HostError::failed(format!("running `ip {}`: {e}", args.join(" "))))?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(HostError::failed(format!(
            "`ip {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }

    async fn ip(&self, args: &[&str]) -> Result<()> {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        self.asked(&args).await.map_err(HostError::failed)
    }

    /// Have `ip` do one thing, or say why it did not.
    async fn asked(&self, args: &[String]) -> std::result::Result<(), String> {
        let output = tokio::process::Command::new(&self.ip)
            .args(args)
            .output()
            .await
            .map_err(|e| format!("running `ip {}`: {e}", args.join(" ")))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(format!("`ip {}` failed: {stderr}", args.join(" ")))
    }

    /// Every table that judges a guest's frames, as it is to be: what a guest may
    /// claim to be, then what it may do to a neighbour, then to everybody else.
    ///
    /// `segments` is for the separation between them, which the `inet` table
    /// carries whether or not any port has a rule.
    ///
    /// `routers` are the addresses this node itself has on their links.
    fn tables(
        &self,
        segments: &[Segment],
        guarded: &[Guarded],
        routers: &[String],
    ) -> Vec<Table<'_>> {
        let on = |s: &Segment| {
            let bridge = self.bridge_for(&s.subnet);
            let taps = s.taps.clone().into_iter();
            taps.map(move |tap| (tap, bridge.clone()))
        };
        vec![
            Table {
                in_force: &self.antispoof_in_force,
                family: "bridge",
                name: crate::antispoof::TABLE,
                text: crate::antispoof::ruleset(
                    &bounds(guarded),
                    &taken(segments, guarded, routers),
                ),
                bridges: segments.iter().flat_map(on).collect(),
            },
            Table {
                in_force: &self.bridge_filter_in_force,
                family: "bridge",
                name: crate::nftfilter::BRIDGE_TABLE,
                text: crate::nftfilter::ruleset_bridge(guarded, self.filters_same_segment()),
                bridges: BTreeMap::new(),
            },
            Table {
                in_force: &self.filter_in_force,
                family: "inet",
                name: crate::nftfilter::TABLE,
                text: crate::nftfilter::ruleset(guarded, &self.isolation(segments, guarded)),
                bridges: BTreeMap::new(),
            },
        ]
    }

    /// Put in force what each guest may claim to be and what it may do.
    ///
    /// `nft` takes a table whole or not at all, so one port it cannot read would
    /// leave every port without its rules. Such a port is found and shut, and the
    /// others get theirs. One whose wire leads nowhere is closed altogether.
    ///
    /// See [`LocalNet::filter_in_force`] for why these tables are not rewritten
    /// every pass like the others — and for what "in force" has to mean for that
    /// to be safe.
    async fn filter(&self, segments: &[Segment], guarded: &[Guarded]) -> Result<()> {
        let routers = self.own_addresses().await;
        let wanted = whole(&self.tables(segments, guarded, &routers));
        // Taken out, and put back only when this attempt worked.
        let before = self.written().take();
        // Asked again while a port is shut: what stood in the way may have had
        // nothing to do with its rules.
        let known_good = before.is_some_and(|w| w.wanted == wanted && w.refused.is_empty());
        let refused = match known_good {
            true => BTreeMap::new(),
            false => self.refused(segments, guarded, &routers, &wanted).await?,
        };
        let unwired: BTreeMap<String, String> = {
            let wiring = self.wiring();
            let of = |g: &Guarded| Some((g.port.clone(), wiring.closed.get(&g.tap)?.clone()));
            guarded.iter().filter_map(of).collect()
        };
        let judged: Vec<Guarded> = guarded
            .iter()
            .map(|g| match unwired.contains_key(&g.port) {
                true => Guarded::closed(&g.port, &g.tap),
                false if refused.contains_key(&g.port) => g.shut(),
                false => g.clone(),
            })
            .collect();
        for table in self.tables(segments, &judged, &routers) {
            self.write_once(table).await?;
        }
        let now = Written {
            wanted,
            guarded: guarded.to_vec(),
            refused,
            unwired,
        };
        let complete = now.complete();
        *self.written() = Some(now);
        complete
    }

    fn wiring(&self) -> std::sync::MutexGuard<'_, Wiring> {
        self.wiring.lock().expect("never poisoned")
    }

    fn written(&self) -> std::sync::MutexGuard<'_, Option<Written>> {
        self.written.lock().expect("never poisoned")
    }

    /// The ports whose own part `nft` refuses, when it refuses the whole.
    async fn refused(
        &self,
        segments: &[Segment],
        guarded: &[Guarded],
        routers: &[String],
        wanted: &str,
    ) -> Result<BTreeMap<String, String>> {
        const ONLY_ASKING: &[&str] = &["-c", "-f", "-"];
        let mut refused = BTreeMap::new();
        let Err(why) = self.nft_with(ONLY_ASKING, wanted).await else {
            return Ok(refused);
        };
        for port in guarded {
            let alone = whole(&self.tables(segments, std::slice::from_ref(port), routers));
            if let Err(e) = self.nft_with(ONLY_ASKING, &alone).await {
                refused.insert(port.port.clone(), e.to_string());
            }
        }
        match refused.is_empty() {
            true => Err(why),
            false => Ok(refused),
        }
    }

    /// Whether what is in force for this port is what is asked here, or why not.
    pub fn enforces(&self, port: &Guarded) -> std::result::Result<(), String> {
        const NOT_WRITTEN: &str = "this node could not write its firewall";
        let written = self.written();
        let Some(written) = &*written else {
            return Err(NOT_WRITTEN.to_string());
        };
        match written.shut(&port.port) {
            Some(why) => Err(why.clone()),
            None if written.guarded.contains(port) => Ok(()),
            None => Err(NOT_WRITTEN.to_string()),
        }
    }

    /// Write a table unless the kernel still holds exactly what was written
    /// last time. The one place the three counting tables go through.
    async fn write_once(&self, table: Table<'_>) -> Result<()> {
        let Table {
            in_force: cache,
            family,
            name,
            text: wanted,
            bridges,
        } = table;
        let held = self.listed(family, name).await;
        let current = held.clone().map(without_what_changes);
        {
            let recorded = cache.lock().expect("the cache is never poisoned");
            if already_in_force(&wanted, recorded.as_ref(), current.as_deref()) {
                return Ok(());
            }
        }
        self.write_with_what_was_chosen(name, &wanted, &bridges, held.as_ref())
            .await?;
        // Only after it took: a remembered ruleset that was never applied is
        // the one way this cache could skip a write that mattered. And the
        // kernel's account taken straight after, which is what the next pass
        // compares against.
        let kernel = self.listed(family, name).await.map(without_what_changes);
        *cache.lock().expect("the cache is never poisoned") = Some(InForce { wanted, kernel });
        Ok(())
    }

    /// Write a table, and into it the addresses the guests have chosen as the one it
    /// replaces knows them. In one step, so that there is no moment without them.
    ///
    /// They are not what the table is for: if `nft` does not take them, it is
    /// written without.
    async fn write_with_what_was_chosen(
        &self,
        name: &str,
        wanted: &str,
        bridges: &BTreeMap<String, String>,
        held: Option<&serde_json::Value>,
    ) -> Result<()> {
        let chosen = held
            .filter(|_| name == crate::antispoof::TABLE)
            .map(|held| crate::antispoof::carried_over(held, wanted, bridges))
            .unwrap_or_default();
        if !chosen.is_empty() {
            match self.nft(&format!("{wanted}{chosen}")).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    tracing::warn!(%error, "the addresses guests have chosen could not be taken along");
                }
            }
        }
        self.nft(wanted).await
    }

    /// The table as `nft` holds it. `None` when it cannot be read at all —
    /// including when the table is gone, which is the case this exists for.
    async fn listed(&self, family: &str, table: &str) -> Option<serde_json::Value> {
        let out = tokio::process::Command::new(&self.nft)
            .args(["-j", "list", "table", family, table])
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        serde_json::from_slice(&out.stdout).ok()
    }

    /// The firewall tables as `nft` reports them, counters and all — both
    /// families, folded into one listing so `nftfilter::counters` reads them
    /// as one.
    ///
    /// JSON because the text form is for people: a counter read out of
    /// `nft list ruleset` by regular expression is a reading that breaks the
    /// day somebody changes a word.
    pub async fn filter_counters(&self) -> Result<serde_json::Value> {
        let mut entries: Vec<serde_json::Value> = Vec::new();
        let mut first_error: Option<String> = None;
        let tables = [
            ("inet", crate::nftfilter::TABLE),
            ("bridge", crate::nftfilter::BRIDGE_TABLE),
        ];
        for (family, table) in tables {
            let out = tokio::process::Command::new(&self.nft)
                .args(["-j", "list", "table", family, table])
                .output()
                .await?;
            if !out.status.success() {
                first_error.get_or_insert_with(|| {
                    format!(
                        "nft list table {family} {table}: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    )
                });
                continue;
            }
            let listing: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| {
                std::io::Error::other(format!("nft answered something that is not JSON: {e}"))
            })?;
            if let Some(items) = listing.get("nftables").and_then(|n| n.as_array()) {
                entries.extend(items.iter().cloned());
            }
        }
        if entries.is_empty() {
            if let Some(why) = first_error {
                return Err(std::io::Error::other(why).into());
            }
        }
        Ok(serde_json::json!({ "nftables": entries }))
    }

    async fn nft(&self, ruleset: &str) -> Result<()> {
        self.nft_with(&["-f", "-"], ruleset).await
    }

    async fn nft_with(&self, args: &[&str], ruleset: &str) -> Result<()> {
        run_nft(&self.nft, args, ruleset).await
    }
}

/// Load a table that belongs to no segment.
pub async fn load(ruleset: &str) -> Result<()> {
    run_nft("nft", &["-f", "-"], ruleset).await
}

async fn run_nft(nft: &str, args: &[&str], ruleset: &str) -> Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new(nft)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| {
            HostError::failed(format!(
                "running `nft`: {e} — a node with guests needs nftables to keep them apart from \
                 one another and from the node itself. Install it."
            ))
        })?;
    // The write is not the verdict; `nft`'s exit status is.
    //
    // A failed write used to return here, and the one that happens in
    // practice is `EPIPE`: the child has already gone, which says nothing
    // about whether it did the job. A process that read the ruleset and
    // exited 0 succeeded whatever happened to the last bytes of the pipe,
    // and one that did not is caught by the status and its stderr below —
    // a truncated ruleset is a parse error, not a silent accept. So the
    // error is remembered and only spoken if the status gives it weight.
    let mut wrote = Ok(());
    if let Some(mut stdin) = child.stdin.take() {
        wrote = stdin.write_all(ruleset.as_bytes()).await;
        // Dropped before the wait, so the child sees end-of-input rather
        // than blocking on a pipe this side is still holding open.
        drop(stdin);
    }
    let output = child
        .wait_with_output()
        .await
        .map_err(|e| HostError::failed(format!("waiting for nft: {e}")))?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr).trim().to_string();
    // What it said is the better answer: a child that stops reading at the
    // first thing it does not like breaks the pipe as well.
    if said.is_empty()
        && let Err(e) = wrote
    {
        return Err(HostError::failed(format!(
            "writing the ruleset to nft: {e} — and it exited {}",
            output.status
        )));
    }
    Err(HostError::failed(format!(
        "nft refused the ruleset: {said}"
    )))
}

/// The global addresses on one link, from `ip -j addr show`.
///
/// **Filtered by scope, not by family.** It was `family == "inet"`, which meant
/// `removals` never saw a v6 address at all: a v6 gateway that moved stayed
/// behind on the old bridge for ever, and a deleted balancer's `/128` VIP was
/// never taken back. It cannot simply take *every* v6 address either — the
/// kernel puts an `fe80::/10` link-local on every bridge by itself, and
/// `removals` would delete it on every pass with the kernel putting it straight
/// back. `scope == "global"` keeps the reason the family filter existed and
/// drops the accident. Pure, so it is tested without a machine.
/// `10.0.0.1/24` as `(IpAddr, prefix)`, or `None` for anything that is not one.
/// Two renderings of the same address parse to the same pair, which is why the
/// removal check compares these and not the strings.
fn parse_cidr(text: &str) -> Option<(std::net::IpAddr, u8)> {
    let (addr, prefix) = text.split_once('/')?;
    Some((addr.parse().ok()?, prefix.parse().ok()?))
}

fn addresses_of_value(link: &serde_json::Value) -> Vec<String> {
    link.get("addr_info")
        .and_then(|a| a.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|a| a.get("scope").and_then(|s| s.as_str()) == Some("global"))
        .filter_map(|a| {
            Some(format!(
                "{}/{}",
                a.get("local")?.as_str()?,
                a.get("prefixlen")?.as_u64()?
            ))
        })
        .collect()
}

/// Several tables as one text, which `nft` takes or refuses as one.
fn whole(tables: &[Table<'_>]) -> String {
    tables.iter().map(|t| t.text.as_str()).collect()
}

/// What each guest may claim to be, from the same description of each port
/// the firewall is written from — see [`crate::nftfilter::Guarded::mac`].
fn bounds(guarded: &[Guarded]) -> Vec<crate::antispoof::Bound> {
    guarded
        .iter()
        .map(|g| crate::antispoof::Bound {
            port: g.port.clone(),
            tap: g.tap.clone(),
            addresses: g.addresses.clone(),
            mac: g.mac.clone(),
            foreign: g.foreign,
            // Only a MAC of its own tells what it sends from there.
            range: g.range.clone().filter(|_| g.mac.is_some()),
            closed: g.closed,
        })
        .collect()
}

/// The range in which a guest makes IPv6 addresses for itself, if it does on a
/// segment with this one: only on a `/64`.
pub(crate) fn choosing_in(cidr: &str) -> Option<String> {
    let cidr = Cidr::parse(cidr).ok()?;
    (cidr.address.is_ipv6() && cidr.prefix_len == 64).then(|| cidr.range())
}

/// What no guest may choose as an address of its own: what a port has, what this
/// node answers on, and what a rule of a port on the same segment admits by name,
/// which is how the members of a group on other nodes are known here.
fn taken(segments: &[Segment], guarded: &[Guarded], routers: &[String]) -> Vec<String> {
    let given = guarded.iter().flat_map(|g| g.addresses.iter().cloned());
    let node = segments
        .iter()
        .flat_map(|s| std::iter::once(&s.gateway).chain(&s.vips))
        .map(ToString::to_string);
    let named = guarded.iter().flat_map(|g| {
        let range = g.range.as_deref().and_then(|r| Cidr::parse(r).ok());
        g.allowed.rules.iter().filter_map(move |rule| {
            let remote = Cidr::parse(&rule.remote).ok()?;
            let within = range?.contains(remote.address) && remote.prefix_len > 64;
            within.then(|| remote.range())
        })
    });
    let all: BTreeSet<String> = given
        .chain(node)
        .chain(routers.iter().cloned())
        .chain(named)
        .filter(|a| a.contains(':'))
        .collect();
    all.into_iter().collect()
}

/// What this segment is to have that no node can hold. `ip` refuses only some of
/// these, and takes `127.0.0.1` for any bridge.
fn no_hosts_addresses(segment: &Segment) -> Option<String> {
    let addresses = [segment.gateway].into_iter();
    let addresses = addresses.chain(segment.vips.iter().chain(&segment.public).copied());
    let ranges = velstra_cloud_model::network::Cidr::parse(&segment.network).ok();
    ranges
        .into_iter()
        .chain(addresses.map(velstra_cloud_model::network::Cidr::host))
        .find_map(|range| Some(format!("{range} has {}", range.no_hosts_address()?)))
}

/// The address of the gateway as `ip` takes it.
fn gateway_of(segment: &Segment) -> String {
    format!("{}/{}", segment.gateway, segment.prefix_len)
}

fn step<const N: usize>(args: [&str; N]) -> Step {
    args.iter().map(|a| a.to_string()).collect()
}

/// The segments this node is the first hop for.
///
/// From the **ports** it carries rather than from the guests running on them,
/// and that is the fix for a race, not a refactor. The far end of a wire has to
/// exist before the guest on it boots, and the guest boots in the same pass that
/// makes the wire: a picture derived from running guests cannot include the tap
/// that was created one action ago, so the bridge appeared a pass later — up to
/// a resync interval. A guest that boots in fifteen seconds does its whole
/// cloud-init inside that window, finds no datasource, and comes up with no
/// user and no key. It looked exactly like a metadata bug and was an ordering
/// one.
///
/// One segment per subnet, not one per port: several guests on one segment share
/// a bridge, and giving each its own would put two guests the platform says are
/// neighbours on two links that cannot see each other.
///
/// A port with no tap here, no address, or on a subnet with no gateway
/// contributes **nothing** rather than a partial segment. A subnet whose gateway
/// nobody declared has its first hop somewhere else, and a node that invented one
/// would be answering for a range it was never given.
///
/// Two subnets whose ranges overlap get **one** segment between them — see
/// [`layout`], which is this function plus the ports that were turned away.
pub fn segments(
    ports: &BTreeMap<String, velstra_cloud_model::resources::Port>,
    subnets: &BTreeMap<String, velstra_cloud_model::resources::Subnet>,
    networks: &BTreeMap<String, velstra_cloud_model::resources::NetworkSpec>,
    taps: &BTreeMap<String, String>,
    balancers: &[velstra_cloud_model::loadbalancer::LoadBalancer],
    floating: &[velstra_cloud_model::resources::FloatingIp],
) -> Vec<Segment> {
    layout(
        ports,
        subnets,
        networks,
        taps,
        balancers,
        floating,
        &BTreeSet::new(),
    )
    .segments
}

/// What this node builds, and which ports it turned away.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout {
    pub segments: Vec<Segment>,
    /// By port name.
    pub refused: BTreeMap<String, InUse>,
}

/// The segments this node is the first hop for, and the ports it refuses.
///
/// Every segment is a bridge holding its gateway and a route for its whole
/// range, all in this machine's one routing table. Two tenants who both chose
/// `10.0.0.0/24` would be two bridges claiming one gateway and one route: the
/// kernel picks one, and which guest a packet for `10.0.0.5` reaches — and
/// which guest the metadata service believes is asking — stops being a
/// decision anybody made. Nothing on a cell without a fabric keeps two
/// projects from choosing the same range, and nothing should: on a fabric that
/// is ordinary. So it is refused here, on the one machine where it matters.
///
/// **The segment already here keeps its range**, whatever arrives: an overlap
/// must never be a way for one tenant to take another's network away. Who was
/// here first is read in this order —
///
/// 1. `standing`: a subnet whose bridge is up with a guest on it. The
///    arrival is the one refused, however old its port.
/// 2. A subnet whose port this node has already refused (its `Ready` says
///    [`RANGE_IN_USE`]) stays refused, so a reboot that brings both back
///    with no bridges up does not hand the range to the other one.
/// 3. The oldest port, then its name, so the answer never depends on the
///    order a map happened to be read in.
///
/// The ports of a refused subnet get no segment: their taps are on no bridge,
/// so the guest has no network on this node at all. That is the fail-closed
/// half; the scheduler's [`velstra_cloud_model::reconcile::Footprint`] is the
/// half that keeps a guest from being sent here in the first place.
///
/// **Nothing already up is taken down.** Two overlapping segments that are
/// both standing — a node that carried them before this refusal existed —
/// both stay as they are: cutting either off would be this node changing a
/// tenant's network that was working a moment ago. The ports of the one that
/// would have lost are still reported, as [`InUse::standing`], so the
/// collision is visible and somebody can move one of the guests. Only a new
/// segment is ever refused.
pub fn layout(
    ports: &BTreeMap<String, velstra_cloud_model::resources::Port>,
    subnets: &BTreeMap<String, velstra_cloud_model::resources::Subnet>,
    networks: &BTreeMap<String, velstra_cloud_model::resources::NetworkSpec>,
    taps: &BTreeMap<String, String>,
    balancers: &[velstra_cloud_model::loadbalancer::LoadBalancer],
    // Routed public addresses, so the segment holding the guest gets the next
    // hop and the host route. Empty in a cell that hands out none.
    floating: &[velstra_cloud_model::resources::FloatingIp],
    // Subnets whose bridge is up on this node with a guest on it.
    standing: &BTreeSet<String>,
) -> Layout {
    let here = Here {
        standing,
        held: &[],
        networks: Some(&[]),
        kept: &Kept::default(),
    };
    layout_beside(ports, subnets, networks, taps, balancers, floating, &here)
}

/// What is on this node before a segment is laid out.
#[derive(Clone, Copy)]
pub struct Here<'a> {
    /// Subnets whose bridge is up with a guest on it.
    pub standing: &'a BTreeSet<String>,
    /// Segments of ports nobody can judge now, as [`Recorded::segments_of`] has them.
    pub held: &'a [Segment],
    /// The networks the node is on itself. `None` while nobody can say, and then no
    /// new segment is set up.
    pub networks: Option<&'a [On]>,
    /// What it keeps free of guests beside them.
    pub kept: &'a Kept,
}

/// [`layout`], beside everything that is there already.
///
/// A segment that is held counts as standing. A newcomer whose range overlaps one of
/// them is the one that is refused, whether or not anybody can read who holds it.
///
/// A newcomer on a network of the node, or on something it keeps free, is refused as
/// well, and takes no range away from another newcomer. See [`InUse`].
pub fn layout_beside(
    ports: &BTreeMap<String, velstra_cloud_model::resources::Port>,
    subnets: &BTreeMap<String, velstra_cloud_model::resources::Subnet>,
    networks: &BTreeMap<String, velstra_cloud_model::resources::NetworkSpec>,
    taps: &BTreeMap<String, String>,
    balancers: &[velstra_cloud_model::loadbalancer::LoadBalancer],
    floating: &[velstra_cloud_model::resources::FloatingIp],
    here: &Here<'_>,
) -> Layout {
    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();
    for (name, port) in ports {
        let Some(tap) = taps.get(name) else {
            continue;
        };
        // A network on a host bridge is the machine's own wire. Holding a
        // gateway on it, or translating out of it, would be this platform
        // quietly taking over a network somebody else runs — and the address the
        // guest has did not come from us in the first place.
        if networks
            .get(&port.spec.network)
            .is_some_and(|n| !n.host_bridge.is_empty())
        {
            continue;
        }
        let Some(subnet) = subnets.get(&port.spec.subnet) else {
            continue;
        };
        let Ok(cidr) = velstra_cloud_model::network::Cidr::parse(&subnet.spec.cidr) else {
            continue;
        };
        let Ok(gateway) = subnet.spec.gateway.parse::<IpAddr>() else {
            continue;
        };
        // A gateway outside the range, or of the other family, is a subnet nobody
        // could use, and putting it on a bridge would be this node claiming an
        // address that belongs to neither.
        if !cidr.contains(gateway) {
            continue;
        }
        let candidate = candidates
            .entry(port.spec.subnet.clone())
            .or_insert_with(|| Candidate {
                segment: Segment {
                    subnet: port.spec.subnet.clone(),
                    gateway,
                    prefix_len: cidr.prefix_len,
                    network: format!("{}/{}", cidr.network(), cidr.prefix_len),
                    taps: Vec::new(),
                    vips: Vec::new(),
                    public: Vec::new(),
                },
                cidr,
                ports: Vec::new(),
                standing: here.standing.contains(&port.spec.subnet),
                refused_before: false,
                oldest: (port.meta.created_at, name.clone()),
            });
        if !candidate.segment.taps.iter().any(|t| t == tap) {
            candidate.segment.taps.push(tap.clone());
        }
        candidate.ports.push(name.clone());
        candidate.refused_before |= was_refused(port);
        let age = (port.meta.created_at, name.clone());
        if age < candidate.oldest {
            candidate.oldest = age;
        }
    }
    for segment in here.held {
        stay(&mut candidates, segment);
    }
    let (candidates, on_the_node) = beside_the_node(candidates, here);
    let (mut by_subnet, mut refused) = first_come(candidates);
    refused.extend(on_the_node);
    // The balancer addresses that belong to each segment this node holds. A
    // balancer on a subnet no guest of this node is on is not this node's to
    // answer for — its VIP belongs wherever its members are.
    for balancer in balancers {
        if balancer.meta.deleted_at.is_some() {
            continue;
        }
        let Some(segment) = by_subnet.get_mut(&balancer.spec.subnet) else {
            continue;
        };
        let Some(vip) = balancer
            .spec
            .vip
            .as_ref()
            .and_then(|v| v.parse::<IpAddr>().ok())
        else {
            continue;
        };
        if !segment.vips.contains(&vip) {
            segment.vips.push(vip);
        }
    }
    // Routed public addresses held by a port on one of these segments. Only
    // routed: a translated address is answered for at the edge and the guest
    // must not hold it. Keyed by the port the address names, because that is
    // the guest that holds it and the segment is the port's.
    for fip in floating {
        if fip.meta.deleted_at.is_some()
            || fip.spec.delivery != velstra_cloud_model::public::Delivery::Routed
            || fip.spec.port.is_empty()
        {
            continue;
        }
        let Some(port) = ports.get(&fip.spec.port) else {
            continue;
        };
        let Some(segment) = by_subnet.get_mut(&port.spec.subnet) else {
            continue;
        };
        let Some(address) = fip
            .spec
            .address
            .as_deref()
            .and_then(|a| a.parse::<IpAddr>().ok())
        else {
            continue;
        };
        if !segment.public.contains(&address) {
            segment.public.push(address);
        }
    }
    for segment in by_subnet.values_mut() {
        segment.vips.sort();
        segment.public.sort();
    }
    Layout {
        segments: by_subnet.into_values().collect(),
        refused,
    }
}

/// Put a segment that stays among the candidates, or its taps on the one that
/// is there for the same subnet.
fn stay(candidates: &mut BTreeMap<String, Candidate>, segment: &Segment) {
    let Ok(cidr) = velstra_cloud_model::network::Cidr::parse(&segment.network) else {
        return;
    };
    let candidate = candidates
        .entry(segment.subnet.clone())
        .or_insert_with(|| Candidate {
            segment: Segment {
                taps: Vec::new(),
                public: Vec::new(),
                ..segment.clone()
            },
            cidr,
            ports: Vec::new(),
            standing: true,
            refused_before: false,
            oldest: Default::default(),
        });
    candidate.standing = true;
    for tap in &segment.taps {
        if !candidate.segment.taps.contains(tap) {
            candidate.segment.taps.push(tap.clone());
        }
    }
    for address in &segment.public {
        if !candidate.segment.public.contains(address) {
            candidate.segment.public.push(*address);
        }
    }
}

/// One subnet's segment before it is known whether it may be built.
struct Candidate {
    segment: Segment,
    cidr: velstra_cloud_model::network::Cidr,
    ports: Vec<String>,
    standing: bool,
    refused_before: bool,
    oldest: (velstra_cloud_model::meta::Timestamp, String),
}

impl Candidate {
    /// Lower is earlier. See [`layout`] for why this order.
    fn rank(&self) -> (bool, bool, velstra_cloud_model::meta::Timestamp, &str) {
        (
            !self.standing,
            self.refused_before,
            self.oldest.0,
            self.oldest.1.as_str(),
        )
    }

    /// What a port of this segment is told when its range is in the way.
    fn in_use(&self, with: With) -> InUse {
        InUse {
            subnet: self.segment.subnet.clone(),
            range: self.segment.network.clone(),
            standing: self.standing,
            with,
        }
    }

    fn earlier(a: &Self, b: &Self) -> std::cmp::Ordering {
        a.rank().cmp(&b.rank())
    }
}

fn was_refused(port: &velstra_cloud_model::resources::Port) -> bool {
    velstra_cloud_model::meta::condition(&port.status.conditions, "Ready").is_some_and(|c| {
        c.status == velstra_cloud_model::meta::ConditionStatus::False && c.reason == RANGE_IN_USE
    })
}

/// The candidates that may be set up beside the networks this node is on and what it
/// keeps free, and what is said of the ports of those that may not, or that are up and may not have been.
fn beside_the_node(
    candidates: BTreeMap<String, Candidate>,
    here: &Here<'_>,
) -> (BTreeMap<String, Candidate>, BTreeMap<String, InUse>) {
    let mut said = BTreeMap::new();
    let mut stay = BTreeMap::new();
    for (subnet, candidate) in candidates {
        let on_it = match here.networks {
            Some(networks) => overlapped(&candidate.cidr, networks)
                .cloned()
                .map(With::Node),
            // What is up is not in doubt.
            None => (!candidate.standing).then_some(With::Unknown),
        };
        let with = on_it.or_else(|| here.kept.in_the_way_of(&candidate.cidr));
        if let Some(with) = &with {
            let ports = candidate.ports.iter().cloned();
            said.extend(ports.map(|port| (port, candidate.in_use(with.clone()))));
        }
        if with.is_none() || candidate.standing {
            stay.insert(subnet, candidate);
        }
    }
    (stay, said)
}

/// Keep the earliest of every set of overlapping ranges, and say who lost.
fn first_come(
    candidates: BTreeMap<String, Candidate>,
) -> (BTreeMap<String, Segment>, BTreeMap<String, InUse>) {
    let mut ordered: Vec<Candidate> = candidates.into_values().collect();
    ordered.sort_by(Candidate::earlier);
    let mut kept: Vec<(velstra_cloud_model::network::Cidr, Segment)> = Vec::new();
    let mut refused = BTreeMap::new();
    for candidate in ordered {
        if !kept.iter().any(|(cidr, _)| cidr.overlaps(&candidate.cidr)) {
            kept.push((candidate.cidr, candidate.segment));
            continue;
        }
        // Standing ranks first, so a standing candidate that overlaps
        // something kept overlaps something that is standing too: two
        // segments that were both up before anybody looked.
        if candidate.standing {
            tracing::warn!(
                subnet = %candidate.segment.subnet,
                range = %candidate.segment.network,
                "two segments on this node overlap and both were already up; leaving both \
                 as they are — move one of their guests to another node"
            );
        } else {
            // Debug, not warn: it is said on the port every pass, and the
            // same line in the journal every resync would bury everything else.
            tracing::debug!(
                subnet = %candidate.segment.subnet,
                range = %candidate.segment.network,
                "this range overlaps a segment already on this node; its ports get no segment here"
            );
        }
        for port in &candidate.ports {
            refused.insert(port.clone(), candidate.in_use(With::Segment));
        }
        if candidate.standing {
            kept.push((candidate.cidr, candidate.segment));
        }
    }
    let by_subnet = kept
        .into_iter()
        .map(|(_, segment)| (segment.subnet.clone(), segment))
        .collect();
    (by_subnet, refused)
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, Placement},
        resources::{Port, PortSpec, Subnet, SubnetSpec},
    };

    use super::*;

    pub(crate) fn net() -> LocalNet {
        LocalNet::new("vbr")
    }

    pub(crate) fn meta(name: &str) -> Meta {
        Meta::new(
            name.parse().expect("a resource name"),
            Placement::new("eu-central", "cell-1"),
        )
    }

    pub(crate) fn port(name: &str, subnet: &str, address: &str) -> (String, Port) {
        (
            name.to_string(),
            Port::new(
                meta(name),
                PortSpec {
                    subnet: subnet.to_string(),
                    network: "projects/p/networks/n".into(),
                    address: Some(address.to_string()),
                    ..PortSpec::default()
                },
                Default::default(),
            ),
        )
    }

    /// A cell with one ordinary network, which is what every test here means
    /// unless it says otherwise.
    pub(crate) fn logical() -> BTreeMap<String, velstra_cloud_model::resources::NetworkSpec> {
        BTreeMap::new()
    }

    /// One the operator put on the machine's own wire.
    pub(crate) fn on_a_host_bridge(
        network: &str,
    ) -> BTreeMap<String, velstra_cloud_model::resources::NetworkSpec> {
        BTreeMap::from([(
            network.to_string(),
            velstra_cloud_model::resources::NetworkSpec {
                host_bridge: "br0".into(),
                ..Default::default()
            },
        )])
    }

    pub(crate) fn subnet(name: &str, cidr: &str, gateway: &str) -> (String, Subnet) {
        (
            name.to_string(),
            Subnet::new(
                meta(name),
                SubnetSpec {
                    cidr: cidr.to_string(),
                    gateway: gateway.to_string(),
                    ..SubnetSpec::default()
                },
                Default::default(),
            ),
        )
    }

    /// The whole point of a segment. Two bridges here would be two guests the
    /// platform says are neighbours and that cannot see each other.
    #[test]
    fn two_ports_on_one_subnet_share_one_bridge() {
        let ports = BTreeMap::from([
            port("projects/p/ports/a", "projects/p/subnets/s", "10.42.0.2"),
            port("projects/p/ports/b", "projects/p/subnets/s", "10.42.0.3"),
        ]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "10.42.0.1")]);
        let taps = BTreeMap::from([
            ("projects/p/ports/a".to_string(), "vta".to_string()),
            ("projects/p/ports/b".to_string(), "vtb".to_string()),
        ]);

        let segments = segments(&ports, &subnets, &logical(), &taps, &[], &[]);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].taps, ["vta", "vtb"]);
        assert_eq!(segments[0].network, "10.42.0.0/24");
        assert_eq!(segments[0].gateway, "10.42.0.1".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn two_subnets_are_two_bridges() {
        let ports = BTreeMap::from([
            port("projects/p/ports/a", "projects/p/subnets/one", "10.42.0.2"),
            port("projects/p/ports/b", "projects/p/subnets/two", "10.43.0.2"),
        ]);
        let subnets = BTreeMap::from([
            subnet("projects/p/subnets/one", "10.42.0.0/24", "10.42.0.1"),
            subnet("projects/p/subnets/two", "10.43.0.0/24", "10.43.0.1"),
        ]);
        let taps = BTreeMap::from([
            ("projects/p/ports/a".to_string(), "vta".to_string()),
            ("projects/p/ports/b".to_string(), "vtb".to_string()),
        ]);

        let segments = segments(&ports, &subnets, &logical(), &taps, &[], &[]);
        assert_eq!(segments.len(), 2);
        let bridges: Vec<String> = segments
            .iter()
            .map(|s| net().bridge_for(&s.subnet))
            .collect();
        assert_ne!(bridges[0], bridges[1], "{bridges:?}");
    }

    /// A subnet nobody gave a gateway has its first hop somewhere else, and a
    /// node that invented one would answer for a range it was never given.
    #[test]
    fn a_segment_with_no_gateway_is_not_this_nodes_to_answer_for() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.2",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "")]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vta".to_string())]);
        assert!(segments(&ports, &subnets, &logical(), &taps, &[], &[]).is_empty());
    }

    /// A port the fabric carries, or one on another node, has no tap here.
    /// Bridging it would be this node claiming a segment that is not on it.
    #[test]
    fn a_port_with_no_tap_on_this_node_is_not_bridged_here() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.2",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "10.42.0.1")]);
        assert!(segments(&ports, &subnets, &logical(), &BTreeMap::new(), &[], &[]).is_empty());
    }

    /// The picture comes from the **ports**, not from running guests — which is
    /// the fix for a race, not a preference. A tap created one action ago
    /// belongs to no guest yet, and a first hop that waited for one arrived
    /// after the guest had finished looking for it.
    #[test]
    fn a_port_with_a_tap_and_no_guest_yet_still_gets_its_far_end() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.2",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "10.42.0.1")]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vta".to_string())]);
        assert_eq!(
            segments(&ports, &subnets, &logical(), &taps, &[], &[]).len(),
            1
        );
    }

    /// Every step has to survive being run on a machine already in the state it
    /// describes, because after the first pass that is every pass.
    #[test]
    fn the_plan_is_the_same_plan_twice() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.2",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "10.42.0.1")]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vta".to_string())]);
        let segments = segments(&ports, &subnets, &logical(), &taps, &[], &[]);
        let net = net();
        assert_eq!(net.plan(&segments), net.plan(&segments));

        let flat: Vec<String> = net.plan(&segments).iter().map(|s| s.join(" ")).collect();
        let bridge = net.bridge_for("projects/p/subnets/s");
        // `replace`, not `add`: the second pass must not fail on the address the
        // first one put there.
        assert!(
            flat.contains(&format!("addr replace 10.42.0.1/24 dev {bridge}")),
            "{flat:?}"
        );
        assert!(
            !flat.iter().any(|s| s.starts_with("addr add")),
            "an `add` here fails on every pass after the first: {flat:?}"
        );
        // The one fact that makes the whole thing work: DHCP hands out the
        // subnet's gateway, so the node has to *be* it.
        assert!(
            flat.contains(&format!("link set vta master {bridge}")),
            "{flat:?}"
        );
    }

    #[test]
    fn the_nat_table_is_rewritten_whole_so_a_departed_segment_takes_its_rule_with_it() {
        let net = net();
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.2",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "10.42.0.1")]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vta".to_string())]);
        let full = net.ruleset(&segments(&ports, &subnets, &logical(), &taps, &[], &[]));
        assert!(full.contains("ip saddr 10.42.0.0/24"), "{full}");
        // Added before deleted, or the delete fails on a node where the table
        // was never there.
        assert!(
            full.find(&format!("add table ip {TABLE}"))
                < full.find(&format!("delete table ip {TABLE}")),
            "{full}"
        );
        // A guest talking to its neighbour on the same segment must not be
        // translated on the way: it would arrive from the node instead of from
        // the guest, and a security group about the neighbour would match
        // nothing. Nor one reaching another segment of this node's — see
        // `nothing_bound_for_another_segment_is_translated`.
        assert!(full.contains("oifname != \"vbr*\" masquerade"), "{full}");

        let empty = net.ruleset(&[]);
        assert!(!empty.contains("masquerade"), "{empty}");
        assert!(
            empty.contains(&format!("delete table ip {TABLE}")),
            "{empty}"
        );
    }

    #[test]
    fn a_bridge_name_fits_the_kernels_limit_and_is_the_same_every_pass() {
        let net = net();
        let long = "projects/a-very-long-project-name/subnets/a-very-long-subnet-name";
        assert!(
            net.bridge_for(long).len() <= IFNAMSIZ,
            "{}",
            net.bridge_for(long)
        );
        assert_eq!(net.bridge_for(long), net.bridge_for(long));
        // Two subnets agreeing for the first many characters are still two.
        assert_ne!(
            net.bridge_for("projects/p/subnets/storage-network-one"),
            net.bridge_for("projects/p/subnets/storage-network-two")
        );
    }
}

#[cfg(test)]
mod on_the_machines_own_wire {
    use super::{
        tests::{logical, net, on_a_host_bridge, port, subnet},
        *,
    };

    /// A network the operator put on a host bridge is somebody else's to run.
    ///
    /// Holding its gateway would be this platform quietly taking over a network
    /// it did not build, and translating out of it would make every guest on the
    /// house LAN arrive from the node instead of from itself. The guest's
    /// address did not come from here either — whatever serves that wire gave it
    /// one.
    #[test]
    fn a_host_bridged_network_gets_no_gateway_and_no_translation() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.2",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "10.42.0.1")]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vta".to_string())]);

        // On an ordinary network this node is the first hop.
        assert_eq!(
            segments(&ports, &subnets, &logical(), &taps, &[], &[]).len(),
            1
        );

        // On the machine's own wire it is nothing at all — no bridge of ours, no
        // address on it, and no rule in the NAT table.
        let host = on_a_host_bridge("projects/p/networks/n");
        let segments = segments(&ports, &subnets, &host, &taps, &[], &[]);
        assert!(segments.is_empty(), "{segments:?}");
        assert!(!net().ruleset(&segments).contains("masquerade"));
    }
}

#[cfg(test)]
mod the_datapath_has_to_take_things_away_too {
    use super::*;

    fn net() -> LocalNet {
        LocalNet::new("vbr")
    }

    pub(crate) fn segment(subnet: &str, gateway: &str) -> Segment {
        Segment {
            subnet: subnet.to_string(),
            gateway: gateway.parse().unwrap(),
            prefix_len: 24,
            network: format!(
                "{}/24",
                gateway.rsplit_once('.').unwrap().0.to_string() + ".0"
            ),
            taps: Vec::new(),
            vips: Vec::new(),
            public: Vec::new(),
        }
    }

    /// An empty bridge — nothing enslaved to it, so `removals` may take it.
    pub(crate) fn bridge(name: &str, addresses: &[&str]) -> Bridge {
        Bridge {
            name: name.to_string(),
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            members: Vec::new(),
        }
    }

    /// The same, still carrying a guest's tap.
    pub(crate) fn bridge_with(name: &str, addresses: &[&str], members: &[&str]) -> Bridge {
        Bridge {
            members: members.iter().map(|m| m.to_string()).collect(),
            ..bridge(name, addresses)
        }
    }

    /// A bridge nothing wants is taken away — unless a guest is still on it.
    ///
    /// The promise was in `removals`' own doc comment and nowhere in its code:
    /// `Bridge` did not carry its members, so "left alone" could not be decided
    /// and every unwanted bridge was deleted. That is survivable when the
    /// control plane really has forgotten one port; it is a node-wide outage
    /// when the *reason* nothing wants the bridge is that a list call failed and
    /// the pass carried on with an empty world.
    #[test]
    fn a_bridge_with_a_guest_still_on_it_is_left_alone() {
        let net = LocalNet::new("vt");
        let name = net.bridge_for("projects/p/subnets/gone");

        // Nothing wants it and nothing is on it: it goes.
        let empty = bridge(&name, &["10.42.0.1/24"]);
        let flat: Vec<String> = net
            .removals(&[], &[empty])
            .iter()
            .map(|s| s.join(" "))
            .collect();
        assert!(
            flat.iter().any(|s| s == &format!("link del {name}")),
            "an empty bridge nothing wants was kept: {flat:?}"
        );

        // Nothing wants it and a tap is still enslaved to it: it stays.
        let carrying = bridge_with(&name, &["10.42.0.1/24"], &["vtportabc123"]);
        let flat: Vec<String> = net
            .removals(&[], &[carrying])
            .iter()
            .map(|s| s.join(" "))
            .collect();
        assert!(
            !flat.iter().any(|s| s.starts_with("link del")),
            "a guest's wire was cut: {flat:?}"
        );
    }

    /// **The link-local the kernel adds is not ours to remove; a v6 global is.**
    ///
    /// The picker filtered on `family == "inet"`, so `removals` never saw a v6
    /// address at all — a v6 gateway that moved stayed for ever, and a deleted
    /// balancer's `/128` was never reclaimed. It filters on `scope == "global"`
    /// now, which takes the v6 global and leaves the `fe80::` the kernel puts
    /// on every bridge itself.
    /// **An advertiser stops when its segment does**, and a segment that comes
    /// back gets one again. The set used to only ever grow: a re-created v6
    /// segment started no new advertiser because its bridge name was already
    /// in it, and a v6-only guest booted with no address and nothing said why.
    #[tokio::test]
    async fn an_advertiser_stops_when_its_segment_does_and_a_returning_one_gets_another() {
        let net = LocalNet::new("vt");
        let subnet = "projects/p1/subnets/six";
        let v6 = Segment {
            subnet: subnet.to_string(),
            gateway: "fd00:1::1".parse().unwrap(),
            prefix_len: 64,
            network: "fd00:1::/64".to_string(),
            taps: Vec::new(),
            vips: Vec::new(),
            public: Vec::new(),
        };
        let device = net.bridge_for(subnet);
        net.advertise(std::slice::from_ref(&v6));
        assert_eq!(net.advertising_on(), vec![device.clone()]);

        net.advertise(&[]);
        assert!(
            net.advertising_on().is_empty(),
            "the advertiser outlived its segment"
        );

        net.advertise(std::slice::from_ref(&v6));
        assert_eq!(
            net.advertising_on(),
            vec![device],
            "a segment that came back got no advertiser"
        );

        // A changed gateway under the same bridge is stop-and-start, because
        // the running task holds its frame by value.
        let moved = Segment {
            gateway: "fd00:9::1".parse().unwrap(),
            ..v6.clone()
        };
        net.advertise(std::slice::from_ref(&moved));
        let held = net.advertising.lock().unwrap();
        assert_eq!(held.len(), 1);
        assert_eq!(
            held.values().next().unwrap().gateway,
            "fd00:9::1".parse::<std::net::Ipv6Addr>().unwrap()
        );
    }

    /// **A firewall somebody flushed is written again.** The cache used to
    /// compare only the text it had written, so a table that was gone read as
    /// "unchanged" for ever.
    #[test]
    fn a_firewall_somebody_flushed_is_written_again() {
        let recorded = InForce {
            wanted: "table inet x {}".into(),
            kernel: Some("{\"nftables\":[]}".into()),
        };
        // Same intent, the table is gone: not in force.
        assert!(!already_in_force("table inet x {}", Some(&recorded), None));
        // Same intent, the same table: in force.
        assert!(already_in_force(
            "table inet x {}",
            Some(&recorded),
            Some("{\"nftables\":[]}")
        ));
        // Same intent, a table somebody has since added a rule to: written.
        assert!(!already_in_force(
            "table inet x {}",
            Some(&recorded),
            Some("{\"nftables\":[{\"rule\":{}}]}")
        ));
        // A different intent is never in force.
        assert!(!already_in_force(
            "table inet y {}",
            Some(&recorded),
            Some("{\"nftables\":[]}")
        ));
        // Nothing recorded: written.
        assert!(!already_in_force("table inet x {}", None, None));
        // No account either time — an `nft` with no `-j` — falls back to the
        // intent alone, the conservative direction for the counters.
        let blind = InForce {
            wanted: "table inet x {}".into(),
            kernel: None,
        };
        assert!(already_in_force("table inet x {}", Some(&blind), None));
    }

    /// A table that only counted is still the table we wrote: handles and
    /// counters are what change without anybody writing, and they are taken
    /// out before two accounts are compared.
    #[test]
    fn a_table_that_only_counted_is_still_the_table_we_wrote() {
        let mut then = serde_json::json!({"nftables": [
            {"table": {"family": "inet", "name": "velstra-filter", "handle": 12}},
            {"rule": {"chain": "vt-in", "handle": 40, "expr": [
                {"counter": {"packets": 0, "bytes": 0}}, {"drop": null}]}},
        ]});
        let mut now = serde_json::json!({"nftables": [
            {"table": {"family": "inet", "name": "velstra-filter", "handle": 12}},
            {"rule": {"chain": "vt-in", "handle": 40, "expr": [
                {"counter": {"packets": 9001, "bytes": 123456}}, {"drop": null}]}},
        ]});
        settled(&mut then);
        settled(&mut now);
        assert_eq!(
            then, now,
            "a firewall that merely worked would be rewritten every pass"
        );
    }

    /// **A routed public address gets the next hop on its bridge and a host
    /// route back in.** Neither existed: the guest was told to default through
    /// `169.254.1.1` and nothing on this datapath answered for it.
    #[test]
    fn a_routed_address_gets_a_host_route_and_the_next_hop_on_the_bridge() {
        use velstra_cloud_model::resources::{
            FloatingIpSpec, FloatingIpStatus, Subnet, SubnetSpec,
        };

        use super::tests::{meta, port};
        let net = net();
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.5",
        )]);
        let subnets = BTreeMap::from([(
            "projects/p/subnets/s".to_string(),
            Subnet::new(
                meta("projects/p/subnets/s"),
                SubnetSpec {
                    network: "projects/p/networks/n".into(),
                    cidr: "10.42.0.0/24".into(),
                    gateway: "10.42.0.1".into(),
                    dns: vec![],
                    reserved: vec![],
                },
                Default::default(),
            ),
        )]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vta".to_string())]);
        let fip = velstra_cloud_model::resources::FloatingIp::new(
            meta("projects/p/floatingips/f"),
            FloatingIpSpec {
                subnet: "subnets/public".into(),
                address: Some("203.0.113.7".into()),
                port: "projects/p/ports/a".into(),
                delivery: velstra_cloud_model::public::Delivery::Routed,
                ..Default::default()
            },
            FloatingIpStatus::default(),
        );
        let segs = segments(&ports, &subnets, &BTreeMap::new(), &taps, &[], &[fip]);
        assert_eq!(segs.len(), 1);
        assert_eq!(
            segs[0].public,
            vec!["203.0.113.7".parse::<IpAddr>().unwrap()]
        );

        let bridge = net.bridge_for("projects/p/subnets/s");
        let flat: Vec<String> = net.plan(&segs).iter().map(|s| s.join(" ")).collect();
        assert!(
            flat.contains(&format!("addr replace 169.254.1.1/32 dev {bridge}")),
            "the next hop is not answered for: {flat:?}"
        );
        assert!(
            flat.contains(&format!("route replace 203.0.113.7/32 dev {bridge}")),
            "no way back in to the address: {flat:?}"
        );
        // And the sweep leaves the next hop alone.
        let held = bridge_with(&bridge, &["10.42.0.1/24", "169.254.1.1/32"], &[]);
        let removed: Vec<String> = net
            .removals(&segs, &[held])
            .iter()
            .map(|s| s.join(" "))
            .collect();
        assert!(
            !removed.iter().any(|s| s.contains("169.254.1.1")),
            "the sweep took the next hop off again: {removed:?}"
        );
    }

    #[test]
    fn a_bridges_link_local_is_not_ours_but_its_globals_are() {
        let link = serde_json::json!({
            "ifname": "vtbr0",
            "addr_info": [
                { "local": "10.19.136.1", "prefixlen": 24, "scope": "global", "family": "inet" },
                { "local": "fd00:19::1", "prefixlen": 64, "scope": "global", "family": "inet6" },
                { "local": "fe80::1", "prefixlen": 64, "scope": "link", "family": "inet6" },
            ]
        });
        let got = super::addresses_of_value(&link);
        assert!(got.contains(&"10.19.136.1/24".to_string()), "{got:?}");
        assert!(
            got.contains(&"fd00:19::1/64".to_string()),
            "the v6 global was dropped: {got:?}"
        );
        assert!(
            !got.iter().any(|a| a.starts_with("fe80")),
            "the link-local was kept: {got:?}"
        );
    }

    /// The v6 mirror of the stale-gateway case: a network remade on a new v6
    /// range leaves the old gateway behind on the bridge, and nothing takes it
    /// off because `observed` never reported it.
    #[test]
    fn a_v6_gateway_that_moved_does_not_stay_behind() {
        let net = net();
        let subnet = "projects/p1/subnets/default";
        let name = net.bridge_for(subnet);
        let wanted = Segment {
            subnet: subnet.to_string(),
            gateway: "fd00:1::1".parse().unwrap(),
            prefix_len: 64,
            network: "fd00:1::/64".to_string(),
            taps: Vec::new(),
            vips: Vec::new(),
            public: Vec::new(),
        };
        let observed = vec![bridge(&name, &["fd00:1::1/64", "fd00:9::1/64"])];
        let steps: Vec<String> = net
            .removals(&[wanted], &observed)
            .iter()
            .map(|s| s.join(" "))
            .collect();
        assert!(
            steps
                .iter()
                .any(|s| s == &format!("addr del fd00:9::1/64 dev {name}")),
            "the stale v6 gateway was left behind: {steps:?}"
        );
        assert!(
            !steps.iter().any(|s| s.contains("fd00:1::1")),
            "the current v6 gateway was removed: {steps:?}"
        );
    }

    #[test]
    fn a_gateway_that_moved_does_not_stay_behind() {
        // The live shape, exactly. A project's network was remade with a
        // different range; `addr replace` added the new gateway and left the old
        // one, so `10.19.136.1/24` sat on two bridges at once. The kernel picks
        // one route for a range; it picked the bridge with nothing on it, and
        // every new guest in that project answered `No route to host` while the
        // control plane reported it Running with an address.
        let net = net();
        let wanted = segment("projects/p1/subnets/default", "10.19.138.1");
        let name = net.bridge_for(&wanted.subnet);
        let observed = vec![bridge(&name, &["10.19.138.1/24", "10.19.136.1/24"])];

        let steps = net.removals(&[wanted], &observed);
        assert_eq!(
            steps,
            vec![vec![
                "addr".to_string(),
                "del".to_string(),
                "10.19.136.1/24".to_string(),
                "dev".to_string(),
                name,
            ]],
            "the address that no longer belongs was left on the bridge"
        );
    }

    #[test]
    fn the_gateway_that_belongs_is_left_alone() {
        // Level-triggered: a settled pass does nothing at all, which is what
        // keeps a settled node settled. A removal-and-re-add every thirty
        // seconds would be a gap in every guest's default route every thirty
        // seconds.
        let net = net();
        let wanted = segment("projects/p1/subnets/default", "10.19.136.1");
        let name = net.bridge_for(&wanted.subnet);
        assert!(
            net.removals(&[wanted], &[bridge(&name, &["10.19.136.1/24"])])
                .is_empty()
        );
    }

    #[test]
    fn a_bridge_for_a_network_that_is_gone_goes_too() {
        // Otherwise they accumulate, each still holding a gateway, and the next
        // network to be handed that range collides with a bridge nobody
        // remembers making.
        let net = net();
        let steps = net.removals(&[], &[bridge("vbrdefaultab03", &["10.19.136.1/24"])]);
        assert_eq!(
            steps,
            vec![vec![
                "link".to_string(),
                "del".to_string(),
                "vbrdefaultab03".to_string()
            ]]
        );
    }

    #[test]
    fn nothing_outside_this_platform_is_ever_touched() {
        // The prefix is the whole boundary. A plan that removed interfaces it
        // did not make would take a machine's own networking away — `docker0`,
        // a libvirt bridge, whatever else is on the box.
        let net = net();
        let steps = net.removals(
            &[],
            &[
                bridge("docker0", &["172.17.0.1/16"]),
                bridge("virbr0", &["192.168.122.1/24"]),
            ],
        );
        assert!(
            steps.is_empty(),
            "the datapath proposed removing something that is not ours: {steps:?}"
        );
    }

    #[test]
    fn removals_are_idempotent_like_the_plan_is() {
        let net = net();
        let wanted = segment("projects/p1/subnets/default", "10.19.138.1");
        let name = net.bridge_for(&wanted.subnet);
        let observed = vec![
            bridge(&name, &["10.19.138.1/24", "10.19.136.1/24"]),
            bridge("vbraltab03", &["10.77.0.1/24"]),
        ];
        assert_eq!(
            net.removals(std::slice::from_ref(&wanted), &observed),
            net.removals(&[wanted], &observed)
        );
    }
}

#[cfg(test)]
mod v6_tests {
    use super::{tests::*, *};

    /// A v6 subnet used to be dropped on the floor: the gateway would not parse
    /// as an `Ipv4Addr`, the loop moved on, and the segment was never built —
    /// no bridge, no gateway, no taps enslaved, and nothing anywhere saying so.
    /// The model, the allocator and the guest's own netplan have all handled v6
    /// for as long as they have existed; this was the one place that quietly
    /// did not.
    #[test]
    fn a_v6_subnet_gets_a_segment_like_any_other() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s6",
            "fd00:1::10",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s6", "fd00:1::/64", "fd00:1::1")]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vtap1".to_string())]);

        let segments = segments(&ports, &subnets, &logical(), &taps, &[], &[]);
        assert_eq!(segments.len(), 1, "a v6 subnet was skipped: {segments:?}");
        assert_eq!(segments[0].gateway.to_string(), "fd00:1::1");
        assert_eq!(segments[0].prefix_len, 64);
        assert_eq!(segments[0].taps, vec!["vtap1".to_string()]);
    }

    /// And it is **routed**, not translated. Masquerading IPv6 is a thing
    /// people do and a thing every v6 document asks them not to: the address
    /// space exists so a host can be reached, and a cloud that hides its guests
    /// behind one address has thrown that away.
    #[test]
    fn a_v6_segment_is_routed_and_not_translated() {
        let net = LocalNet::new("vt");
        let v6 = Segment {
            subnet: "projects/p/subnets/s6".into(),
            gateway: "fd00:1::1".parse().unwrap(),
            prefix_len: 64,
            network: "fd00:1::/64".into(),
            taps: vec!["vtap1".into()],
            vips: Vec::new(),
            public: Vec::new(),
        };
        let v4 = Segment {
            subnet: "projects/p/subnets/s4".into(),
            gateway: "10.19.136.1".parse().unwrap(),
            prefix_len: 24,
            network: "10.19.136.0/24".into(),
            taps: vec!["vtap2".into()],
            vips: Vec::new(),
            public: Vec::new(),
        };
        let rules = net.ruleset(&[v6, v4]);
        assert!(
            rules.contains("ip saddr 10.19.136.0/24"),
            "the v4 segment lost its translation: {rules}"
        );
        assert!(
            !rules.contains("fd00:1::/64"),
            "a v6 range was put behind NAT: {rules}"
        );
    }

    /// A gateway of one family on a range of the other is a subnet nobody could
    /// use, and putting it on a bridge would be this node claiming an address
    /// belonging to neither.
    #[test]
    fn a_gateway_of_the_wrong_family_builds_nothing() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s6",
            "fd00:1::10",
        )]);
        let subnets = BTreeMap::from([subnet(
            "projects/p/subnets/s6",
            "fd00:1::/64",
            "10.19.136.1",
        )]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vtap1".to_string())]);
        assert!(segments(&ports, &subnets, &logical(), &taps, &[], &[]).is_empty());
    }
}

#[cfg(test)]
mod balancer_addresses {
    use super::{
        tests::*,
        the_datapath_has_to_take_things_away_too::{bridge, segment},
        *,
    };

    fn a_balancer(subnet: &str, vip: &str) -> velstra_cloud_model::loadbalancer::LoadBalancer {
        velstra_cloud_model::resources::Resource::new(
            velstra_cloud_model::meta::Meta::new(
                "projects/p/load-balancers/web".parse().unwrap(),
                velstra_cloud_model::meta::Placement::new("eu", "cell-1"),
            ),
            velstra_cloud_model::loadbalancer::LoadBalancerSpec {
                network: "projects/p/networks/n".into(),
                subnet: subnet.to_string(),
                vip: Some(vip.to_string()),
                listeners: Vec::new(),
                members: Vec::new(),
                session_affinity: false,
                draining: Default::default(),
            },
            Default::default(),
        )
    }

    /// A balancer's address goes on the bridge of the segment it belongs to, as
    /// a host route: it is an address this machine answers for, not one it
    /// hands out. Without it the listener has nothing to bind and the packets
    /// never arrive.
    #[test]
    fn a_balancers_address_is_held_on_the_bridge() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.2",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "10.42.0.1")]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vtap1".to_string())]);

        let segments = segments(
            &ports,
            &subnets,
            &logical(),
            &taps,
            &[a_balancer("projects/p/subnets/s", "10.42.0.9")],
            &[],
        );
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].vips.len(), 1);

        let plan = LocalNet::new("vt").plan(&segments);
        let flat: Vec<String> = plan.iter().map(|s| s.join(" ")).collect();
        assert!(
            flat.iter().any(|s| s.contains("addr replace 10.42.0.9/32")),
            "the balancer's address is not held: {flat:?}"
        );
    }

    /// And the sweep leaves it there. The removal rule takes off anything on
    /// one of our bridges that is not the gateway — which, before it knew about
    /// balancers, meant the address went on in one step and came off in the
    /// next, for ever.
    #[test]
    fn the_sweep_does_not_take_a_balancers_address_back_off() {
        let net = LocalNet::new("vt");
        let mut segment = segment("projects/p/subnets/s", "10.42.0.1");
        segment.vips = vec!["10.42.0.9".parse().unwrap()];
        let held = bridge(
            &net.bridge_for("projects/p/subnets/s"),
            &["10.42.0.1/24", "10.42.0.9/32"],
        );

        let steps = net.removals(std::slice::from_ref(&segment), std::slice::from_ref(&held));
        let flat: Vec<String> = steps.iter().map(|s| s.join(" ")).collect();
        assert!(
            !flat.iter().any(|s| s.contains("10.42.0.9")),
            "the sweep took the balancer's address off again: {flat:?}"
        );

        // A stale address that belongs to nothing still goes.
        let stale = bridge(
            &net.bridge_for("projects/p/subnets/s"),
            &["10.42.0.1/24", "10.42.0.9/32", "10.9.9.9/32"],
        );
        let steps = net.removals(std::slice::from_ref(&segment), &[stale]);
        let flat: Vec<String> = steps.iter().map(|s| s.join(" ")).collect();
        assert!(flat.iter().any(|s| s.contains("10.9.9.9")), "{flat:?}");

        // Nor while the balancers cannot be read: the segment then says nothing
        // of the address, and the bridge has it.
        segment.vips = Vec::new();
        let unsure = net.sweep(
            std::slice::from_ref(&segment),
            std::slice::from_ref(&held),
            &Unsure::Everywhere,
        );
        assert!(unsure.is_empty(), "taken off on a guess: {unsure:?}");
        let sure = net.sweep(std::slice::from_ref(&segment), &[held], &Unsure::None);
        assert!(
            !sure.is_empty(),
            "a deleted balancer's address stays for ever"
        );
    }

    /// A balancer on a subnet no guest of this node is on is not this node's to
    /// answer for: its address belongs wherever its members are.
    #[test]
    fn a_balancer_elsewhere_is_not_held_here() {
        let ports = BTreeMap::from([port(
            "projects/p/ports/a",
            "projects/p/subnets/s",
            "10.42.0.2",
        )]);
        let subnets = BTreeMap::from([subnet("projects/p/subnets/s", "10.42.0.0/24", "10.42.0.1")]);
        let taps = BTreeMap::from([("projects/p/ports/a".to_string(), "vtap1".to_string())]);
        let segments = segments(
            &ports,
            &subnets,
            &logical(),
            &taps,
            &[a_balancer("projects/p/subnets/somewhere-else", "10.99.0.9")],
            &[],
        );
        assert!(segments[0].vips.is_empty());
    }
    /// An unchanged firewall is not written again — because writing it resets
    /// every counter, and a counter that resets every few seconds is a
    /// firewall that reports it has never dropped anything.
    #[tokio::test]
    async fn an_unchanged_firewall_is_not_rewritten() {
        let mut net = LocalNet::new("vt");
        // A program that cannot be run: the first write fails, so nothing is
        // remembered, and the second must try again rather than conclude the
        // ruleset is in force.
        net.nft = "/nonexistent/bin/nft".to_string();
        let guarded = vec![crate::nftfilter::Guarded {
            foreign: false,
            range: None,
            closed: false,
            mac: None,
            port: "projects/p1/ports/web".into(),
            tap: "vtweb1a2b".into(),
            addresses: vec!["10.19.136.5".into()],
            allowed: vec![velstra_cloud_model::security::ResolvedRule {
                direction: velstra_cloud_model::security::Direction::Ingress,
                protocol: velstra_cloud_model::security::Protocol::Tcp,
                ports: Some(velstra_cloud_model::security::PortRange { from: 443, to: 443 }),
                remote: "0.0.0.0/0".into(),
            }]
            .into(),
        }];
        assert!(net.filter(&[], &guarded).await.is_err());
        assert!(
            net.filter(&[], &guarded).await.is_err(),
            "a write that failed was remembered as in force"
        );

        // And a write that took is remembered, so the same ruleset costs
        // nothing on the next pass.
        //
        // `true` reads none of the ruleset piped to it, so whether the write
        // lands or gets `EPIPE` is a race with the child's teardown. That is
        // deliberate here: it is the same race a real `nft` can lose, and this
        // asserts that the outcome is decided by the exit status rather than by
        // who won it. Before that, this test failed on a loaded CI runner with
        // "writing the ruleset to nft: Broken pipe (os error 32)" against a
        // tree that had not touched this file.
        net.nft = "true".to_string();
        net.filter(&[], &guarded).await.expect("this one takes");
        net.nft = "/nonexistent/bin/nft".to_string();
        net.filter(&[], &guarded)
            .await
            .expect("an unchanged ruleset was written again");
    }
}

#[cfg(test)]
mod segment_isolation {
    use velstra_cloud_model::security::{Direction, PortRange, Protocol, ResolvedRule};

    use super::*;

    /// Two tenants on one node: p1's `front` with two guests, p2's `back`
    /// with one, which holds a routed public address.
    fn two_tenants() -> Vec<Segment> {
        vec![
            Segment {
                subnet: "projects/p1/subnets/front".into(),
                gateway: "10.1.0.1".parse().unwrap(),
                prefix_len: 24,
                network: "10.1.0.0/24".into(),
                taps: vec!["vtporta".into(), "vtporta2".into()],
                vips: Vec::new(),
                public: Vec::new(),
            },
            Segment {
                subnet: "projects/p2/subnets/back".into(),
                gateway: "10.2.0.1".parse().unwrap(),
                prefix_len: 24,
                network: "10.2.0.0/24".into(),
                taps: vec!["vtportb".into()],
                vips: Vec::new(),
                public: vec!["203.0.113.10".parse().unwrap()],
            },
        ]
    }

    fn guarded(port: &str, tap: &str, mac: &str, addresses: &[&str]) -> crate::nftfilter::Guarded {
        crate::nftfilter::Guarded {
            foreign: false,
            range: None,
            closed: false,
            port: port.into(),
            tap: tap.into(),
            mac: Some(mac.into()),
            addresses: addresses.iter().map(|a| a.to_string()).collect(),
            allowed: Default::default(),
        }
    }

    /// The ports of [`two_tenants`]. `b` admits ICMP and UDP 5353 from
    /// anywhere, so a frame the VM check sees dropped on its way to `b` was
    /// dropped by the separation and not by `b`'s own rules — and a frame to
    /// any other port of `b`'s public address shows its rules still apply.
    fn two_tenants_ports() -> Vec<crate::nftfilter::Guarded> {
        let mut b = guarded(
            "projects/p2/ports/b",
            "vtportb",
            "52:54:00:00:00:0b",
            &["10.2.0.10", "203.0.113.10"],
        );
        b.allowed = vec![
            ResolvedRule {
                direction: Direction::Ingress,
                protocol: Protocol::Icmp,
                ports: None,
                remote: "0.0.0.0/0".into(),
            },
            ResolvedRule {
                direction: Direction::Ingress,
                protocol: Protocol::Udp,
                ports: Some(PortRange {
                    from: 5353,
                    to: 5353,
                }),
                remote: "0.0.0.0/0".into(),
            },
        ]
        .into();
        vec![
            guarded(
                "projects/p1/ports/a",
                "vtporta",
                "52:54:00:00:00:0a",
                &["10.1.0.10"],
            ),
            guarded(
                "projects/p1/ports/a2",
                "vtporta2",
                "52:54:00:00:00:a2",
                &["10.1.0.11"],
            ),
            b,
        ]
    }

    fn put_in_force() -> Recorded {
        Recorded {
            guarded: two_tenants_ports(),
            segments: two_tenants(),
        }
    }

    /// A held port keeps its segment and its public address, and drags along
    /// nothing of a neighbour that is judged on its own.
    #[test]
    fn a_held_port_keeps_its_own_part_of_the_segment() {
        let was = put_in_force();
        let held = |port: &str| was.segments_of(&[was.guarded(port).unwrap().clone()]);
        let front = held("projects/p1/ports/a");
        assert_eq!(front.len(), 1);
        assert_eq!(front[0].taps, ["vtporta"]);
        assert!(front[0].public.is_empty());
        let back = held("projects/p2/ports/b");
        assert_eq!(back, was.segments[1..]);
        assert!(was.segments_of(&[]).is_empty());
        assert_eq!(was.guarded("projects/p1/ports/new"), None);
    }

    /// The next agent finds what this one put in force, and "nobody can say"
    /// where the file is not one it reads: never "nothing was in force".
    #[test]
    fn the_record_is_there_for_the_next_agent_or_it_is_not_known() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("below/in-force.json");
        let agent = || LocalNet::new("vt").recording_in(file.clone());
        assert_eq!(agent().recorded(), None);
        let mut ports = two_tenants_ports();
        ports.push(crate::nftfilter::Guarded {
            closed: true,
            ..guarded("projects/p1/ports/shut", "vtshut", "", &[])
        });
        agent().note(&two_tenants(), &ports);
        assert_eq!(agent().recorded(), Some(put_in_force()));
        // Cut short, or of a version that says it differently.
        let without_rules = r#"{"guarded": [{"port": "p", "tap": "t", "mac": null,
            "addresses": ["10.1.0.10"], "closed": false}], "segments": []}"#;
        for other in ["{\"guarded\": [", "{}", without_rules] {
            std::fs::write(&file, other).unwrap();
            assert_eq!(agent().recorded(), None, "{other}");
        }
    }

    /// A rule keeps an address for the one it names, and for nobody on another
    /// segment: what one tenant writes does not take addresses from another.
    #[test]
    fn a_rule_keeps_the_addresses_it_names_on_its_own_segment() {
        let rule = |remote: &str| ResolvedRule {
            direction: Direction::Ingress,
            protocol: Protocol::Icmp,
            ports: None,
            remote: remote.into(),
        };
        let port = crate::nftfilter::Guarded {
            range: choosing_in("fd00:10::1/64"),
            allowed: [
                "fd00:10::7/128",
                "fd00:10::5:0/112",
                "fd00:10::/64",
                "fd00:11::/65",
                "::/0",
                "10.0.0.7/32",
            ]
            .map(rule)
            .to_vec()
            .into(),
            ..guarded("projects/p1/ports/a", "vta", "", &["fd00:10::6"])
        };
        assert_eq!(port.range.as_deref(), Some("fd00:10::/64"));
        assert_eq!(
            taken(&[], &[port], &["fe80::1".into()]),
            [
                "fd00:10::5:0/112",
                "fd00:10::6",
                "fd00:10::7/128",
                "fe80::1"
            ]
        );
        assert_eq!(
            choosing_in("fd00:10::/112").or(choosing_in("10.0.0.0/8")),
            None
        );
    }

    /// What a set notes by itself is no reason to write the table again.
    #[test]
    fn a_set_that_fills_itself_is_still_the_set_we_wrote() {
        let table = |elements: serde_json::Value, flags: &str| {
            let mut listing = serde_json::json!({ "set": { "flags": [flags], "elem": elements } });
            settled(&mut listing);
            listing
        };
        let (one, none) = (serde_json::json!(["fd00::1"]), serde_json::json!([]));
        assert_eq!(
            table(one.clone(), "dynamic"),
            table(none.clone(), "dynamic")
        );
        assert_ne!(table(one, "interval"), table(none, "interval"));
    }

    /// Every segment this node holds is separated, and the one way across —
    /// a routed public address held here — is handed to the firewall.
    #[test]
    fn the_firewall_is_told_every_segment_and_every_routed_address() {
        let net = LocalNet::new("vbr");
        let isolation = net.isolation(&two_tenants(), &two_tenants_ports());
        assert_eq!(isolation.prefix, "vbr");
        assert_eq!(
            isolation.bridges,
            vec![
                net.bridge_for("projects/p1/subnets/front"),
                net.bridge_for("projects/p2/subnets/back"),
            ]
        );
        assert_eq!(
            isolation.routed_public,
            vec!["203.0.113.10".parse::<IpAddr>().unwrap()]
        );
    }

    /// **Nothing bound for another segment is translated.**
    ///
    /// The masquerade excluded only the segment's own bridge, so a frame to
    /// any other tenant's bridge was translated on the way — the far side saw
    /// its own gateway as the source, and its security group judged the node.
    #[test]
    fn nothing_bound_for_another_segment_is_translated() {
        let text = LocalNet::new("vbr").ruleset(&two_tenants());
        assert!(
            text.contains("    ip saddr 10.1.0.0/24 oifname != \"vbr*\" masquerade\n"),
            "{text}"
        );
        assert!(
            text.contains("    ip saddr 10.2.0.0/24 oifname != \"vbr*\" masquerade\n"),
            "{text}"
        );
    }

    /// Where the fixtures for the `local-isolation` VM check live.
    fn fixture(name: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    /// Compare `wanted` with the fixture, or write it when asked to.
    fn matches_fixture(name: &str, wanted: &str) {
        let path = fixture(name);
        if std::env::var_os("VELSTRA_WRITE_FIXTURES").is_some() {
            std::fs::write(&path, wanted).expect("writing the fixture");
            return;
        }
        let held = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
        assert_eq!(
            held,
            wanted,
            "{} is not what this code writes; regenerate it with \
             VELSTRA_WRITE_FIXTURES=1 cargo test -p velstra-cloud-nodeagent --lib \
             segment_isolation, and read the diff before committing it",
            path.display()
        );
    }

    /// **The VM check loads what this code writes, not a copy of it.**
    ///
    /// `checks.local-isolation` puts these rulesets into a real kernel,
    /// between real bridges, and asserts what a guest can and cannot reach.
    /// That proves something only while the files are byte for byte what the
    /// agent would write for the same two tenants, which is what this
    /// compares.
    #[test]
    fn the_vm_check_loads_what_this_code_writes() {
        let net = LocalNet::new("vbr");
        let segments = two_tenants();
        // The bridge names the VM check builds by hand.
        assert_eq!(net.bridge_for("projects/p1/subnets/front"), "vbrfront5ddb");
        assert_eq!(net.bridge_for("projects/p2/subnets/back"), "vbrback8a3f");
        matches_fixture("local-isolation-nat.nft", &net.ruleset(&segments));
        matches_fixture(
            "local-isolation-filter.nft",
            &crate::nftfilter::ruleset(
                &two_tenants_ports(),
                &net.isolation(&segments, &two_tenants_ports()),
            ),
        );
        matches_fixture(
            "local-isolation-antispoof.nft",
            &crate::antispoof::ruleset(
                &bounds(&two_tenants_ports()),
                &taken(&segments, &two_tenants_ports(), &[]),
            ),
        );
    }
}

/// Two subnets on one node whose ranges overlap. Nothing on a cell without a
/// fabric stops two projects from both choosing `10.0.0.0/24`, and on this node
/// both would be a bridge holding the same gateway with the same route.
#[cfg(test)]
mod overlapping_ranges {
    use velstra_cloud_model::{
        meta::{Condition, ConditionStatus, Timestamp, set_condition},
        resources::{Port, Subnet},
    };

    use super::{
        tests::*,
        the_datapath_has_to_take_things_away_too::{bridge, bridge_with},
        *,
    };

    const OURS: &str = "projects/p1/subnets/s";
    const THEIRS: &str = "projects/p2/subnets/s";
    const OUR_PORT: &str = "projects/p1/ports/a";
    const THEIR_PORT: &str = "projects/p2/ports/b";

    /// A port made at `ms` since the epoch, so which one came first is a
    /// fact of the test and not of the clock.
    fn made_at(name: &str, subnet: &str, address: &str, ms: u64) -> (String, Port) {
        let (name, mut port) = port(name, subnet, address);
        port.meta.created_at = Timestamp(ms);
        (name, port)
    }

    fn both_tenants(ours_ms: u64, theirs_ms: u64) -> BTreeMap<String, Port> {
        BTreeMap::from([
            made_at(OUR_PORT, OURS, "10.0.0.5", ours_ms),
            made_at(THEIR_PORT, THEIRS, "10.0.0.5", theirs_ms),
        ])
    }

    fn both_subnets(theirs: &str) -> BTreeMap<String, Subnet> {
        let range = velstra_cloud_model::network::Cidr::parse(theirs).unwrap();
        let first = "10.0.0.1".parse().unwrap();
        let gateway = match range.contains(first) {
            true => first,
            false => range.network(),
        };
        BTreeMap::from([
            subnet(OURS, "10.0.0.0/24", "10.0.0.1"),
            subnet(THEIRS, theirs, &gateway.to_string()),
        ])
    }

    fn both_taps() -> BTreeMap<String, String> {
        BTreeMap::from([
            (OUR_PORT.to_string(), "vta".to_string()),
            (THEIR_PORT.to_string(), "vtb".to_string()),
        ])
    }

    fn laid_out(
        ports: &BTreeMap<String, Port>,
        subnets: &BTreeMap<String, Subnet>,
        standing: &[&str],
    ) -> Layout {
        let standing: BTreeSet<String> = standing.iter().map(|s| s.to_string()).collect();
        layout(
            ports,
            subnets,
            &logical(),
            &both_taps(),
            &[],
            &[],
            &standing,
        )
    }

    /// The first segment for a range is the only one built; the second
    /// tenant's port gets no segment, and is told which of its own ranges.
    #[test]
    fn the_second_subnet_on_a_range_gets_no_segment() {
        let out = laid_out(
            &both_tenants(1_000, 2_000),
            &both_subnets("10.0.0.0/24"),
            &[],
        );

        assert_eq!(out.segments.len(), 1, "{:?}", out.segments);
        assert_eq!(out.segments[0].subnet, OURS);
        assert_eq!(out.segments[0].taps, ["vta"]);
        assert_eq!(
            out.refused,
            BTreeMap::from([(
                THEIR_PORT.to_string(),
                InUse {
                    subnet: THEIRS.to_string(),
                    range: "10.0.0.0/24".to_string(),
                    standing: false,
                    with: With::Segment,
                }
            )])
        );
        // And `segments` — what the bridges, the NAT rule and the firewall are
        // all built from — says the same.
        assert_eq!(
            segments(
                &both_tenants(1_000, 2_000),
                &both_subnets("10.0.0.0/24"),
                &logical(),
                &both_taps(),
                &[],
                &[]
            ),
            out.segments
        );
    }

    /// The segment of a port nobody can judge stands, so a newcomer on the same
    /// range is the one that is refused — even one made earlier.
    #[test]
    fn a_newcomer_is_refused_beside_a_segment_that_is_held() {
        let (ports, subnets) = (both_tenants(2_000, 1_000), both_subnets("10.0.0.0/24"));
        let ours = laid_out(
            &BTreeMap::from([(OUR_PORT.to_string(), ports[OUR_PORT].clone())]),
            &subnets,
            &[],
        );
        let theirs: BTreeMap<String, Port> = ports
            .into_iter()
            .filter(|(name, _)| name == THEIR_PORT)
            .collect();
        let out = layout_beside(
            &theirs,
            &subnets,
            &logical(),
            &both_taps(),
            &[],
            &[],
            &Here {
                standing: &BTreeSet::new(),
                held: &ours.segments,
                networks: Some(&[]),
                kept: &Kept::default(),
            },
        );
        assert_eq!(out.segments, ours.segments);
        assert!(out.refused.contains_key(THEIR_PORT), "{:?}", out.refused);
    }

    /// Not the same range, one inside the other: still one route claimed twice.
    #[test]
    fn a_range_inside_another_is_an_overlap_and_a_range_beside_it_is_not() {
        let nested = laid_out(
            &both_tenants(1_000, 2_000),
            &both_subnets("10.0.0.0/16"),
            &[],
        );
        assert_eq!(nested.segments.len(), 1);
        assert!(nested.refused.contains_key(THEIR_PORT));

        let beside = laid_out(
            &both_tenants(1_000, 2_000),
            &both_subnets("10.0.1.0/24"),
            &[],
        );
        assert_eq!(beside.segments.len(), 2);
        assert!(beside.refused.is_empty());
    }

    fn beside(networks: Option<&[&str]>, standing: &[&str]) -> Layout {
        beside_what_is_kept(networks, &Kept::default(), standing)
    }

    fn beside_what_is_kept(networks: Option<&[&str]>, kept: &Kept, standing: &[&str]) -> Layout {
        let networks: Option<Vec<On>> = networks.map(|networks| {
            let on = |range: &&str| On {
                interface: "eth0".into(),
                range: Cidr::parse(range).unwrap(),
            };
            networks.iter().map(on).collect()
        });
        let standing: BTreeSet<String> = standing.iter().map(|s| s.to_string()).collect();
        layout_beside(
            &both_tenants(1_000, 2_000),
            &both_subnets("10.0.0.128/25"),
            &logical(),
            &both_taps(),
            &[],
            &[],
            &Here {
                standing: &standing,
                held: &[],
                networks: networks.as_deref(),
                kept,
            },
        )
    }

    fn built(out: &Layout) -> Vec<&str> {
        out.segments.iter().map(|s| s.subnet.as_str()).collect()
    }

    /// Ours has `10.0.0.0/24` and is older, theirs `10.0.0.128/25`. What is refused for
    /// the node's sake keeps no range from the other.
    #[test]
    fn a_newcomer_on_a_network_of_the_node_gets_no_segment() {
        let out = beside(Some(&["10.0.0.7/32"]), &[]);
        assert_eq!(built(&out), [THEIRS]);
        let ours = &out.refused[OUR_PORT];
        assert!(!ours.standing);
        assert_eq!(ours.reason(), RANGE_ON_NODE);
        let said = ours.message();
        for part in ["10.0.0.0/24", "10.0.0.7/32", "eth0", "no network here"] {
            assert!(said.contains(part), "{said}");
        }
        assert!(!out.refused.contains_key(THEIR_PORT));

        assert!(beside(Some(&["10.0.0.1/8"]), &[]).segments.is_empty());
        assert_eq!(
            built(&beside(Some(&["10.0.1.2/24", "fd00::1/64"]), &[])),
            [OURS]
        );
    }

    /// The store behind a router, and a range the cell gives to nobody.
    #[test]
    fn a_newcomer_on_what_the_node_keeps_free_gets_no_segment() {
        let store = ("10.0.0.7".parse().unwrap(), "etcd-1:2379".to_string());
        let needed = Kept {
            needed: vec![store],
            ..Default::default()
        };
        let out = beside_what_is_kept(Some(&[]), &needed, &[]);
        assert_eq!(built(&out), [THEIRS]);
        let ours = &out.refused[OUR_PORT];
        assert_eq!(ours.reason(), RANGE_ON_NODE);
        for part in ["10.0.0.0/24", "10.0.0.7", "etcd-1:2379", "no network here"] {
            assert!(ours.message().contains(part), "{}", ours.message());
        }
        let out = beside_what_is_kept(Some(&[]), &needed, &[OURS]);
        assert_eq!(built(&out), [OURS], "what has guests stays");
        assert!(out.refused[OUR_PORT].standing);

        let reserved = Kept {
            reserved: vec![Cidr::parse("10.0.0.0/8").unwrap()],
            ..Default::default()
        };
        let out = beside_what_is_kept(Some(&[]), &reserved, &[]);
        assert!(built(&out).is_empty());
        assert_eq!(out.refused[THEIR_PORT].reason(), RANGE_RESERVED);
    }

    /// One that has guests goes on as it is, and says so.
    #[test]
    fn a_segment_that_is_up_stays_on_a_network_the_node_gets_later() {
        let out = beside(Some(&["10.0.0.7/24"]), &[OURS]);
        assert_eq!(built(&out), [OURS]);
        assert!(out.refused[OUR_PORT].standing);
        assert_eq!(out.refused[OUR_PORT].reason(), RANGE_ON_NODE);
        assert!(!out.refused[THEIR_PORT].standing);
    }

    #[test]
    fn nothing_new_is_set_up_while_the_networks_of_the_node_are_not_known() {
        let out = beside(None, &[THEIRS]);
        assert_eq!(built(&out), [THEIRS]);
        assert_eq!(out.refused.len(), 1, "what is up is not in doubt");
        assert_eq!(out.refused[OUR_PORT].reason(), NODE_NETWORKS_UNKNOWN);
        assert!(!out.refused[OUR_PORT].standing);
    }

    /// The tenant already on the node keeps its segment, whatever arrives.
    /// A guest moved here whose port happens to be older must not take the
    /// range from the one whose bridge is up — that would be one tenant
    /// turning another's network off by arriving.
    #[test]
    fn a_segment_already_up_keeps_its_range_against_an_older_arrival() {
        // Theirs is older, ours is the one standing.
        let out = laid_out(
            &both_tenants(2_000, 1_000),
            &both_subnets("10.0.0.0/24"),
            &[OURS],
        );
        assert_eq!(out.segments.len(), 1);
        assert_eq!(out.segments[0].subnet, OURS);
        assert!(out.refused.contains_key(THEIR_PORT));
        assert!(!out.refused.contains_key(OUR_PORT));
    }

    /// After a reboot no bridge is up, so standing says nothing. A subnet this
    /// node already refused stays refused, rather than the range going to
    /// whichever port is older this time.
    #[test]
    fn a_port_refused_before_stays_refused_when_nothing_is_up() {
        let mut ports = both_tenants(2_000, 1_000);
        let theirs = ports.get_mut(THEIR_PORT).unwrap();
        set_condition(
            &mut theirs.status.conditions,
            Condition::new("Ready", ConditionStatus::False, RANGE_IN_USE, "", 1),
        );
        let out = laid_out(&ports, &both_subnets("10.0.0.0/24"), &[]);
        assert_eq!(out.segments[0].subnet, OURS);
        assert!(out.refused.contains_key(THEIR_PORT));
    }

    /// With neither up nor refused before, the oldest port decides, and the
    /// answer does not depend on the order the names sort in.
    #[test]
    fn otherwise_the_oldest_port_wins() {
        let out = laid_out(
            &both_tenants(2_000, 1_000),
            &both_subnets("10.0.0.0/24"),
            &[],
        );
        assert_eq!(out.segments[0].subnet, THEIRS);
        assert!(out.refused.contains_key(OUR_PORT));
    }

    /// A refused subnet's routed public address is not held here either: the
    /// next hop and the host route belong to a segment, and it has none.
    #[test]
    fn a_refused_subnet_gets_no_routed_address() {
        let mut fip = velstra_cloud_model::resources::FloatingIp::new(
            meta("projects/p2/floating-ips/f"),
            Default::default(),
            Default::default(),
        );
        fip.spec.port = THEIR_PORT.to_string();
        fip.spec.address = Some("203.0.113.10".to_string());
        fip.spec.delivery = velstra_cloud_model::public::Delivery::Routed;
        let out = layout(
            &both_tenants(1_000, 2_000),
            &both_subnets("10.0.0.0/24"),
            &logical(),
            &both_taps(),
            &[],
            &[fip],
            &BTreeSet::new(),
        );
        assert_eq!(out.segments.len(), 1);
        assert!(out.segments[0].public.is_empty(), "{:?}", out.segments);
    }

    /// A node that carried both subnets before the refusal existed has both
    /// bridges up. Neither is taken down — either would be a working tenant
    /// network turned off — but the one that would have lost is reported.
    #[test]
    fn two_segments_already_up_both_stay_and_the_later_one_is_reported() {
        let out = laid_out(
            &both_tenants(1_000, 2_000),
            &both_subnets("10.0.0.0/24"),
            &[OURS, THEIRS],
        );
        let built: Vec<&str> = out.segments.iter().map(|s| s.subnet.as_str()).collect();
        assert_eq!(built, [OURS, THEIRS]);
        assert_eq!(
            out.refused,
            BTreeMap::from([(
                THEIR_PORT.to_string(),
                InUse {
                    subnet: THEIRS.to_string(),
                    range: "10.0.0.0/24".to_string(),
                    standing: true,
                    with: With::Segment,
                }
            )])
        );
        // With the bridges left as they are, nothing wants either removed.
        let net = net();
        let observed = [
            bridge_with(&net.bridge_for(OURS), &["10.0.0.1/24"], &["vta"]),
            bridge_with(&net.bridge_for(THEIRS), &["10.0.0.1/24"], &["vtb"]),
        ];
        assert!(net.removals(&out.segments, &observed).is_empty());

        // A third arrival on the same range is still refused outright.
        let mut ports = both_tenants(1_000, 2_000);
        ports.insert(
            "projects/p3/ports/c".to_string(),
            made_at(
                "projects/p3/ports/c",
                "projects/p3/subnets/s",
                "10.0.0.5",
                500,
            )
            .1,
        );
        let mut subnets = both_subnets("10.0.0.0/24");
        subnets.insert(
            "projects/p3/subnets/s".to_string(),
            subnet("projects/p3/subnets/s", "10.0.0.0/24", "10.0.0.1").1,
        );
        let mut taps = both_taps();
        taps.insert("projects/p3/ports/c".to_string(), "vtc".to_string());
        let standing: BTreeSet<String> = [OURS.to_string(), THEIRS.to_string()].into();
        let out = layout(&ports, &subnets, &logical(), &taps, &[], &[], &standing);
        assert_eq!(out.segments.len(), 2, "{:?}", out.segments);
        assert!(!out.refused["projects/p3/ports/c"].standing);
    }

    /// Standing means a bridge with a guest on it. An empty one left behind
    /// is not a tenant's network, and must not keep a range for nobody.
    #[test]
    fn only_a_bridge_with_a_guest_on_it_is_standing() {
        let net = net();
        let ours = net.bridge_for(OURS);
        let theirs = net.bridge_for(THEIRS);
        let observed = [
            bridge_with(&ours, &["10.0.0.1/24"], &["vta"]),
            bridge(&theirs, &["10.0.0.1/24"]),
        ];
        let subnets = [OURS.to_string(), THEIRS.to_string()];
        assert_eq!(
            net.standing(&subnets, &observed),
            BTreeSet::from([OURS.to_string()])
        );
    }
}
