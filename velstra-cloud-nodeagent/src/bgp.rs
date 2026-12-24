//! Announcing the cell's public prefixes to the router in front of it.
//!
//! A cell's floating addresses are only addresses if something outside the
//! cell routes toward it, and typing static routes into the firewall is the
//! step everybody forgets on the day the second prefix arrives. So the
//! operator writes a `bgp-peers` object — which machine speaks, to whom, as
//! which AS — and the gateway's agent keeps the host's routing daemon saying
//! the truth: every external subnet, and a host route for every floating
//! address that is actually in front of something.
//!
//! **Derived, never listed.** What gets announced is computed from the same
//! objects `:explainReach` reads, so the router ahead of the cell and the
//! operator's console cannot disagree about what the cell claims to be.
//!
//! The daemon is FRR, spoken to the way FRR wants to be spoken to: a rendered
//! `frr.conf` and a reload. Rendering the whole file rather than issuing
//! deltas is the same level-triggered argument as everywhere else — the file
//! *is* the desired state, and a daemon restarted by hand converges to it
//! instead of to the sum of whatever deltas it happened to hear.

use std::collections::BTreeMap;

use async_trait::async_trait;
use velstra_cloud_model::resources::{BgpPeer, FloatingIp, Network, Subnet};

use crate::host::Result;

/// One session this machine should be speaking, plus what to say on it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BgpDesired {
    pub sessions: Vec<BgpSession>,
    /// The id this machine speaks with — `10.255.x.y`, derived from the
    /// node's name and nothing else.
    ///
    /// Not from the AS: two gateways in one cell share an AS by design, and
    /// a router-id derived from it made them present as one speaker to the
    /// router in front of them. Two sessions from "the same" router is a
    /// thing BGP tolerates and an operator debugging it at three in the
    /// morning does not. The name is unique in the cell, so its hash is.
    pub router_id: String,
    /// Prefixes announced on every session: the external subnets.
    pub networks_v4: Vec<String>,
    pub networks_v6: Vec<String>,
    /// Host routes for the floating addresses this cell answers for —
    /// `203.0.113.7/32`, `2001:db8::7/128`.
    pub hosts_v4: Vec<String>,
    pub hosts_v6: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct BgpSession {
    pub peer: String,
    pub peer_as: u32,
    pub local_as: u32,
    /// TCP-MD5, verbatim from the object.
    pub password: Option<String>,
    /// `ebgp-multihop N`; absent is directly connected.
    pub multihop: Option<u8>,
}

/// What the daemon says about one neighbour.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeerObservation {
    /// FRR's own word — `Established`, `Active`, `Idle`, `Connect` — reported
    /// verbatim, because inventing a vocabulary over BGP's would leave an
    /// operator translating back at three in the morning.
    pub state: String,
    /// How many prefixes we are sending it.
    pub announced: u32,
}

/// The half of the host that speaks BGP.
///
/// A trait for the same reason the VMM and the datapath are: the agent's
/// reconcile is about *what* to say, and a test that needed a routing daemon
/// to say it would not be a test of the reconcile.
#[async_trait]
pub trait BgpSpeaker: Send + Sync + 'static {
    /// Make the daemon say exactly this. Idempotent: applying the same
    /// desired state twice is once.
    async fn apply(&self, desired: &BgpDesired) -> Result<()>;
    /// What the daemon reports, keyed by neighbour address.
    async fn observe(&self) -> Result<BTreeMap<String, PeerObservation>>;
    /// Whether the daemon is currently saying something this agent told it
    /// to — sessions, not just the header.
    ///
    /// Asked once, when an agent starts and finds no session of its own in
    /// the cell: the object that programmed the daemon may have been deleted
    /// while the agent was down, and an agent that only ever wrote when it
    /// had something to say would leave that session up for ever. On a
    /// machine that was never a gateway this answers `false` and the file
    /// is not touched, so a fleet full of nodes without FRR stays a fleet
    /// full of nodes without FRR.
    async fn is_speaking(&self) -> bool;
}

/// Compute what this node should be announcing.
///
/// From the objects, every pass: the external networks' subnets whole, and a
/// host route per floating address **this node delivers** — an address in
/// front of nothing is a reservation, and announcing a reservation blackholes
/// whoever follows it. Sorted, so equality between passes means what it says.
///
/// **Which addresses are this node's to announce is the model's answer, not a
/// second one worked out here.** It used to push a host route for every bound
/// floating IP in the cell, reading neither `delivery` nor `announce` nor
/// where the port was — so every peered node announced every address, a `Nat`
/// address (which nothing on this datapath translates) was handed to the
/// upstream as a route to nowhere, and a `Routed` one was announced from
/// machines that did not hold the guest. `public::announcer` is the one
/// written-down answer to "who announces this", and it is already what
/// `:explainReach` shows an operator; having this file answer it a second way
/// is how the console and the upstream router come to disagree.
///
/// `overlay` says whether a `FromGateway` address can actually reach the guest
/// from here: it is delivered over the overlay, and a cell without one has no
/// path from a gateway to a guest on another machine.
// Eight arguments, and deliberately not a struct: this is a pure function of
// the cell's objects with exactly one caller, and a `CellObjects` bundle would
// be a type whose only reason to exist is this signature.
#[allow(clippy::too_many_arguments)]
pub fn desired_for(
    me: &str,
    peers: &[BgpPeer],
    networks: &[Network],
    subnets: &[Subnet],
    floating: &[FloatingIp],
    ports: &[velstra_cloud_model::resources::Port],
    nodes: &[velstra_cloud_model::resources::Node],
    overlay: bool,
) -> BgpDesired {
    let mut desired = BgpDesired {
        router_id: router_id_for(me),
        ..BgpDesired::default()
    };
    for p in peers {
        if p.spec.node != me || p.meta.is_deleting() {
            continue;
        }
        desired.sessions.push(BgpSession {
            peer: p.spec.peer.clone(),
            peer_as: p.spec.peer_as,
            local_as: p.spec.local_as,
            password: p.spec.password.clone().filter(|s| !s.is_empty()),
            multihop: p.spec.multihop.filter(|n| *n > 1),
        });
    }
    if desired.sessions.is_empty() {
        return desired;
    }
    let external: Vec<String> = networks
        .iter()
        .filter(|n| n.spec.external)
        .map(|n| n.meta.name.to_string())
        .collect();
    for s in subnets {
        if !external.contains(&s.spec.network) || s.spec.cidr.is_empty() {
            continue;
        }
        // Read and written again, as everything that ends up in the daemon's
        // file: one line there is one word of ours.
        let Ok(cidr) = velstra_cloud_model::network::Cidr::parse(&s.spec.cidr) else {
            continue;
        };
        if cidr.address.is_ipv6() {
            desired.networks_v6.push(cidr.range());
        } else {
            desired.networks_v4.push(cidr.range());
        }
    }
    let gateways: Vec<String> = nodes
        .iter()
        .filter(|n| n.spec.gateway && !n.meta.is_deleting())
        .map(|n| n.meta.name.id().to_string())
        .collect();
    for f in floating {
        if f.meta.is_deleting() || f.spec.port.is_empty() {
            continue;
        }
        let Some(address) = f.spec.address.as_deref().filter(|a| !a.is_empty()) else {
            continue;
        };
        let Some(parsed) = address.parse::<std::net::IpAddr>().ok() else {
            continue;
        };
        // The subnet's network says whether it is external and what its
        // default announcement is.
        let network_of_subnet = subnets
            .iter()
            .find(|s| s.meta.name.to_string() == f.spec.subnet)
            .map(|s| s.spec.network.clone())
            .unwrap_or_default();
        let network = networks
            .iter()
            .find(|n| n.meta.name.to_string() == network_of_subnet);
        let view = velstra_cloud_model::public::AddressView {
            name: f.meta.name.to_string(),
            address: Some(parsed),
            subnet: f.spec.subnet.clone(),
            subnet_is_external: network.is_some_and(|n| n.spec.external),
            delivery: f.spec.delivery,
            announce: f.spec.announce,
            port: f.spec.port.clone(),
        };
        // Where the guest holding the port *is* — the observed node, which is
        // what `announcer`'s doc insists on: an address is reachable where the
        // guest is, and announcing from an assignment is how a migration's
        // last moments become a black hole.
        let port_node = ports
            .iter()
            .find(|p| p.meta.name.to_string() == f.spec.port)
            .and_then(|p| p.status.node.clone());
        let who = velstra_cloud_model::public::announcer(
            &view,
            network.map(|n| n.spec.announce).unwrap_or_default(),
            port_node.as_deref(),
            &gateways,
        );
        use velstra_cloud_model::public::Announcer;
        let mine = match &who {
            Announcer::Host(node) => node == me,
            Announcer::Gateways(gs) => overlay && gs.iter().any(|g| g == me),
            Announcer::Nowhere(_) => false,
        };
        if !mine {
            continue;
        }
        let host = velstra_cloud_model::network::Cidr::host(parsed).range();
        if parsed.is_ipv6() {
            desired.hosts_v6.push(host);
        } else {
            desired.hosts_v4.push(host);
        }
    }
    desired.sessions.sort_by(|a, b| a.peer.cmp(&b.peer));
    desired.networks_v4.sort();
    desired.networks_v6.sort();
    desired.hosts_v4.sort();
    desired.hosts_v6.sort();
    desired.networks_v4.dedup();
    desired.networks_v6.dedup();
    desired.hosts_v4.dedup();
    desired.hosts_v6.dedup();
    desired
}

/// The first line of every file this agent writes, and the mark by which it
/// recognises its own work on a later start.
const WRITTEN_BY_US: &str = "! Written by velstra-cloud-nodeagent. Edits are overwritten;\n";

/// A stable, per-node router id in `10.255.0.0/16`.
///
/// FNV-1a over the name, folded to sixteen bits. Private space, so it can
/// never be mistaken for an address something routes to; deterministic, so
/// an agent restarted a hundred times presents as one router a hundred
/// times.
pub fn router_id_for(node: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in node.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    let folded = (h ^ (h >> 16) ^ (h >> 32) ^ (h >> 48)) & 0xffff;
    format!("10.255.{}.{}", folded >> 8, folded & 0xff)
}

/// The `frr.conf` that says `desired`, whole.
///
/// One router block per local AS (FRR allows one `router bgp` per AS/VRF), a
/// neighbour per session, and both address families announcing everything of
/// their family. `redistribute` is deliberately absent: this file announces
/// what the *cell* claims, not whatever the kernel picked up.
pub fn render_frr(desired: &BgpDesired) -> String {
    use std::fmt::Write;
    let mut out = String::from(WRITTEN_BY_US);
    out.push_str(
        "! the bgp-peers objects are where this file comes from.\n\
         frr defaults traditional\n\
         log syslog informational\n\
         !\n",
    );
    // A `network` statement only announces what the RIB carries, and a
    // gateway that NATs a pool holds no route for it — the address is
    // answered in PREROUTING, before routing ever sees it. Blackhole routes
    // put the prefixes in the RIB so BGP will speak them, and drop only the
    // traffic to addresses nothing has claimed, which is where such traffic
    // belongs.
    for p in desired.networks_v4.iter().chain(&desired.hosts_v4) {
        let _ = writeln!(out, "ip route {p} blackhole");
    }
    for p in desired.networks_v6.iter().chain(&desired.hosts_v6) {
        let _ = writeln!(out, "ipv6 route {p} blackhole");
    }
    let mut by_as: BTreeMap<u32, Vec<&BgpSession>> = BTreeMap::new();
    for s in &desired.sessions {
        by_as.entry(s.local_as).or_default().push(s);
    }
    for (local_as, sessions) in by_as {
        let _ = writeln!(out, "router bgp {local_as}");
        // RFC 8212: modern FRR announces nothing over eBGP until a policy
        // says so. The policy *is* this file — the network statements are
        // already the exact list — so the gate would only ever mean "say
        // nothing", silently.
        let _ = writeln!(out, " no bgp ebgp-requires-policy");
        // The daemon must not guess an id from whichever interface it saw
        // first: the node's own, see [`router_id_for`]. An operator who needs
        // a specific id sets up FRR's own config for it — this file is the
        // derived truth, not a hand-edited one.
        let _ = writeln!(out, " bgp router-id {}", desired.router_id);
        for s in &sessions {
            let _ = writeln!(out, " neighbor {} remote-as {}", s.peer, s.peer_as);
            if let Some(password) = &s.password {
                let _ = writeln!(out, " neighbor {} password {password}", s.peer);
            }
            if let Some(hops) = s.multihop {
                let _ = writeln!(out, " neighbor {} ebgp-multihop {hops}", s.peer);
            }
        }
        let _ = writeln!(out, " address-family ipv4 unicast");
        for p in desired.networks_v4.iter().chain(&desired.hosts_v4) {
            let _ = writeln!(out, "  network {p}");
        }
        for s in &sessions {
            if !s.peer.contains(':') {
                let _ = writeln!(out, "  neighbor {} activate", s.peer);
            }
        }
        let _ = writeln!(out, " exit-address-family");
        let _ = writeln!(out, " address-family ipv6 unicast");
        for p in desired.networks_v6.iter().chain(&desired.hosts_v6) {
            let _ = writeln!(out, "  network {p}");
        }
        for s in &sessions {
            let _ = writeln!(out, "  neighbor {} activate", s.peer);
        }
        let _ = writeln!(out, " exit-address-family");
        let _ = writeln!(out, "exit");
    }
    out
}

/// FRR on this host: the rendered file, a reload, and `vtysh` for the answers.
pub struct FrrSpeaker {
    /// `/etc/frr/frr.conf` in production; a scratch path in tests.
    pub config: std::path::PathBuf,
}

impl FrrSpeaker {
    pub fn new() -> Self {
        Self {
            config: "/etc/frr/frr.conf".into(),
        }
    }
}

impl Default for FrrSpeaker {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl BgpSpeaker for FrrSpeaker {
    async fn apply(&self, desired: &BgpDesired) -> Result<()> {
        // Debian ships FRR with `bgpd=no`, and a daemon that is not started
        // reads every config in silence. Turned on here, next to the file that
        // needs it, so "install frr" is the whole of what an operator does by
        // hand. Only ever no→yes: this agent starts daemons it needs and stops
        // none it does not own.
        let daemons = self.config.with_file_name("daemons");
        if let Ok(current) = tokio::fs::read_to_string(&daemons).await {
            if current.contains("bgpd=no") || current.contains("staticd=no") {
                let turned_on = current
                    .replace("bgpd=no", "bgpd=yes")
                    // The blackhole routes below are staticd's to install.
                    .replace("staticd=no", "staticd=yes");
                tokio::fs::write(&daemons, turned_on).await.map_err(|e| {
                    crate::host::HostError::failed(format!(
                        "could not enable bgpd in {}: {e}",
                        daemons.display()
                    ))
                })?;
                let _ = tokio::process::Command::new("systemctl")
                    .args(["restart", "frr"])
                    .output()
                    .await;
            }
        }
        let rendered = render_frr(desired);
        let current = tokio::fs::read_to_string(&self.config)
            .await
            .unwrap_or_default();
        if current == rendered {
            return Ok(());
        }
        tokio::fs::write(&self.config, rendered)
            .await
            .map_err(|e| {
                crate::host::HostError::failed(format!(
                    "could not write {}: {e}",
                    self.config.display()
                ))
            })?;
        // `reload`, not `restart`: FRR diffs the file against its running
        // state, so an unchanged neighbour keeps its session — a restart on
        // every prefix change would flap the very announcements this exists
        // to keep steady.
        let output = tokio::process::Command::new("systemctl")
            .args(["reload-or-restart", "frr"])
            .output()
            .await
            .map_err(|e| crate::host::HostError::failed(format!("systemctl: {e}")))?;
        if !output.status.success() {
            return Err(crate::host::HostError::failed(format!(
                "frr would not take the config: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(())
    }

    async fn is_speaking(&self) -> bool {
        match tokio::fs::read_to_string(&self.config).await {
            Ok(current) => current.starts_with(WRITTEN_BY_US) && current.contains("\nrouter bgp "),
            Err(_) => false,
        }
    }

    async fn observe(&self) -> Result<BTreeMap<String, PeerObservation>> {
        let output = tokio::process::Command::new("vtysh")
            .args(["-c", "show bgp summary json"])
            .output()
            .await
            .map_err(|e| crate::host::HostError::failed(format!("vtysh: {e}")))?;
        if !output.status.success() {
            return Err(crate::host::HostError::failed(format!(
                "vtysh would not answer: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|e| {
            crate::host::HostError::failed(format!("bgp summary was not json: {e}"))
        })?;
        let mut peers = BTreeMap::new();
        // Both families: a v4 neighbour carrying the v6 family appears twice,
        // and `Established` on either is the session being up.
        for family in ["ipv4Unicast", "ipv6Unicast"] {
            let Some(list) = parsed.get(family).and_then(|f| f.get("peers")) else {
                continue;
            };
            let Some(map) = list.as_object() else {
                continue;
            };
            for (peer, p) in map {
                let state = p
                    .get("state")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let announced = p
                    .get("pfxSnt")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0);
                let entry: &mut PeerObservation = peers.entry(peer.clone()).or_default();
                if entry.state != "Established" {
                    entry.state = state;
                }
                entry.announced += announced as u32;
            }
        }
        Ok(peers)
    }
}

#[cfg(test)]
mod what_the_cell_announces {
    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName},
        resources::{
            BgpPeerSpec, BgpPeerStatus, FloatingIpSpec, FloatingIpStatus, NetworkSpec,
            NetworkStatus, Resource, SubnetSpec, SubnetStatus,
        },
    };

    use super::*;

    fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", "cell-1"),
        )
    }

    fn peer(name: &str, node: &str) -> BgpPeer {
        Resource::new(
            meta(name),
            BgpPeerSpec {
                peer: "10.10.10.1".into(),
                peer_as: 65000,
                local_as: 65010,
                node: node.into(),
                ..Default::default()
            },
            BgpPeerStatus::default(),
        )
    }

    fn network(name: &str, external: bool) -> Network {
        let spec = NetworkSpec {
            external,
            ..Default::default()
        };
        Resource::new(meta(name), spec, NetworkStatus::default())
    }

    fn subnet(name: &str, network: &str, cidr: &str) -> Subnet {
        Resource::new(
            meta(name),
            SubnetSpec {
                network: network.into(),
                cidr: cidr.into(),
                gateway: String::new(),
                dns: vec![],
                reserved: vec![],
            },
            SubnetStatus::default(),
        )
    }

    fn floating(name: &str, address: &str, port: &str) -> FloatingIp {
        routed(name, address, port)
    }

    /// A `Routed`/`FromHost` address on the public subnet — the shape whose
    /// host route the node holding the guest announces.
    fn routed(name: &str, address: &str, port: &str) -> FloatingIp {
        let spec = FloatingIpSpec {
            subnet: "subnets/public-v4".into(),
            address: Some(address.to_string()),
            port: port.to_string(),
            delivery: velstra_cloud_model::public::Delivery::Routed,
            announce: Some(velstra_cloud_model::public::Announce::FromHost),
            ..Default::default()
        };
        Resource::new(meta(name), spec, FloatingIpStatus::default())
    }

    fn translated(name: &str, address: &str, port: &str) -> FloatingIp {
        let mut f = routed(name, address, port);
        f.spec.delivery = velstra_cloud_model::public::Delivery::Nat;
        f
    }

    /// A port whose guest is observed on `node`.
    fn port_on(name: &str, node: &str) -> velstra_cloud_model::resources::Port {
        let mut p = velstra_cloud_model::resources::Port::new(
            meta(name),
            velstra_cloud_model::resources::PortSpec::default(),
            velstra_cloud_model::resources::PortStatus::default(),
        );
        p.status.node = Some(node.to_string());
        p
    }

    #[test]
    fn announcements_are_derived_not_listed() {
        let desired = desired_for(
            "gw-1",
            &[
                peer("bgp-peers/edge", "gw-1"),
                peer("bgp-peers/other", "gw-2"),
            ],
            &[
                network("networks/public", true),
                network("networks/lan", false),
            ],
            &[
                subnet("subnets/public-v4", "networks/public", "203.0.113.0/24"),
                subnet("subnets/public-v6", "networks/public", "2001:db8:77::/64"),
                subnet("subnets/lan", "networks/lan", "10.0.0.0/24"),
            ],
            &[
                floating(
                    "projects/p1/floatingips/a",
                    "203.0.113.7",
                    "projects/p1/ports/x",
                ),
                // In front of nothing: a reservation, not a reachable address.
                floating("projects/p1/floatingips/b", "203.0.113.8", ""),
            ],
            &[port_on("projects/p1/ports/x", "gw-1")],
            &[],
            false,
        );
        // Only this node's session; the other machine's is not ours to speak.
        assert_eq!(desired.sessions.len(), 1);
        assert_eq!(desired.networks_v4, vec!["203.0.113.0/24"]);
        assert_eq!(desired.networks_v6, vec!["2001:db8:77::/64"]);
        assert_eq!(desired.hosts_v4, vec!["203.0.113.7/32"]);
        assert!(desired.hosts_v6.is_empty());
        // The tenant network stays the cell's own business.
        assert!(!desired.networks_v4.contains(&"10.0.0.0/24".to_string()));
    }

    /// **Only the addresses this node can deliver are announced.**
    ///
    /// Every peered node used to announce every bound floating IP in the cell.
    /// A `Nat` address is answered for at the edge and translated by nothing
    /// on this datapath — announcing it hands the upstream a route to an
    /// address this node will never answer. A `Routed` one whose guest is on
    /// another machine is a black hole from whichever next hop the upstream
    /// picks.
    #[test]
    fn only_the_addresses_this_node_can_deliver_are_announced() {
        let desired = desired_for(
            "gw-1",
            &[peer("bgp-peers/edge", "gw-1")],
            &[network("networks/public", true)],
            &[subnet(
                "subnets/public-v4",
                "networks/public",
                "203.0.113.0/24",
            )],
            &[
                routed(
                    "projects/p1/floatingips/here",
                    "203.0.113.7",
                    "projects/p1/ports/here",
                ),
                routed(
                    "projects/p1/floatingips/elsewhere",
                    "203.0.113.8",
                    "projects/p1/ports/elsewhere",
                ),
                translated(
                    "projects/p1/floatingips/nat",
                    "203.0.113.9",
                    "projects/p1/ports/here",
                ),
            ],
            &[
                port_on("projects/p1/ports/here", "gw-1"),
                port_on("projects/p1/ports/elsewhere", "gw-2"),
            ],
            &[],
            false,
        );
        assert_eq!(
            desired.hosts_v4,
            vec!["203.0.113.7/32"],
            "an address this node does not deliver was announced"
        );
    }

    /// The file is lines, and one prefix is one of them.
    #[test]
    fn what_is_announced_is_an_address_and_never_a_text() {
        const PORT: &str = "projects/p1/ports/x";
        let desired = desired_for(
            "gw-1",
            &[peer("bgp-peers/edge", "gw-1")],
            &[network("networks/public", true)],
            &[
                subnet("subnets/public-v4", "networks/public", " 203.0.113.9/24"),
                subnet("subnets/b", "networks/public", "198.51.100.0/24\n!"),
            ],
            &[
                floating("projects/p1/floatingips/a", "2001:DB8::7", PORT),
                floating("projects/p1/floatingips/b", "203.0.113.7\n!", PORT),
            ],
            &[port_on(PORT, "gw-1")],
            &[],
            false,
        );
        assert_eq!(desired.networks_v4, vec!["203.0.113.0/24"]);
        assert_eq!(desired.hosts_v6, vec!["2001:db8::7/128"]);
        assert!(desired.hosts_v4.is_empty());
    }

    #[test]
    fn a_node_with_no_session_says_nothing_at_all() {
        let desired = desired_for(
            "gw-1",
            &[peer("bgp-peers/edge", "gw-2")],
            &[network("networks/public", true)],
            &[subnet(
                "subnets/public-v4",
                "networks/public",
                "203.0.113.0/24",
            )],
            &[],
            &[],
            &[],
            false,
        );
        assert!(desired.sessions.is_empty());
        assert!(desired.networks_v4.is_empty() && desired.hosts_v4.is_empty());
        // Rendered, that is a file with no `router bgp` block at all — the
        // silence an agent writes once the last session naming it is gone.
        assert!(!render_frr(&desired).contains("router bgp"));
    }

    #[test]
    fn the_router_id_is_the_nodes_own_and_stable() {
        let a = router_id_for("horst");
        let b = router_id_for("peter");
        assert_ne!(a, b, "two gateways in one AS presented as one router");
        assert_eq!(a, router_id_for("horst"));
        assert!(a.starts_with("10.255."), "{a}");
        let conf = render_frr(&desired_for(
            "horst",
            &[peer("bgp-peers/edge", "horst")],
            &[network("networks/public", true)],
            &[subnet(
                "subnets/public-v4",
                "networks/public",
                "203.0.113.0/24",
            )],
            &[],
            &[],
            &[],
            false,
        ));
        assert!(conf.contains(&format!(" bgp router-id {a}")), "{conf}");
    }

    #[test]
    fn a_password_and_a_distance_reach_the_neighbour_line() {
        let mut p = peer("bgp-peers/edge", "gw-1");
        p.spec.password = Some("s3cret".into());
        p.spec.multihop = Some(3);
        let conf = render_frr(&desired_for(
            "gw-1",
            &[p.clone()],
            &[],
            &[],
            &[],
            &[],
            &[],
            false,
        ));
        assert!(
            conf.contains(" neighbor 10.10.10.1 password s3cret"),
            "{conf}"
        );
        assert!(
            conf.contains(" neighbor 10.10.10.1 ebgp-multihop 3"),
            "{conf}"
        );
        // An empty password and a distance of one are the defaults spelled
        // out, and the defaults render as nothing.
        p.spec.password = Some(String::new());
        p.spec.multihop = Some(1);
        let conf = render_frr(&desired_for("gw-1", &[p], &[], &[], &[], &[], &[], false));
        assert!(
            !conf.contains("password") && !conf.contains("multihop"),
            "{conf}"
        );
    }

    #[test]
    fn the_rendered_config_is_stable_and_says_the_prefixes() {
        let desired = desired_for(
            "gw-1",
            &[peer("bgp-peers/edge", "gw-1")],
            &[network("networks/public", true)],
            &[
                subnet("subnets/public-v4", "networks/public", "203.0.113.0/24"),
                subnet("subnets/public-v6", "networks/public", "2001:db8:77::/64"),
            ],
            &[floating(
                "projects/p1/floatingips/a",
                "203.0.113.7",
                "projects/p1/ports/x",
            )],
            // The guest holding the address is here: only then is the host
            // route this node's to announce.
            &[port_on("projects/p1/ports/x", "gw-1")],
            &[],
            false,
        );
        let conf = render_frr(&desired);
        assert!(conf.contains("router bgp 65010"), "{conf}");
        assert!(conf.contains(" no bgp ebgp-requires-policy"), "{conf}");
        assert!(conf.contains("ip route 203.0.113.0/24 blackhole"), "{conf}");
        assert!(
            conf.contains("ipv6 route 2001:db8:77::/64 blackhole"),
            "{conf}"
        );
        assert!(
            conf.contains("neighbor 10.10.10.1 remote-as 65000"),
            "{conf}"
        );
        assert!(conf.contains("  network 203.0.113.0/24"), "{conf}");
        assert!(conf.contains("  network 203.0.113.7/32"), "{conf}");
        assert!(conf.contains("  network 2001:db8:77::/64"), "{conf}");
        // Stable: the same objects render the same bytes, which is what lets
        // the speaker skip the reload on a settled cell.
        assert_eq!(conf, render_frr(&desired));
    }
}
