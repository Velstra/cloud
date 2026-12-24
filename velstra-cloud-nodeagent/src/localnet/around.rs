//! The networks this node is on itself, and what follows from them for a segment.
//!
//! A segment is a bridge and a route in the routing table the node's own networks are
//! in. With a range that overlaps one of them, one of the two is reached and the other
//! is not: the guest's neighbours, or the machines the node talks to. So a new segment
//! is not set up on such a range. One that has guests already is left as it is and
//! reported, because taking it down would cut them off.
//!
//! It is looked at on every pass, so an address or a route the node gets later is seen
//! as well as one it had from the beginning.
//!
//! The default route does not count, and neither does a network behind another router:
//! those are wide by nature, and the node is not on them. What it needs there is kept
//! free one address at a time: see [`crate::keeping`].

use std::{collections::BTreeSet, net::IpAddr};

use serde_json::Value;
use velstra_cloud_model::{network::Cidr, resources::HostNetwork};

use super::{LocalNet, Segment};
use crate::{
    datapath::{interface_for, is_an_interface_of},
    host::{HostError, Result},
    hostguard::{On, networks},
    keeping::Kept,
};

/// The widest route that is a default route in pieces: `0.0.0.0/1` and its other half,
/// or `2000::/3`, as a tunnel for everything writes them.
const DEFAULT_IN_PIECES: u8 = 3;

/// The reason a port carries when its range is already somebody else's here.
pub const RANGE_IN_USE: &str = "AddressRangeInUse";
/// The same when it is on a network of the node.
pub const RANGE_ON_NODE: &str = "AddressRangeOnNode";
/// The same when the cell gives it to no guest.
pub const RANGE_RESERVED: &str = "AddressRangeReserved";
/// The same while the node cannot tell which networks it is on.
pub const NODE_NETWORKS_UNKNOWN: &str = "NodeNetworksUnknown";

/// What a range is in the way of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum With {
    /// Another segment on this node. Whose it is is not said.
    Segment,
    /// A network this node is on.
    Node(On),
    /// An address this node has to reach itself, and what is there.
    Needed(IpAddr, String),
    /// A range the operator of the cell gives to no guest.
    Reserved(Cidr),
    /// Nobody can say: the node's networks cannot be read.
    Unknown,
}

/// A port whose range overlaps something on this node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InUse {
    /// The port's own subnet.
    pub subnet: String,
    /// Its range, as the network address and prefix — the port's own range,
    /// never the other subnet's name: that belongs to another tenant.
    pub range: String,
    /// Its segment was already up when the overlap was found, and stays up.
    /// `false` is the ordinary case: the port gets no segment at all.
    pub standing: bool,
    pub with: With,
}

impl InUse {
    pub fn reason(&self) -> &'static str {
        match self.with {
            With::Segment => RANGE_IN_USE,
            With::Node(_) | With::Needed(..) => RANGE_ON_NODE,
            With::Reserved(_) => RANGE_RESERVED,
            With::Unknown => NODE_NETWORKS_UNKNOWN,
        }
    }

    /// What it means for the guest on this port, and what can be done.
    pub fn message(&self) -> String {
        let range = &self.range;
        let what_to_do = "Move this guest to another node, or give its subnet a range of its own.";
        let no_network =
            "so this node gives this port no segment and the guest has no network here";
        match (&self.with, self.standing) {
            (With::Segment, true) => format!(
                "{range} overlaps another network on this node. Both were already up and both \
                 are left as they are, but an address in the overlap may reach the other \
                 network's guest. {what_to_do}"
            ),
            (With::Segment, false) => format!(
                "{range} is already in use on this node by another network, {no_network}. \
                 {what_to_do}"
            ),
            (With::Node(on), true) => format!(
                "{range} overlaps {}, which this node is on through {}. The segment was already \
                 up and is left as it is, but an address in the overlap leads to only one of \
                 the two. {what_to_do}",
                on.range.range(),
                on.interface
            ),
            (With::Node(on), false) => format!(
                "{range} overlaps {}, which this node is on through {}, {no_network}. {what_to_do}",
                on.range.range(),
                on.interface
            ),
            (With::Needed(at, what), true) => format!(
                "{range} holds {at}, where this node reaches {what}. The segment was already up \
                 and is left as it is, but the address leads to only one of the two. {what_to_do}"
            ),
            (With::Needed(at, what), false) => format!(
                "{range} holds {at}, where this node reaches {what}, {no_network}. {what_to_do}"
            ),
            (With::Reserved(reserved), true) => format!(
                "{range} overlaps {}, which this cell gives to no guest. The segment was already \
                 up and is left as it is. {what_to_do}",
                reserved.range()
            ),
            (With::Reserved(reserved), false) => format!(
                "{range} overlaps {}, which this cell gives to no guest, {no_network}. \
                 {what_to_do}",
                reserved.range()
            ),
            (With::Unknown, _) => {
                format!("this node cannot read which networks it is on, {no_network} until it can")
            }
        }
    }
}

/// The first of these networks a range overlaps.
pub(crate) fn overlapped<'a>(range: &Cidr, networks: &'a [On]) -> Option<&'a On> {
    networks.iter().find(|on| on.range.overlaps(range))
}

/// For the node's own report. What is kept free beside its networks has no interface,
/// and is left out where it is on one of them.
pub fn as_reported(networks: &[On], kept: &Kept) -> Vec<HostNetwork> {
    let on = networks.iter().map(|on| HostNetwork {
        interface: on.interface.clone(),
        range: on.range.range(),
    });
    let known = |range: &Cidr| {
        let around =
            |on: &On| on.range.prefix_len <= range.prefix_len && on.range.contains(range.network());
        networks.iter().any(around)
    };
    let beside = kept.ranges().filter(|range| !known(range));
    let beside = beside.map(|range| HostNetwork {
        interface: String::new(),
        range: range.range(),
    });
    let reported: BTreeSet<HostNetwork> = on.chain(beside).collect();
    reported.into_iter().collect()
}

/// What this machine is by itself, and what it carries for its guests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Itself {
    /// The networks it is on by its addresses and by its routes, without its guests'
    /// segments.
    pub networks: Vec<On>,
    /// Its own addresses.
    pub addresses: BTreeSet<IpAddr>,
    /// The routers its own routes lead through.
    pub routers: BTreeSet<IpAddr>,
    /// The single addresses that are on the bridges of its segments, or lead there. Not
    /// what leads to a guest by its own wire: that is the address of the guest.
    pub carried: BTreeSet<IpAddr>,
}

impl Itself {
    /// From `ip -j addr show` and `ip -j route show`. `bridges` and `taps` are what the
    /// names of its guests' bridges and wires begin with.
    fn seen(shown: &Value, routes: &[Value], bridges: &str, taps: &str) -> Self {
        let wires = wires(shown, taps);
        let is_bridge = |name: &str| is_an_interface_of(bridges, name);
        let is_guests = |name: &str| is_bridge(name) || wires.contains(name);
        let mut found = Self {
            networks: networks(shown, &is_guests),
            ..Self::default()
        };
        let text = |name: &Value| name.as_str().unwrap_or_default().to_string();
        for link in shown.as_array().into_iter().flatten() {
            for address in link["addr_info"].as_array().into_iter().flatten() {
                let Some(at) = at(&address["local"]) else {
                    continue;
                };
                let whole =
                    address["prefixlen"].as_u64() == Some(if at.is_ipv4() { 32 } else { 128 });
                let name = text(&link["ifname"]);
                if !is_guests(&name) {
                    found.addresses.insert(at);
                } else if whole && is_bridge(&name) {
                    found.carried.insert(at);
                }
            }
        }
        for routes in routes {
            found.networks.extend(connected(routes, &is_guests));
            for route in routes.as_array().into_iter().flatten() {
                let device = text(&route["dev"]);
                if is_guests(&device) {
                    found
                        .carried
                        .extend(host_route(route).filter(|_| is_bridge(&device)));
                    continue;
                }
                let hops = route["nexthops"].as_array().into_iter().flatten();
                let via = hops.chain([route]);
                let via = via.filter_map(|hop| at(&hop["gateway"]).or(at(&hop["via"]["host"])));
                found.routers.extend(via);
            }
        }
        found
    }
}

/// The wires of guests. Each says which port it is for, and its name follows from that:
/// another interface of the machine may begin the same way.
fn wires(shown: &Value, taps: &str) -> BTreeSet<String> {
    let links = shown.as_array().into_iter().flatten();
    links
        .filter_map(|link| Some((link["ifname"].as_str()?, link["ifalias"].as_str()?)))
        .filter(|(name, port)| *name == interface_for(taps, port))
        .map(|(name, _)| name.to_string())
        .collect()
}

fn at(text: &Value) -> Option<IpAddr> {
    text.as_str()?.parse().ok()
}

/// The one address this route is for, if nobody but an agent made it.
fn host_route(route: &Value) -> Option<IpAddr> {
    let by_the_kernel = route["protocol"] == "kernel";
    at(&route["dst"]).filter(|_| !by_the_kernel)
}

impl LocalNet {
    /// `taps` is what the names of its guests' wires begin with: a fabric routes to them.
    pub async fn itself(&self, taps: &str) -> Result<Itself> {
        let shown = self.told(&["-j", "addr", "show"]).await?;
        let mut routes = Vec::new();
        for family in ["-4", "-6"] {
            let table = ["-j", family, "route", "show", "table", "main"];
            routes.push(self.told(&table).await?);
        }
        Ok(Itself::seen(&shown, &routes, &self.prefix, taps))
    }

    /// Take away the routes to single addresses on these segments that none of them
    /// has. An address that went to another node, or that this one may not carry, is
    /// not reached here any more.
    pub(super) async fn leave_routes(&self, segments: &[Segment]) {
        for family in ["-4", "-6"] {
            let table = ["-j", family, "route", "show", "table", "main"];
            let Ok(routes) = self.told(&table).await else {
                continue;
            };
            for route in routes.as_array().into_iter().flatten() {
                let device = route["dev"].as_str().unwrap_or_default();
                let segment = segments
                    .iter()
                    .find(|s| self.bridge_for(&s.subnet) == device);
                let (Some(segment), Some(at)) = (segment, host_route(route)) else {
                    continue;
                };
                if segment.public.contains(&at) {
                    continue;
                }
                let step = [family, "route", "del", &at.to_string(), "dev", device];
                if let Err(error) = self.ip(&step).await {
                    tracing::warn!(%error, "could not take away a route to a public address");
                }
            }
        }
    }

    async fn told(&self, args: &[&str]) -> Result<Value> {
        let out = self.ip_output(args).await?;
        // Nothing at all is how some versions say that there is nothing.
        if out.trim_ascii().is_empty() {
            return Ok(Value::Array(Vec::new()));
        }
        serde_json::from_slice(&out)
            .map_err(|e| HostError::failed(format!("reading `ip {}`: {e}", args.join(" "))))
    }
}

/// The networks a machine reaches without a router, from `ip -j route show`.
fn connected(routes: &Value, is_guests: &dyn Fn(&str) -> bool) -> Vec<On> {
    let mut out = Vec::new();
    for route in routes.as_array().into_iter().flatten() {
        let Some(range) = route["dst"].as_str().and_then(destination) else {
            continue;
        };
        if range.prefix_len <= DEFAULT_IN_PIECES || is_link_local(&range) {
            continue;
        }
        let several = route["nexthops"].as_array();
        for hop in several.into_iter().flatten().chain([route]) {
            let has_router = !(hop["gateway"].is_null() && hop["via"].is_null());
            let Some(interface) = hop["dev"].as_str().filter(|_| !has_router) else {
                continue;
            };
            if is_guests(interface) {
                continue;
            }
            out.push(On {
                interface: interface.to_string(),
                range,
            });
        }
    }
    out
}

/// `10.0.0.0/24`, or `10.0.0.7` for one address. `default` is neither.
fn destination(text: &str) -> Option<Cidr> {
    match text.contains('/') {
        true => Cidr::parse(text).ok(),
        false => text.parse().ok().map(Cidr::host),
    }
}

/// Every interface has these by itself, and no two of them are one network.
fn is_link_local(range: &Cidr) -> bool {
    match range.address {
        std::net::IpAddr::V4(at) => at.is_link_local(),
        std::net::IpAddr::V6(at) => at.is_unicast_link_local() || at.is_multicast(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn said(on: &[On]) -> Vec<String> {
        let line = |on: &On| format!("{} {}", on.interface, on.range.range());
        on.iter().map(line).collect()
    }

    fn bridges(name: &str) -> bool {
        name.starts_with("vbr")
    }

    /// A wire is known by the port it is for, and the machine's own interfaces stay its
    /// own whatever their names begin with.
    #[test]
    fn only_what_the_agent_made_is_its_guests() {
        let port = "projects/p1/ports/web";
        let tap = interface_for("vt", port);
        let bridge = interface_for("vbr", "projects/p1/subnets/s1");
        let link = |name: &str, alias: Option<&str>, at: &str, length: u8| {
            json!({ "ifname": name, "ifalias": alias, "addr_info": [
                { "family": "inet", "local": at, "prefixlen": length, "scope": "global" },
            ] })
        };
        let shown = json!([
            link("vtep1000", None, "10.9.0.2", 24),
            link("vtun0", Some("projects/p1/ports/web"), "10.8.0.2", 24),
            link("vbridge", None, "10.7.0.2", 24),
            link(&tap, Some(port), "10.6.0.2", 32),
            link(&bridge, None, "10.5.0.9", 32),
        ]);
        let routes = json!([
            { "dst": "10.4.0.7", "dev": tap, "flags": [] },
            { "dst": "10.3.0.7", "dev": bridge, "flags": [] },
        ]);
        let seen = Itself::seen(&shown, &[routes], "vbr", "vt");
        let all = |text: &[&str]| -> BTreeSet<IpAddr> {
            text.iter().map(|at| at.parse().unwrap()).collect()
        };
        assert_eq!(seen.addresses, all(&["10.9.0.2", "10.8.0.2", "10.7.0.2"]));
        assert_eq!(
            said(&seen.networks),
            [
                "vtep1000 10.9.0.0/24",
                "vtun0 10.8.0.0/24",
                "vbridge 10.7.0.0/24"
            ]
        );
        assert_eq!(seen.carried, all(&["10.5.0.9", "10.3.0.7"]));
    }

    /// As `ip` prints them.
    #[test]
    fn a_node_is_on_what_it_reaches_without_a_router() {
        let routes = json!([
            { "dst": "default", "gateway": "10.9.0.1", "dev": "eth0", "flags": [] },
            { "dst": "10.9.0.0/24", "dev": "eth0", "protocol": "kernel", "scope": "link",
              "prefsrc": "10.9.0.2", "flags": [] },
            { "dst": "10.8.0.0/16", "dev": "wg0", "scope": "link", "flags": [] },
            { "dst": "10.7.0.1", "dev": "eth1", "scope": "link", "flags": ["linkdown"] },
            { "dst": "10.6.0.0/16", "gateway": "10.9.0.3", "dev": "eth0", "flags": [] },
            { "dst": "10.5.0.0/16", "via": { "family": "inet6", "host": "fe80::1" },
              "dev": "eth0", "flags": [] },
            { "type": "blackhole", "dst": "10.4.0.0/16", "flags": [] },
            { "dst": "10.1.0.0/24", "dev": "vbr1a2b", "scope": "link", "flags": [] },
            { "dst": "169.254.0.0/16", "dev": "eth0", "scope": "link", "flags": [] },
        ]);
        assert_eq!(
            said(&connected(&routes, &bridges)),
            ["eth0 10.9.0.0/24", "wg0 10.8.0.0/16", "eth1 10.7.0.1/32"]
        );
        let routes = json!([
            { "dst": "fd00:9::/64", "dev": "eth0", "protocol": "kernel", "flags": [] },
            { "dst": "fe80::/64", "dev": "eth0", "protocol": "kernel", "flags": [] },
            { "dst": "default", "gateway": "fe80::1", "dev": "eth0", "flags": [] },
        ]);
        assert_eq!(said(&connected(&routes, &bridges)), ["eth0 fd00:9::/64"]);
    }

    /// A tunnel for everything takes the default route in pieces. It is no network
    /// this node is on.
    #[test]
    fn a_default_route_in_pieces_is_still_one() {
        let routes = json!([
            { "dst": "0.0.0.0/1", "dev": "tun0", "flags": [] },
            { "dst": "128.0.0.0/1", "dev": "tun0", "flags": [] },
            { "dst": "2000::/3", "dev": "tun0", "flags": [] },
            { "dst": "0.0.0.0/0", "dev": "ppp0", "flags": [] },
        ]);
        assert_eq!(connected(&routes, &bridges), []);
    }

    /// Several ways to one network: those without a router are the node's own.
    #[test]
    fn a_route_over_several_interfaces_counts_for_each() {
        let routes = json!([{ "dst": "10.9.0.0/24", "flags": [], "nexthops": [
            { "dev": "eth0", "weight": 1, "flags": [] },
            { "gateway": "10.3.0.1", "dev": "eth1", "weight": 1, "flags": [] },
        ] }]);
        assert_eq!(said(&connected(&routes, &bridges)), ["eth0 10.9.0.0/24"]);
    }

    /// The address says it and the route says it, and the node says it once.
    #[test]
    fn a_network_is_reported_once() {
        let on = |interface: &str, range: &str| On {
            interface: interface.into(),
            range: Cidr::parse(range).unwrap(),
        };
        let networks = [
            on("eth1", "10.9.0.0/24"),
            on("eth0", "10.9.0.2/24"),
            on("eth0", "10.9.0.0/24"),
        ];
        let at = |text: &str| (text.parse().unwrap(), "etcd:2379".to_string());
        let kept = Kept {
            needed: vec![at("10.9.0.7"), at("10.8.0.7")],
            reserved: vec![Cidr::parse("10.0.0.0/12").unwrap()],
        };
        let reported = as_reported(&networks, &kept);
        let said: Vec<String> = reported
            .iter()
            .map(|n| format!("{} {}", n.interface, n.range))
            .collect();
        let expected = [
            " 10.0.0.0/12",
            " 10.8.0.7/32",
            "eth0 10.9.0.0/24",
            "eth1 10.9.0.0/24",
        ];
        assert_eq!(said, expected);
    }
}
