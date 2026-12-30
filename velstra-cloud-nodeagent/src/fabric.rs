//! Programming a port on the Velstra fabric.
//!
//! [`crate::datapath::TapDatapath`] gives a guest a wire and enforces nothing —
//! it refuses a port that carries security groups rather than reporting rules it
//! does not apply. This is the other half: the same tap, plus a port on the
//! fabric's overlay with the tenant's rules actually programmed into it.
//!
//! ## What it does, in the order it has to happen
//!
//! 1. **The tap**, by delegating to [`TapDatapath`]. The fabric does not create
//!    it: `CreatePortRequest.tap` names a device that must already be on the
//!    host, and both VMM backends name the same device on their command line.
//! 2. **The rules**, as a security group named after the port. One group per
//!    port rather than one per *cloud* group, because a cloud port's allowances
//!    are the union of its groups resolved against who currently holds which
//!    address — that union belongs to the port and to nothing else.
//! 3. **The port**, with the VNI of its network, its address and the MAC the
//!    platform allocated, bound to that group.
//!
//! ## Restating, not creating
//!
//! Every pass says the whole thing again. That is not waste: a port's allowances
//! change whenever a member of a group it names gains or loses an address, and
//! nothing tells this node which of those happened. Fabric's `AddSecurityGroup`
//! replaces a group of the same name, and its policy id comes from the name, so
//! a restatement lands under the id the data plane is already using — ports stay
//! bound and there is no window. (It used to refuse a duplicate name, which made
//! "these are the rules now" inexpressible; that is why it does not any more.)
//!
//! ## What it refuses
//!
//! Fabric's rule key is `(policy, protocol, destination port, source)`, with a
//! single port and a single protocol. Two shapes a cloud rule can take have no
//! encoding there:
//!
//! * **any port** — `tcp` with no port range, which is what "allow all TCP from
//!   these members" compiles to; and
//! * **any protocol** — [`Protocol::Any`], which is what the default
//!   "everything, within this group" rule compiles to.
//!
//! Both are **refused with a sentence naming the rule**, and the port is not
//! programmed. The alternative was to drop the rule and program the rest, which
//! is a port reporting its groups in force while the widest of them silently
//! does nothing — the exact failure this whole file exists to end. A port range
//! is expanded when it is small enough to expand and refused when it is not,
//! because sixty-five thousand rules is not an encoding either.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv4Addr,
    process::Stdio,
    sync::Arc,
};

use async_trait::async_trait;
use tokio::process::Command;
/// The fabric's contract, from the one crate that owns it.
///
/// Re-exported rather than generated here: a controller mirrors networks to the
/// same fabric, and two vendored copies of one schema drift in ways that show
/// up as a field quietly meaning something different on one side.
pub use velstra_cloud_fabric::pb;
use velstra_cloud_model::{
    network::Cidr,
    resources::{NetworkSpec, PortSpec},
    security::{Direction, Protocol, ResolvedRule},
};

use crate::{
    datapath::TapDatapath,
    fabric_agent::{FabricAgent, Wanted},
    host::{Datapath, HostError, ProgrammedPort, Result},
    keeping::Keeping,
};

/// The widest port range this will expand into individual rules.
///
/// A range is expanded because fabric's rule key holds one port. Sixty-four is
/// where "expand it" stops being an encoding and starts being a denial of
/// service against the control plane — and a range wider than that is almost
/// always somebody meaning "any", which has its own answer above.
const MAX_EXPANDED_PORTS: u32 = 64;

/// Route attributes used only for the node-local metadata return path. A tap
/// name alone is not proof that a route belongs to this agent: an operator may
/// have created one on the same device. The metric plus a private protocol
/// number let reconciliation adopt its own routes after a restart and leave
/// foreign routes untouched during teardown.
pub const METADATA_ROUTE_PROTOCOL: u32 = 222;
pub const METADATA_ROUTE_METRIC: u32 = 51986;

#[derive(Clone, Debug, PartialEq, Eq)]
struct HostRoute {
    device: String,
    owned: bool,
}

/// Where this machine's overlay traffic enters and leaves it.
///
/// Stated rather than guessed at, for the same reason `--migration-address` is:
/// nothing on a machine can tell which of its addresses its peers route to, and
/// a control plane that picked one would be picking wrong on every host with
/// more than one interface.
#[derive(Clone, Debug)]
pub struct Underlay {
    /// The VTEP address other hosts send this one's encapsulated frames to.
    pub vtep: String,
    /// The interface that address is on.
    pub iface: String,
    /// Its hardware address, read from the machine rather than configured — it
    /// is a fact about the interface, and asking an operator to repeat it is
    /// asking them to get it wrong.
    pub mac: String,
    /// Its MTU, read the same way and for the same reason.
    ///
    /// It matters more than it looks. The fabric derives the overlay MTU and
    /// the MSS clamp from this, and it reads an absent one as 1500 — so a node
    /// on a 1450-byte underlay (which is every guest-in-a-guest cloud) was
    /// clamping to a size its own path cannot carry. The symptom is not a
    /// broken network: it is large transfers that hang on some paths, because
    /// PMTUD's ICMP is filtered almost everywhere, which is the whole reason
    /// the clamp exists.
    pub mtu: u32,
    /// This host's SRv6 locator as `prefix/len`, or `None` to stay on VXLAN.
    ///
    /// Stated, never read: unlike the MAC and the MTU, a locator is not a fact
    /// about the interface. It is a slice of the operator's IPv6 address plan
    /// that has to be routable in the underlay and unique per host, and a node
    /// that invented one would build an overlay nothing routes to.
    ///
    /// Its presence is also what selects the wire family — there is no separate
    /// encapsulation flag, because the two could then disagree, and a host whose
    /// declared format and locator disagree is refused by the fabric anyway.
    pub srv6_locator: Option<String>,
}

impl Underlay {
    /// Put this host on the SRv6 wire family, or leave it on VXLAN for `None`.
    pub fn with_srv6_locator(mut self, locator: Option<String>) -> Self {
        self.srv6_locator = locator;
        self
    }

    /// Read the interface's MAC and MTU, so only the address and the name are
    /// stated.
    pub fn read(vtep: &str, iface: &str) -> Result<Self> {
        let mac = Self::sysfs(iface, "address")?;
        // Refused rather than guessed. Falling back to 1500 here would be this
        // agent *asserting* an MTU it did not read, and the assertion travels:
        // the fabric clamps to it and the guests live with the result.
        let mtu = Self::sysfs(iface, "mtu")?.parse::<u32>().map_err(|e| {
            HostError::failed(format!("{iface} reports an MTU that is not a number: {e}"))
        })?;
        Ok(Self {
            vtep: vtep.to_string(),
            iface: iface.to_string(),
            mac,
            mtu,
            // Not readable from the machine — see the field. `with_srv6_locator`
            // is how a caller states one.
            srv6_locator: None,
        })
    }

    fn sysfs(iface: &str, what: &str) -> Result<String> {
        let path = format!("/sys/class/net/{iface}/{what}");
        Ok(std::fs::read_to_string(&path)
            .map_err(|e| {
                HostError::failed(format!(
                    "{iface} is meant to carry this host's overlay traffic and {path} cannot be \
                     read: {e}"
                ))
            })?
            .trim()
            .to_string())
    }
}

pub struct FabricDatapath {
    /// The tap half, unchanged. A port needs a device before it can be a port.
    taps: TapDatapath,
    /// `http://host:port` of the fabric orchestrator.
    endpoint: String,
    /// What this node calls itself to fabric — its host id, which is the same
    /// name the cloud knows it by so that one machine is one identity.
    host: String,
    underlay: Underlay,
    /// Whether this host has been declared to the fabric in this process's life.
    ///
    /// Not a cache of what the fabric knows — this crate does not remember what
    /// it did — but a note that the declaration has been *made*. A host is a
    /// fact about this machine and nobody else can state it; restating it on
    /// every port would be a round trip per port to say something that has not
    /// changed since the process started.
    declared: std::sync::atomic::AtomicBool,
    /// What the fabric said its groups held, as of the last [`Datapath::observe`].
    ///
    /// Not a record of what this process programmed — that would be the thing
    /// this crate refuses to keep, and it would go on claiming a port was
    /// current after somebody changed it out from under the platform. It is the
    /// *fabric's* answer, thrown away and asked for again on every pass, and it
    /// lives here only because [`Datapath::agrees`] is asked the question
    /// outside the call that can go and ask.
    fabric_rules: std::sync::Mutex<BTreeMap<String, pb::SecurityGroupInfo>>,
    /// The ports with a tap here that the fabric does not have on this host.
    left_over: std::sync::Mutex<BTreeSet<String>>,
    /// What this node keeps free of guests. The agent looks at it anew with every pass.
    keeping: Arc<Keeping>,
    /// Who says whether a port is filtered. Without one a tap is set up when it
    /// is made.
    agent: Option<FabricAgent>,
}

impl FabricDatapath {
    /// Set a new port up only once `agent` says that it is filtered.
    pub fn asking(mut self, agent: FabricAgent) -> Self {
        self.taps = self.taps.left_down();
        self.agent = Some(agent);
        self
    }

    /// Set a tap up if it is down and may go up. One that is up is left alone.
    async fn set_up(&self, tap: &str, wanted: Wanted, is_new: bool) -> Result<()> {
        let Some(agent) = &self.agent else {
            return Ok(());
        };
        if !self.taps.down().await?.contains(tap) {
            return Ok(());
        }
        agent.vouches_for(tap, wanted, is_new).await?;
        self.taps.set_up(tap).await
    }

    /// XDP redirects an encapsulated frame before the host can complete a
    /// TAP's partial checksum or segment a large packet. Both directions of
    /// a TCP connection need this setting, including a migration receiver.
    async fn configure_tap_offloads(tap: &str) -> Result<()> {
        let output = Command::new("ethtool")
            .args(["-K", tap, "tx", "off", "tso", "off", "gso", "off"])
            .output()
            .await
            .map_err(|e| HostError::failed(format!("configuring fabric tap {tap}: {e}")))?;
        if !output.status.success() {
            return Err(HostError::failed(format!(
                "configuring fabric tap {tap} offloads: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    fn guest_v4(address: &str) -> Option<Ipv4Addr> {
        address.split('/').next()?.parse().ok()
    }

    async fn metadata_route(ip: Ipv4Addr) -> Result<Option<HostRoute>> {
        let output = Command::new("ip")
            .args([
                "-N",
                "-j",
                "-4",
                "route",
                "show",
                "exact",
                &format!("{ip}/32"),
            ])
            .stdout(Stdio::piped())
            .output()
            .await
            .map_err(|e| {
                HostError::failed(format!("checking metadata return route for {ip}: {e}"))
            })?;
        if !output.status.success() {
            return Err(HostError::failed(format!(
                "checking metadata return route for {ip}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(Self::host_route_claims(&String::from_utf8_lossy(&output.stdout))?.remove(&ip))
    }

    fn conflicts_with_host_route(route: &str, tap: &str) -> bool {
        let words: Vec<_> = route.split_whitespace().collect();
        if words.first() == Some(&"local") {
            return true;
        }
        let device = words.windows(2).find(|w| w[0] == "dev").map(|w| w[1]);
        device != Some(tap) && !words.contains(&"via")
    }

    fn has_nondefault_host_route(routes: &str) -> Result<bool> {
        let rows: Vec<serde_json::Value> = serde_json::from_str(routes)
            .map_err(|e| HostError::failed(format!("decoding host routes: {e}")))?;
        Ok(rows
            .iter()
            .any(|route| route.get("dst").and_then(serde_json::Value::as_str) != Some("default")))
    }

    fn no_covering_host_route(routes: &str) -> Result<bool> {
        let rows: Vec<serde_json::Value> = serde_json::from_str(routes)
            .map_err(|e| HostError::failed(format!("decoding all-table host route lookup: {e}")))?;
        // Only positive absence authorizes allocation after route-get fails.
        // Do not interpret malformed data, a default, blackhole, local route,
        // or a route in another table as an unused address.
        Ok(rows.is_empty())
    }

    fn host_route_claims(routes: &str) -> Result<BTreeMap<Ipv4Addr, HostRoute>> {
        let rows: Vec<serde_json::Value> = serde_json::from_str(routes)
            .map_err(|e| HostError::failed(format!("decoding host routes: {e}")))?;
        let mut claims: BTreeMap<Ipv4Addr, HostRoute> = BTreeMap::new();
        for row in rows {
            let Some(dst) = row.get("dst").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let (address, prefix) = dst.split_once('/').unwrap_or((dst, "32"));
            if prefix != "32" {
                continue;
            }
            let (Ok(address), Some(device)) = (
                address.parse::<Ipv4Addr>(),
                row.get("dev").and_then(serde_json::Value::as_str),
            ) else {
                continue;
            };
            let owned = row
                .get("protocol")
                .and_then(serde_json::Value::as_str)
                .and_then(|value| value.parse::<u32>().ok())
                == Some(METADATA_ROUTE_PROTOCOL)
                && row.get("metric").and_then(serde_json::Value::as_u64)
                    == Some(u64::from(METADATA_ROUTE_METRIC));
            if let Some(previous) = claims.get_mut(&address) {
                // Two equal destinations, even if one is ours, are ambiguous.
                previous.owned = false;
            } else {
                claims.insert(
                    address,
                    HostRoute {
                        device: device.to_string(),
                        owned,
                    },
                );
            }
        }
        Ok(claims)
    }

    async fn observed_host_routes() -> Result<BTreeMap<Ipv4Addr, HostRoute>> {
        let output = Command::new("ip")
            .args(["-N", "-j", "-4", "route", "show", "table", "main"])
            .output()
            .await
            .map_err(|e| HostError::failed(format!("observing host routes: {e}")))?;
        if !output.status.success() {
            return Err(HostError::failed(format!(
                "observing host routes: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Self::host_route_claims(&String::from_utf8_lossy(&output.stdout))
    }

    async fn check_host_route(ip: Ipv4Addr, tap: &str) -> Result<()> {
        let output = Command::new("ip")
            .args(["-4", "route", "get", &ip.to_string()])
            .output()
            .await
            .map_err(|e| HostError::failed(format!("checking host route for {ip}: {e}")))?;
        if !output.status.success() {
            // On a clean isolated host there may be no default route at all.
            // route-get then reports ENETUNREACH, not an ownership conflict.
            // Establish absence independently, including local/policy tables;
            // never classify an arbitrary command error as a free address.
            let covering = Command::new("ip")
                .args([
                    "-j",
                    "-4",
                    "route",
                    "show",
                    "table",
                    "all",
                    "match",
                    &format!("{ip}/32"),
                ])
                .output()
                .await
                .map_err(|e| {
                    HostError::failed(format!("checking all host route tables for {ip}: {e}"))
                })?;
            if covering.status.success()
                && Self::no_covering_host_route(&String::from_utf8_lossy(&covering.stdout))?
            {
                return Ok(());
            }
            return Err(HostError::failed(format!(
                "checking host route for {ip}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        let route = String::from_utf8_lossy(&output.stdout);
        if Self::conflicts_with_host_route(&route, tap) {
            return Err(HostError::failed(format!(
                "guest address {ip} would replace a host-local or directly connected route"
            )));
        }
        let output = Command::new("ip")
            .args(["-j", "-4", "route", "show", "match", &format!("{ip}/32")])
            .output()
            .await
            .map_err(|e| HostError::failed(format!("checking routed prefixes for {ip}: {e}")))?;
        if !output.status.success() {
            return Err(HostError::failed(format!(
                "checking routed prefixes for {ip}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        if Self::has_nondefault_host_route(&String::from_utf8_lossy(&output.stdout))? {
            return Err(HostError::failed(format!(
                "guest address {ip} would replace an existing host route"
            )));
        }
        Ok(())
    }

    async fn ensure_metadata_route(ip: Ipv4Addr, tap: &str) -> Result<()> {
        match Self::metadata_route(ip).await? {
            Some(existing) if existing.owned && existing.device == tap => return Ok(()),
            Some(existing) => {
                return Err(HostError::failed(format!(
                    "metadata return route for {ip} is not owned by this port (device {}); overlapping guest addresses on one host require network isolation",
                    existing.device
                )));
            }
            None => {}
        }
        Self::check_host_route(ip, tap).await?;
        let output = Command::new("ip")
            .args([
                "-4",
                "route",
                "add",
                &format!("{ip}/32"),
                "dev",
                tap,
                "proto",
                &METADATA_ROUTE_PROTOCOL.to_string(),
                "metric",
                &METADATA_ROUTE_METRIC.to_string(),
            ])
            .output()
            .await
            .map_err(|e| {
                HostError::failed(format!("installing metadata return route for {ip}: {e}"))
            })?;
        if !output.status.success() {
            return Err(HostError::failed(format!(
                "installing metadata return route for {ip}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(())
    }

    async fn remove_metadata_route(ip: Ipv4Addr, tap: &str) -> Result<()> {
        if !Self::metadata_route(ip)
            .await?
            .is_some_and(|route| route.owned && route.device == tap)
        {
            return Ok(());
        }
        let output = Command::new("ip")
            .args([
                "-4",
                "route",
                "del",
                &format!("{ip}/32"),
                "dev",
                tap,
                "proto",
                &METADATA_ROUTE_PROTOCOL.to_string(),
                "metric",
                &METADATA_ROUTE_METRIC.to_string(),
            ])
            .output()
            .await
            .map_err(|e| {
                HostError::failed(format!("removing metadata return route for {ip}: {e}"))
            })?;
        if !output.status.success() {
            return Err(HostError::failed(format!(
                "removing metadata return route for {ip}: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(())
    }

    pub fn new(taps: TapDatapath, endpoint: &str, host: &str, underlay: Underlay) -> Self {
        Self {
            taps,
            endpoint: endpoint.trim_end_matches('/').to_string(),
            host: host.to_string(),
            underlay,
            declared: std::sync::atomic::AtomicBool::new(false),
            fabric_rules: std::sync::Mutex::new(BTreeMap::new()),
            left_over: std::sync::Mutex::default(),
            keeping: Arc::default(),
            agent: None,
        }
    }

    /// Give no guest one of these addresses.
    pub fn keeping_free(mut self, keeping: Arc<Keeping>) -> Self {
        self.keeping = keeping;
        self
    }

    /// Whether a guest here may have this address: the route to it would be closer than
    /// whatever leads there now. One this port has already stays with it.
    async fn check_address(&self, ip: Ipv4Addr, tap: &str) -> Result<()> {
        match Self::metadata_route(ip).await? {
            Some(existing) if existing.owned && existing.device == tap => return Ok(()),
            Some(existing) => {
                return Err(HostError::failed(format!(
                    "guest address {ip} has a route not owned by this port (device {}); overlapping guest addresses on one host require network isolation",
                    existing.device
                )));
            }
            None => {}
        }
        if let Some(with) = self.keeping.now().in_the_way_of(&Cidr::host(ip.into())) {
            // A tenant reads the error.
            tracing::warn!(%ip, ?with, "no guest gets this address here");
            return Err(HostError::failed(format!(
                "guest address {ip} is one this node needs itself, or in a range this cell gives to no guest. Give the subnet another range"
            )));
        }
        Self::check_host_route(ip, tap).await
    }

    /// Tell the fabric this machine exists, once per process.
    ///
    /// The node states it because the node is the only thing that knows it: its
    /// id, the address its peers reach it at, and the interface that address is
    /// on. A controller doing it would be guessing at all three.
    async fn declare_host(
        &self,
        client: &mut pb::velstra_orchestrator_client::VelstraOrchestratorClient<
            tonic::transport::Channel,
        >,
    ) -> Result<()> {
        use std::sync::atomic::Ordering;
        if self.declared.load(Ordering::SeqCst) {
            return Ok(());
        }
        client
            .add_host(pb::HostSpec {
                id: self.host.clone(),
                vtep: self.underlay.vtep.clone(),
                underlay_iface: self.underlay.iface.clone(),
                underlay_mac: self.underlay.mac.clone(),
                // The wire family follows the locator rather than being its own
                // flag: two fields can disagree, and the fabric refuses that
                // disagreement, so a node with a locator would have to remember to
                // set both or be rejected for a reason it did not cause. With no
                // locator this stays at the fabric's default (VXLAN), which is
                // what every existing deployment already runs.
                encap: match self.underlay.srv6_locator {
                    Some(_) => pb::Encap::Srv6 as i32,
                    None => pb::Encap::Vxlan as i32,
                },
                srv6_locator: self.underlay.srv6_locator.clone().unwrap_or_default(),
                // The fabric's own default for the port: this agent has no opinion
                // about it, and inventing one would be a per-host disagreement
                // nobody asked for.
                udp_port: 0,
                // Read from the interface, not left at the wire's 0 — which
                // fabric reads as 1500 whatever the interface actually is.
                underlay_mtu: self.underlay.mtu,
            })
            .await
            .map_err(|e| HostError::failed(format!("declaring this host to the fabric: {e}")))?;
        self.declared.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn client(
        &self,
    ) -> Result<pb::velstra_orchestrator_client::VelstraOrchestratorClient<tonic::transport::Channel>>
    {
        velstra_cloud_fabric::connect(&self.endpoint)
            .await
            .map_err(|e| {
                HostError::failed(format!("reaching the fabric at {}: {e}", self.endpoint))
            })
    }

    /// The fabric security group carrying one cloud port's allowances.
    ///
    /// Named after the port, because that is what the union of its groups
    /// belongs to. Fabric derives the policy id from this name, so the name must
    /// be stable for the life of the port — which a resource name is.
    fn group_for(port: &str) -> String {
        format!("cloud:{port}")
    }

    /// What the fabric currently holds, by group name.
    ///
    /// One call for the whole node rather than one per port: the answer is a
    /// property of the fabric, and asking it once per carried port would be the
    /// same answer fetched many times.
    async fn groups_in_fabric(&self) -> Result<BTreeMap<String, pb::SecurityGroupInfo>> {
        let mut client = self.client().await?;
        let listed = client
            .list_security_groups(pb::ListSecurityGroupsRequest {})
            .await
            .map_err(|e| HostError::failed(format!("listing the fabric's groups: {e}")))?
            .into_inner();
        Ok(listed
            .groups
            .into_iter()
            .map(|g| (g.name.clone(), g))
            .collect())
    }
}

/// One cloud allowance, as rules fabric can key.
///
/// Returns the rules or a sentence saying why this one cannot be expressed. The
/// sentence goes on the Port, where somebody is already looking.
pub fn translate(rule: &ResolvedRule) -> std::result::Result<Vec<pb::PortRule>, String> {
    let proto = match rule.protocol {
        Protocol::Tcp => pb::Proto::Tcp,
        Protocol::Udp => pb::Proto::Udp,
        Protocol::Icmp => pb::Proto::Icmp,
        // The default intra-group rule compiles to this, so it is the one most
        // worth naming precisely rather than approximating.
        Protocol::Any => {
            return Err(
                "names every protocol, and the fabric keys a rule on one. Split it into tcp, \
                 udp and icmp, or say which protocol you meant"
                    .into(),
            );
        }
    };

    // Two things follow from the direction, and they are not the same thing.
    //
    // Which *end* the address constrains: an ingress rule says where a packet
    // came from, an egress rule where it is going. The fabric ranks one address
    // dimension per rule and refuses one carrying both, which is exactly the
    // shape a cloud rule has.
    //
    // And which *hook* the rule applies at. Without that, an ingress allowance
    // would also admit the same traffic outbound — a rule matching more than it
    // says, which is the one direction a firewall must never be wrong in.
    // Fabric names hooks from the interface's point of view. On a guest tap,
    // guest ingress is TC egress, while guest egress is XDP ingress.
    let (src, dst, direction) = match rule.direction {
        Direction::Ingress => (rule.remote.clone(), String::new(), "out"),
        Direction::Egress => (String::new(), rule.remote.clone(), "in"),
    };

    let ports: Vec<u32> = match rule.ports {
        None if rule.protocol.has_ports() => {
            return Err(format!(
                "allows every {:?} port, and the fabric keys a rule on one. Name a port or a \
                 range of at most {MAX_EXPANDED_PORTS}",
                rule.protocol
            ));
        }
        // A protocol with no ports is keyed at port 0, which is what the fabric
        // already does for ICMP.
        None => vec![0],
        Some(range) => {
            let width = u32::from(range.to) - u32::from(range.from) + 1;
            if width > MAX_EXPANDED_PORTS {
                return Err(format!(
                    "spans {width} ports ({}-{}), and the fabric keys a rule on one. At most \
                     {MAX_EXPANDED_PORTS} are expanded into rules",
                    range.from, range.to
                ));
            }
            (u32::from(range.from)..=u32::from(range.to)).collect()
        }
    };

    Ok(ports
        .into_iter()
        .map(|port| pb::PortRule {
            // Effective rules have no individual resource ID. Their semantic
            // key remains stable when another allowance is inserted or removed.
            name: format!(
                "cloud:{direction}:{}:{port}:{}",
                proto.as_str_name(),
                rule.remote
            ),
            proto: proto as i32,
            port,
            action: pb::Action::Pass as i32,
            log: false,
            src: src.clone(),
            dst: dst.clone(),
            limit: 0,
            burst: 0,
            icmp_type: 0,
            // Both families: a cloud rule's remote is a prefix, and which family
            // it is is already in the prefix. Constraining it here as well would
            // be saying the same thing twice and getting it wrong once.
            family: String::new(),
            direction: direction.to_string(),
            // Every interface the policy covers, which for a per-port group is
            // that port's own tap.
            in_interface: String::new(),
            // A cloud security-group rule has no sender-hardware-address form.
            // It says "this remote prefix may reach this port", and a MAC is not
            // routable, so a rule carrying one could only ever match traffic
            // from the same segment — which the port binding already governs by
            // identity. Left empty rather than filled with the port's own MAC:
            // that would read as a constraint and enforce a tautology.
            src_mac: String::new(),
        })
        .collect())
}

/// Everything a port's allowances come to, or the first one that cannot be said.
/// Whether two sets of fabric rules are the same set.
///
/// Sorted copies rather than a `HashSet`, because `pb::PortRule` is generated
/// and carries no `Hash`; and as a *set* rather than a sequence because nothing
/// promises an order at either end — `translate` emits one rule per port of a
/// range, and the fabric reports what it has in whatever order it has it.
fn same_rules(a: &[pb::PortRule], b: &[pb::PortRule]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    // Destructured with **no** `..`, and that is the whole guard. Every field
    // has to appear or this does not compile — because a comparison that
    // skipped one would call two different rules the same, and a port would go
    // on carrying something nobody asked for while this said it agreed.
    //
    // The proto has already shipped that failure once: `src_mac` was added to
    // the message and not to the code that consumed it, and an operator
    // quarantining a device got a green apply and an empty rule table. Field
    // access spelled the same list out and would have compiled just as happily
    // without the new one.
    //
    // A string rather than a tuple because a tuple of this width has no `Ord`,
    // and the generated type has no `Hash`.
    let key = |r: &pb::PortRule| {
        let pb::PortRule {
            name,
            proto,
            port,
            action,
            log,
            src,
            dst,
            limit,
            burst,
            icmp_type,
            family,
            direction,
            in_interface,
            src_mac,
        } = r;
        format!(
            "{name}|{proto}|{port}|{action}|{log}|{src}|{dst}|{limit}|{burst}|{icmp_type}|{family}|\
             {direction}|{in_interface}|{src_mac}"
        )
    };
    let mut a: Vec<_> = a.iter().map(key).collect();
    let mut b: Vec<_> = b.iter().map(key).collect();
    a.sort();
    b.sort();
    a == b
}

fn translate_all(rules: &[ResolvedRule]) -> Result<Vec<pb::PortRule>> {
    // The guest needs DHCP before it has an address. This is the only
    // unsolicited host-to-guest exception to default-deny ingress.
    let mut out = vec![pb::PortRule {
        name: "cloud:dhcp-reply".into(),
        proto: pb::Proto::Udp as i32,
        port: 68,
        action: pb::Action::Pass as i32,
        log: false,
        src: String::new(),
        dst: String::new(),
        limit: 0,
        burst: 0,
        icmp_type: 0,
        family: "ipv4".into(),
        direction: "out".into(),
        in_interface: String::new(),
        src_mac: String::new(),
    }];
    for rule in rules {
        match translate(rule) {
            Ok(mut some) => out.append(&mut some),
            // Refused whole rather than dropping the rule and programming the
            // rest: a port reporting its groups in force while the widest of
            // them silently does nothing is the failure this exists to end.
            Err(why) => {
                return Err(HostError::failed(format!(
                    "a rule on this port {why} — the port is not programmed rather than \
                     programmed without it"
                )));
            }
        }
    }
    Ok(out)
}

#[async_trait]
impl Datapath for FabricDatapath {
    fn datapath_name(&self) -> &'static str {
        "fabric"
    }

    async fn observe(&self) -> Result<BTreeMap<String, ProgrammedPort>> {
        // Both halves have to exist. A tap alone is only a wire leading nowhere,
        // and reporting it as programmed prevents the next pass from recreating
        // a fabric port that was lost (for example when the fabric controller
        // restarted from an older topology). Conversely, a fabric port without
        // its host tap is not carried by this machine either.
        let mut carried = self.taps.observe().await?;
        let mut left_over = BTreeSet::new();
        // One that is down is not programmed yet, and `program` sets it up. If no guest
        // here is to have it any more, it goes.
        if let Some(agent) = &self.agent
            && agent.socket().await?.is_some()
        {
            let down = self.taps.down().await?;
            carried.retain(|port, local| {
                let is_down = down.contains(&local.tap);
                if is_down {
                    left_over.insert(port.clone());
                }
                !is_down
            });
        }
        let mut client = self.client().await?;
        // Before there is a port: Fabric's agent here gets no configuration for a
        // node that nobody has declared, and asks again only after a pause. The
        // first guest would wait for that. If it fails, what is here is looked at
        // all the same; programming a port tries again and says why.
        if let Err(error) = self.declare_host(&mut client).await {
            tracing::warn!(%error, "this node is not known to the fabric yet");
        }
        let fabric_ports = client
            .list_ports(pb::ListPortsRequest {})
            .await
            .map_err(|e| HostError::failed(format!("listing the fabric's ports: {e}")))?
            .into_inner()
            .ports;
        let fabric_by_tap: BTreeMap<_, _> = fabric_ports
            .iter()
            .filter(|remote| remote.host == self.host)
            .map(|remote| (remote.tap.as_str(), remote))
            .collect();
        carried.retain(|port, local| {
            let is_here = fabric_by_tap.contains_key(local.tap.as_str());
            if !is_here {
                left_over.insert(port.clone());
            }
            is_here
        });
        *self.left_over.lock().unwrap() = left_over;
        // A lost host route makes metadata and the fallback resolver fail even
        // while the overlay still reports the port as programmed. Mark the
        // port stale so the normal reconciliation restores the route.
        let host_routes = Self::observed_host_routes().await?;
        let mut missing_routes = Vec::new();
        for (port, local) in &carried {
            if let Some(remote) = fabric_by_tap.get(local.tap.as_str()) {
                if let Some(ip) = Self::guest_v4(&remote.ip) {
                    if !host_routes
                        .get(&ip)
                        .is_some_and(|route| route.owned && route.device == local.tap)
                    {
                        missing_routes.push(port.clone());
                    }
                }
            }
        }
        for port in missing_routes {
            carried.remove(&port);
        }

        // The rules are a different question with a different answer-holder.
        // The tap layer does not know them — it is deliberately programmed with
        // none, because this datapath is what enforces them — so `rules` on
        // what it returns is empty, and comparing that against what a port
        // wants would say "out of date" for ever. What the fabric holds is the
        // real answer, and it is fetched fresh here rather than remembered.
        //
        // A fabric that cannot be reached leaves the previous answer in place
        // rather than emptying it: "I could not ask" is not "there are no
        // rules", and treating it as such would reprogram every port on this
        // node the moment the orchestrator restarted.
        match self.groups_in_fabric().await {
            Ok(groups) => *self.fabric_rules.lock().unwrap() = groups,
            Err(e) => tracing::debug!(error = %e, "could not ask the fabric what it holds"),
        }
        Ok(carried)
    }

    /// Whether the fabric holds, for this port's group, exactly the rules this
    /// pass wants — compared in the fabric's vocabulary, which is the only one
    /// both sides can be spelled in.
    ///
    /// As a *set*: `translate` expands a port range into one rule per port, and
    /// the fabric is free to report them in any order. Comparing sequences
    /// would make the answer depend on ordering neither end promises.
    fn agrees(&self, port: &str, have: &ProgrammedPort, want: &[ResolvedRule]) -> bool {
        let _ = have;
        let Ok(wanted) = translate_all(want) else {
            // A rule that cannot be expressed is one `program` will refuse.
            // Saying "agreed" here would leave the port quietly carrying
            // whatever it had; saying "not agreed" sends it back through
            // `program`, which refuses with the sentence that names the rule.
            return false;
        };
        let held = self.fabric_rules.lock().unwrap();
        let Some(there) = held.get(&Self::group_for(port)) else {
            // Nothing under this port's name. Either the fabric has never been
            // asked, or it does not have the group — and wanting nothing is
            // then genuinely satisfied, while wanting something is not.
            return false;
        };
        there.default_action() == pb::Action::Pass
            && there.egress_default_drop
            && there.stateful
            && same_rules(&there.rules, &wanted)
    }

    async fn prepare_incoming(
        &self,
        port: &str,
        spec: &PortSpec,
        network: &NetworkSpec,
        rules: &[ResolvedRule],
    ) -> Result<String> {
        if spec.address.as_deref().is_some_and(|a| a.contains(':')) {
            return Err(HostError::failed(
                "the fabric cannot enforce inbound IPv6 guest policy yet",
            ));
        }
        translate_all(rules)?;
        // What [`Self::program`] would refuse is refused now: a source that stops a guest
        // for this node, or sends it here, does not get it back.
        if let Some(ip) = spec.address.as_deref().and_then(Self::guest_v4) {
            self.check_address(ip, &self.taps.tap_for(port)).await?;
        }
        // The source still owns the address. An unadvertised tap is enough for
        // QEMU's receiver; normal reconciliation activates it after handover.
        let is_new = !self.taps.is_there(port).await;
        let tap = self
            .taps
            .program(port, &PortSpec::default(), network, &[])
            .await?;
        Self::configure_tap_offloads(&tap).await?;
        self.set_up(&tap, Wanted::FilteredOrClosed, is_new).await?;
        Ok(tap)
    }

    /// The port as the fabric has it, moved to this host. It keeps its id, and
    /// with it its addresses, its ceiling and its rules.
    async fn take_over(
        &self,
        port: &str,
        spec: &PortSpec,
        network: &NetworkSpec,
        from: &[&str],
    ) -> Result<bool> {
        let tap = self.taps.tap_for(port);
        let address = spec.address.as_deref().and_then(Self::guest_v4);
        let mut client = self.client().await?;
        let ports = client
            .list_ports(pb::ListPortsRequest {})
            .await
            .map_err(|e| HostError::failed(format!("asking the fabric for {port}: {e}")))?
            .into_inner()
            .ports;
        // Not by the tap alone: its name is short, and two ports can come to
        // the same one on two nodes.
        let there = ports
            .iter()
            .find(|p| p.tap == tap && p.vni == network.vni && Self::guest_v4(&p.ip) == address);
        let Some(there) = there else {
            tracing::debug!(%port, "the fabric has no port to take over");
            return Ok(false);
        };
        if there.host != self.host {
            if !from.contains(&there.host.as_str()) {
                tracing::info!(%port, on = %there.host, ?from, "it is on none of these and stays where it is");
                return Ok(false);
            }
            self.declare_host(&mut client).await?;
            // Its security groups first, as with a port that is created.
            client
                .bind_port_security_group(pb::BindPortSecurityGroupRequest {
                    port_id: there.id.clone(),
                    group: Some(Self::group_for(port)),
                })
                .await
                .map_err(|e| HostError::failed(format!("binding the rules for {port}: {e}")))?;
            client
                .migrate_port(pb::MigratePortRequest {
                    id: there.id.clone(),
                    host: self.host.clone(),
                    tap: tap.clone(),
                })
                .await
                .map_err(|e| HostError::failed(format!("moving {port} to this host: {e}")))?;
        }
        // Without a wire there is nothing to route to. Programming the port makes
        // both.
        if let Some(ip) = address
            && self.taps.observe().await?.contains_key(port)
        {
            Self::ensure_metadata_route(ip, &tap).await?;
        }
        Ok(true)
    }

    async fn program(
        &self,
        port: &str,
        spec: &PortSpec,
        network: &NetworkSpec,
        rules: &[ResolvedRule],
    ) -> Result<String> {
        if spec.address.as_deref().is_some_and(|a| a.contains(':')) {
            return Err(HostError::failed(
                "the fabric cannot enforce inbound IPv6 guest policy yet",
            ));
        }
        // The refusal first, before anything is created: a rule that cannot be
        // expressed must not leave a half-programmed port behind.
        let fabric_rules = translate_all(rules)?;
        if let Some(ip) = spec.address.as_deref().and_then(Self::guest_v4) {
            let tap = self.taps.tap_for(port);
            self.check_address(ip, &tap).await?;
        }

        let is_new = !self.taps.is_there(port).await;
        // The tap, with no rules — this datapath, not the tap one, is what
        // enforces them, so the tap half must not refuse the port for carrying
        // some.
        let tap = self
            .taps
            .program(port, &PortSpec::default(), network, &[])
            .await?;
        Self::configure_tap_offloads(&tap).await?;

        let mut client = self.client().await?;
        self.declare_host(&mut client).await?;
        let group = Self::group_for(port);

        // Restated on every pass. Fabric replaces a group of the same name and
        // derives its policy id from that name, so this lands under the id the
        // data plane is already using: no unbind, no window.
        client
            .add_security_group(pb::SecurityGroupSpec {
                name: group.clone(),
                // XDP ingress on the tap is traffic leaving the guest; TC
                // egress is traffic entering it. The two defaults differ.
                default_action: pb::Action::Pass as i32,
                inbound_default: pb::InboundDefault::Drop as i32,
                // The same for a fabric that does not know the field above.
                egress_default_drop: true,
                drop_icmp: false,
                stateful: true,
                blocklist: Vec::new(),
                rules: fabric_rules.clone(),
            })
            .await
            .map_err(|e| HostError::failed(format!("declaring {group} on the fabric: {e}")))?;

        // An older fabric silently ignores an unknown protobuf field. Verify
        // the reflected policy before binding a guest to it, or a rolling
        // upgrade would expose the guest with default-pass ingress.
        let declared = client
            .list_security_groups(pb::ListSecurityGroupsRequest {})
            .await
            .map_err(|e| HostError::failed(format!("checking {group} on the fabric: {e}")))?
            .into_inner()
            .groups
            .into_iter()
            .find(|g| g.name == group);
        let Some(declared) = declared.filter(|g| {
            g.default_action() == pb::Action::Pass
                && g.egress_default_drop
                && g.stateful
                && same_rules(&g.rules, &fabric_rules)
        }) else {
            return Err(HostError::failed(format!(
                "fabric did not confirm the guest ingress policy for {port}"
            )));
        };

        let info = client
            .create_port(pb::CreatePortRequest {
                network: network.vni,
                host: self.host.clone(),
                tap: tap.clone(),
                ip: spec.address.clone().unwrap_or_default(),
                // Created together with its security groups.
                policy: Some(declared.policy_id),
                // The platform's MAC, not one the fabric derives. Two allocators
                // for one identity is every frame dropped and a network that
                // looks like it simply does not work.
                mac: spec.mac.clone(),
                // The policy above says it already. With a name here, a port that is
                // there with another group would be refused; it is bound below.
                security_group: None,
                // A guest's port. The cloud's own router is not a guest.
                router: false,
            })
            .await
            .map_err(|e| HostError::failed(format!("creating {port} on the fabric: {e}")))?
            .into_inner();

        client
            .bind_port_security_group(pb::BindPortSecurityGroupRequest {
                port_id: info.id.clone(),
                group: Some(group),
            })
            .await
            .map_err(|e| HostError::failed(format!("binding the rules for {port}: {e}")))?;

        // The send ceiling, restated on every pass like everything else here.
        //
        // It was carried, stored and echoed all the way down to this function
        // and then **dropped**: the tap datapath refuses a ceiling it cannot
        // enforce and says so, and this one — the datapath that can — silently
        // ignored it. One guest could take a node's network with it and the
        // port would report itself in force. Sent unconditionally rather than
        // only when set, so *removing* a ceiling is a decision that arrives too.
        client
            .limit_port(pb::LimitPortRequest {
                id: info.id.clone(),
                rate_limit_mbit: spec.rate_limit_mbit,
            })
            .await
            .map_err(|e| HostError::failed(format!("setting the ceiling for {port}: {e}")))?;

        // Before the route, which a device that is down does not take.
        self.set_up(&tap, Wanted::Filtered, is_new).await?;
        if let Some(ip) = spec.address.as_deref().and_then(Self::guest_v4) {
            Self::ensure_metadata_route(ip, &tap).await?;
        }

        Ok(tap)
    }

    /// Remove the local tap and its remaining owned routes independently of Fabric availability,
    /// then remove the remote port before its security group.
    ///
    /// It used to undo one and a half. The tap went, `RemoveSecurityGroup` was
    /// called and its answer discarded with `let _`, and nothing ever removed
    /// the **port** — so every deleted cloud port left a fabric port behind
    /// holding its address and its MAC, on a host that no longer had the device.
    /// Worse, the one call that was made could not have worked: the fabric
    /// refuses to remove a group while a port is still bound to it, which the
    /// port that was never removed always was. So the group leaked too, and the
    /// discarded `Result` is why nobody ever saw the refusal.
    ///
    /// It survived because the only test of the teardown ended with
    /// `let _ = datapath.unprogram(PORT).await` and asked the fabric nothing
    /// afterwards — an assertion that would have held with this function empty.
    async fn unprogram(&self, port: &str) -> Result<()> {
        let tap = self.taps.tap_for(port);
        // Validate the tap's port alias before touching its routes. Short tap
        // names can collide; deleting a route by tap name before this check
        // could remove a different port's return path.
        self.taps.unprogram(port).await?;
        // The local half must be removable even if Fabric is unreachable or
        // has already forgotten the port. Any remaining marked routes can be
        // found by the deterministic tap name, without a remote address lookup.
        for (ip, route) in Self::observed_host_routes().await? {
            if route.owned && route.device == tap {
                Self::remove_metadata_route(ip, &tap).await?;
            }
        }

        let mut client = self.client().await?;
        let ports = client
            .list_ports(pb::ListPortsRequest {})
            .await
            .map_err(|e| HostError::failed(format!("asking the fabric for {port}: {e}")))?
            .into_inner()
            .ports;

        // The fabric's port id is not something this crate remembers — nothing
        // here remembers anything, which is the recovery model — so it is asked
        // for. The tap name is the key because it is *derived* from the port
        // rather than allocated, so the same lookup works in a process that has
        // never seen this port before.
        //
        // Matched on the host as well as the tap, and that is not belt and
        // braces: a tap name is deliberately identical on every node, because a
        // migrating guest's VMM command line names it. Matching on the name
        // alone would have a source node remove the fabric port a destination
        // has just taken over, and the guest would lose its network on arrival.
        if let Some(mine) = ports.iter().find(|p| p.tap == tap && p.host == self.host) {
            client
                .remove_port(pb::RemovePortRequest {
                    id: mine.id.clone(),
                })
                .await
                .map_err(|e| HostError::failed(format!("removing {port} from the fabric: {e}")))?;
        }

        // A completed migration may already have bound this group on the
        // destination. Source cleanup must not remove the destination's policy.
        if ports.iter().any(|p| p.tap == tap && p.host != self.host) {
            return Ok(());
        }

        // After the port and never before: the fabric refuses to remove a group
        // something is still bound to. Removing an absent group is not an error
        // there, so a second pass over a port that is already gone is quiet.
        client
            .remove_security_group(pb::RemoveSecurityGroupRequest {
                name: Self::group_for(port),
            })
            .await
            .map_err(|e| HostError::failed(format!("removing the rules for {port}: {e}")))?;
        Ok(())
    }

    fn left_over(&self) -> BTreeSet<String> {
        self.left_over.lock().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::security::PortRange;

    use super::*;

    #[test]
    fn unreachable_lookup_requires_positive_absence_in_all_route_tables() {
        assert!(FabricDatapath::no_covering_host_route("[]").unwrap());
        for occupied in [
            r#"[{"dst":"default","gateway":"192.0.2.1"}]"#,
            r#"[{"type":"local","dst":"10.20.0.7","table":"local"}]"#,
            r#"[{"type":"blackhole","dst":"10.20.0.0/24"}]"#,
            r#"[{"dst":"10.20.0.7","table":100,"dev":"other"}]"#,
            "[null]",
        ] {
            assert!(!FabricDatapath::no_covering_host_route(occupied).unwrap());
        }
        for invalid in ["", "null", "{}", "not JSON"] {
            assert!(FabricDatapath::no_covering_host_route(invalid).is_err());
        }
    }

    #[test]
    fn a_guest_route_must_not_capture_host_local_or_connected_addresses() {
        let tap = "vt-guest";
        assert!(FabricDatapath::conflicts_with_host_route(
            "local 10.42.0.10 dev lo src 10.42.0.10\n",
            tap
        ));
        assert!(FabricDatapath::conflicts_with_host_route(
            "10.42.0.20 dev ens3 src 10.42.0.10\n",
            tap
        ));
        assert!(!FabricDatapath::conflicts_with_host_route(
            "10.120.1.2 via 10.42.0.1 dev ens3 src 10.42.0.10\n",
            tap
        ));
        assert!(!FabricDatapath::conflicts_with_host_route(
            "10.120.1.2 dev vt-guest src 169.254.169.254\n",
            tap
        ));
        assert!(
            !FabricDatapath::has_nondefault_host_route(
                r#"[{"dst":"default","gateway":"10.42.0.1","dev":"ens3"}]"#
            )
            .unwrap()
        );
        assert!(
            FabricDatapath::has_nondefault_host_route(
                r#"[{"dst":"10.120.0.0/16","gateway":"10.42.0.1","dev":"ens3"}]"#
            )
            .unwrap()
        );
        assert_eq!(
            FabricDatapath::host_route_claims(
                r#"[{"dst":"default","dev":"ens3"},{"dst":"10.42.0.0/24","dev":"ens3"},{"dst":"10.120.1.2","dev":"vt-guest","protocol":"222","metric":51986}]"#
            )
            .unwrap(),
            BTreeMap::from([(
                Ipv4Addr::new(10, 120, 1, 2),
                HostRoute { device: tap.into(), owned: true }
            )])
        );
        assert_eq!(
            FabricDatapath::host_route_claims(
                r#"[{"dst":"10.120.1.2","dev":"vt-guest","protocol":"4","metric":51986}]"#
            )
            .unwrap()
            .get(&Ipv4Addr::new(10, 120, 1, 2))
            .map(|route| route.owned),
            Some(false),
            "a same-device operator route must not be adopted or deleted"
        );
        assert_eq!(
            FabricDatapath::host_route_claims(
                r#"[{"dst":"10.120.1.2","dev":"vt-guest","protocol":"222","metric":51986},{"dst":"10.120.1.2","dev":"other","protocol":"4"}]"#
            )
            .unwrap()
            .get(&Ipv4Addr::new(10, 120, 1, 2))
            .map(|route| route.owned),
            Some(false),
            "duplicate routes cannot establish ownership"
        );
    }

    fn rule(protocol: Protocol, ports: Option<PortRange>, direction: Direction) -> ResolvedRule {
        ResolvedRule {
            direction,
            protocol,
            ports,
            remote: "10.0.0.0/24".into(),
        }
    }

    #[test]
    fn one_port_is_one_rule() {
        let out = translate(&rule(
            Protocol::Tcp,
            Some(PortRange { from: 443, to: 443 }),
            Direction::Ingress,
        ))
        .unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].port, 443);
        assert_eq!(out[0].src, "10.0.0.0/24", "an ingress rule lost its source");
        assert!(out[0].dst.is_empty());
        assert_eq!(out[0].direction, "out");
        assert_eq!(out[0].action, pb::Action::Pass as i32);
    }

    #[test]
    fn an_egress_rule_constrains_the_far_end_and_the_other_hook() {
        // Both halves matter. Without the address moving to `dst`, the rule
        // would be about where the packet came *from*; without the direction, an
        // outbound allowance would also admit the same traffic inbound.
        let out = translate(&rule(
            Protocol::Udp,
            Some(PortRange { from: 53, to: 53 }),
            Direction::Egress,
        ))
        .unwrap();
        assert!(out[0].src.is_empty(), "an egress rule kept a source");
        assert_eq!(out[0].dst, "10.0.0.0/24");
        assert_eq!(out[0].direction, "in");
    }

    #[test]
    fn a_small_range_is_expanded_because_the_fabric_keys_one_port() {
        let out = translate(&rule(
            Protocol::Tcp,
            Some(PortRange {
                from: 8000,
                to: 8003,
            }),
            Direction::Ingress,
        ))
        .unwrap();
        assert_eq!(
            out.iter().map(|r| r.port).collect::<Vec<_>>(),
            vec![8000, 8001, 8002, 8003]
        );
        let single = translate(&rule(
            Protocol::Tcp,
            Some(PortRange {
                from: 8002,
                to: 8002,
            }),
            Direction::Ingress,
        ))
        .unwrap();
        assert_eq!(
            out[2].name, single[0].name,
            "range edits must preserve rule identity"
        );
        assert!(!single[0].name.is_empty());
        assert_ne!(
            out[0].name, out[1].name,
            "distinct ports need distinct identities"
        );
    }

    #[test]
    fn a_protocol_with_no_ports_is_keyed_at_zero() {
        let out = translate(&rule(Protocol::Icmp, None, Direction::Ingress)).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].port, 0, "icmp was given a port it does not have");
    }

    #[test]
    fn every_port_is_refused_rather_than_narrowed() {
        // "Allow all TCP from these members" is an ordinary security-group rule
        // and the fabric cannot key it. Programming the port without it would be
        // reporting a group in force while its widest rule does nothing.
        let why = translate(&rule(Protocol::Tcp, None, Direction::Ingress)).unwrap_err();
        assert!(why.contains("every"), "{why}");
        assert!(why.contains("port"), "{why}");
    }

    #[test]
    fn every_protocol_is_refused_rather_than_approximated() {
        // The default intra-group rule compiles to this. Expanding it to tcp,
        // udp and icmp would silently drop everything else the tenant asked to
        // allow — over-restriction, still wrong, and invisible.
        let why = translate(&rule(Protocol::Any, None, Direction::Ingress)).unwrap_err();
        assert!(why.contains("every protocol"), "{why}");
    }

    #[test]
    fn a_range_too_wide_to_expand_is_refused_with_its_width() {
        let why = translate(&rule(
            Protocol::Tcp,
            Some(PortRange { from: 1, to: 65535 }),
            Direction::Ingress,
        ))
        .unwrap_err();
        assert!(why.contains("65535 ports"), "{why}");
    }

    #[test]
    fn one_rule_that_cannot_be_said_refuses_the_whole_port() {
        // Not "programme what we can": a port carrying four rules of which three
        // are in force reports `programmed: true` and is open where its author
        // believes it is closed — or closed where they believe it is open.
        let refused = translate_all(&[
            rule(
                Protocol::Tcp,
                Some(PortRange { from: 22, to: 22 }),
                Direction::Ingress,
            ),
            rule(Protocol::Any, None, Direction::Ingress),
        ]);
        assert!(refused.is_err());
        let why = refused.unwrap_err().to_string();
        assert!(why.contains("not programmed"), "{why}");
    }

    #[test]
    fn a_port_with_no_rules_is_a_closed_port_and_not_an_error() {
        // DHCP is the sole unsolicited ingress exception; everything else
        // entering the guest meets the fabric's deny-by-default TC hook.
        let rules = translate_all(&[]).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].port, 68);
        assert_eq!(rules[0].direction, "out");
    }

    #[tokio::test]
    async fn ipv6_port_is_refused_before_a_tap_or_fabric_binding_exists() {
        let datapath = FabricDatapath::new(
            TapDatapath::new("vt", None),
            "http://127.0.0.1:1",
            "node-a",
            Underlay {
                vtep: "127.0.0.1".into(),
                iface: "lo".into(),
                mac: "02:00:00:00:00:01".into(),
                mtu: 1500,
                srv6_locator: None,
            },
        );
        let spec = PortSpec {
            address: Some("fd00::2".into()),
            ..PortSpec::default()
        };
        let error = datapath
            .program("projects/p1/ports/v6", &spec, &NetworkSpec::default(), &[])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("inbound IPv6 guest policy"));
    }

    #[test]
    fn a_ports_group_is_named_after_the_port_and_nothing_else() {
        // Fabric derives the policy id from this name, so it has to be stable
        // for the life of the port — which a resource name is and a tap is not.
        assert_eq!(
            FabricDatapath::group_for("projects/p1/ports/web"),
            "cloud:projects/p1/ports/web"
        );
    }

    // ---- same_rules ------------------------------------------------------
    //
    // Pure over two vectors, so it needs no fabric, no tap and no root — which
    // matters, because the only other exercise of it is an integration test
    // that *skips and reports ok* without `CAP_NET_ADMIN`. It went for a while
    // with no coverage that actually ran anywhere, and replacing its body with
    // `true` left every test in the crate green.

    fn pb_rule(port: u32) -> pb::PortRule {
        pb::PortRule {
            name: format!("test:tcp:{port}"),
            proto: pb::Proto::Tcp as i32,
            port,
            action: pb::Action::Pass as i32,
            log: false,
            src: "10.0.0.0/24".into(),
            dst: String::new(),
            limit: 0,
            burst: 0,
            icmp_type: 0,
            family: String::new(),
            direction: "in".into(),
            in_interface: String::new(),
            src_mac: String::new(),
        }
    }

    #[test]
    fn the_same_rules_in_a_different_order_are_the_same_rules() {
        let a = vec![pb_rule(80), pb_rule(443), pb_rule(8080)];
        let b = vec![pb_rule(8080), pb_rule(80), pb_rule(443)];
        assert!(
            same_rules(&a, &b),
            "the order is nobody's promise: `translate` emits one rule per port \
             of a range, and the fabric reports what it holds however it holds it"
        );
    }

    #[test]
    fn a_rule_that_is_missing_or_extra_is_a_difference() {
        let want = vec![pb_rule(80), pb_rule(443)];
        assert!(!same_rules(&want, &[pb_rule(80)]), "one fewer allowance");
        assert!(
            !same_rules(&want, &[pb_rule(80), pb_rule(443), pb_rule(22)]),
            "an allowance nobody asked for — the direction that matters"
        );
        assert!(!same_rules(&want, &[]));
        assert!(same_rules(&[], &[]));
    }

    /// A difference in **any** field is a difference.
    ///
    /// Not a style point. Two rules that differ only in `src_mac`, or only in
    /// `direction`, are two different rules; a comparison that ignored one
    /// would declare a port current while it carried something else, and
    /// nothing would ever put it right. That exact omission has shipped once
    /// already — `src_mac` reached the wire and not the code that read it, and
    /// an operator quarantining a device got a green apply and an empty table.
    #[test]
    fn every_field_of_a_rule_is_compared() {
        let base = pb_rule(80);
        let mut differing = vec![];
        for change in [
            |r: &mut pb::PortRule| r.name = "another-rule".into(),
            |r: &mut pb::PortRule| r.proto = pb::Proto::Udp as i32,
            |r: &mut pb::PortRule| r.port = 81,
            |r: &mut pb::PortRule| r.action = pb::Action::Drop as i32,
            |r: &mut pb::PortRule| r.log = true,
            |r: &mut pb::PortRule| r.src = "10.0.1.0/24".into(),
            |r: &mut pb::PortRule| r.dst = "10.0.2.0/24".into(),
            |r: &mut pb::PortRule| r.limit = 100,
            |r: &mut pb::PortRule| r.burst = 10,
            |r: &mut pb::PortRule| r.icmp_type = 8,
            |r: &mut pb::PortRule| r.family = "ipv6".into(),
            |r: &mut pb::PortRule| r.direction = "out".into(),
            |r: &mut pb::PortRule| r.in_interface = "eth0".into(),
            |r: &mut pb::PortRule| r.src_mac = "02:00:00:00:00:01".into(),
        ] {
            let mut other = base.clone();
            change(&mut other);
            assert!(
                !same_rules(std::slice::from_ref(&base), std::slice::from_ref(&other)),
                "two rules differing in one field compared equal: {other:?}"
            );
            differing.push(other);
        }
        // One case per field of `pb::PortRule`. The destructuring inside
        // `same_rules` is what makes a new field a compile error there; this is
        // what makes it a *test* failure here, so the number is asserted rather
        // than trusted.
        assert_eq!(differing.len(), 14, "a field of PortRule has no case here");
    }
}
