//! What a guest may want from the machine it runs on, and where that machine
//! forwards it.
//!
//! A guest's frames arrive at its node, over IPv4 and over the IPv6 link-local
//! address every interface has by itself. And a node that forwards for its
//! guests does so with its own address on what they send.
//!
//! So this table is about the guests' side of the machine as a whole. Nothing in
//! it comes from a tenant, which is why it stands in a table of its own: no rule
//! somebody wrote can keep it from being loaded. A drop here is final whatever
//! the operator's own tables accept, because an accept in nftables ends one chain
//! and a drop ends the packet.
//!
//! What one segment of this node may do to another is not here. That depends on
//! the public addresses the guests hold: see [`crate::nftfilter::Isolation`].

use std::{collections::BTreeMap, net::SocketAddr, time::Duration};

use serde_json::Value;
use velstra_cloud_model::network::Cidr;

/// The table this module owns, and nothing else writes.
pub const TABLE: &str = "velstra-host";

/// How long a name may take to resolve before what it led to last time is used.
const PATIENCE: Duration = Duration::from_secs(2);

/// What this node was told about its guests' side when it started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostGuard {
    /// What the names of its taps begin with.
    pub taps: String,
    /// What the names of its bridges begin with, on a node that is a first hop.
    pub bridges: Option<String>,
    /// Whether a frame that enters on a tap may be routed. On a fabric the
    /// datapath decides that and not this table.
    pub routes_taps: bool,
    /// Where the metadata service listens.
    pub metadata: SocketAddr,
    /// Networks no guest may be forwarded to.
    pub denied: Vec<Cidr>,
    /// Networks guests may be forwarded to although this node is on them.
    pub allowed: Vec<Cidr>,
    /// Where the cell's API and its store are, as `host:port`. No guest is
    /// forwarded there.
    pub cell: Vec<String>,
    /// The one of them guests may use after all, when somebody said so.
    pub open_api: Option<String>,
}

/// What this node finds out by itself, and has to look at again on every pass:
/// an address added to it later is as much its own as the first one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Around {
    /// The networks this machine is on, without the guests' own.
    pub connected: Vec<Cidr>,
    /// Those of them its default route leads through.
    pub way_out: Vec<Cidr>,
    /// Where each endpoint of the cell leads.
    pub resolved: BTreeMap<String, Vec<SocketAddr>>,
}

impl HostGuard {
    /// Whether the prefixes can stand in a rule. An empty one would match every
    /// interface of the machine, its uplink included.
    pub fn check(&self) -> Result<(), String> {
        let fits = |prefix: &str| {
            !prefix.is_empty()
                && prefix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        match self.own_interfaces().find(|p| !fits(p)) {
            Some(prefix) => Err(format!(
                "`{prefix}` cannot be the prefix of this node's interfaces: letters, digits, \
                 `-`, `_` and `.` only, and at least one of them"
            )),
            None => Ok(()),
        }
    }

    fn own_interfaces(&self) -> impl Iterator<Item = &str> {
        std::iter::once(&self.taps)
            .chain(&self.bridges)
            .map(String::as_str)
    }

    /// Look at this machine. `peers` are the other machines of the cell, and
    /// `before` is what was seen last time, for the names that do not resolve.
    pub async fn look_around(&self, peers: &[String], before: &Around) -> Result<Around, String> {
        let addresses = ip(&["-j", "addr", "show"]).await?;
        let is_guests = |name: &str| self.own_interfaces().any(|own| name.starts_with(own));
        let on = networks(&addresses, &is_guests);
        let mut way_out = Vec::new();
        for (family, v6) in [("-4", false), ("-6", true)] {
            let routes = ip(&["-j", family, "route", "show", "default"]).await?;
            let on: Vec<On> = on
                .iter()
                .filter(|n| n.range.address.is_ipv6() == v6)
                .cloned()
                .collect();
            way_out.extend(leading_out(&routes, &on));
        }
        let mut resolved = BTreeMap::new();
        for endpoint in self.cell.iter().chain(peers) {
            let found = match resolve(endpoint).await {
                Some(found) => found,
                None => before.resolved.get(endpoint).cloned().unwrap_or_default(),
            };
            resolved.insert(endpoint.clone(), found);
        }
        Ok(Around {
            connected: on.into_iter().map(|n| n.range).collect(),
            way_out,
            resolved,
        })
    }

    /// The destinations guests are forwarded to and the ones they are not, for the
    /// log of this node.
    pub fn said(&self, around: &Around) -> (String, String) {
        let list = |passes: bool| {
            let of = self.destinations(around);
            let ranges = of.iter().filter(|(_, p)| *p == passes);
            ranges.map(|(r, _)| r.range()).collect::<Vec<_>>().join(" ")
        };
        (list(true), list(false))
    }

    /// The whole table. `services` is what the balancer of this node listens on.
    pub fn ruleset(&self, around: &Around, services: &[SocketAddr]) -> String {
        let mut out = format!("add table inet {TABLE}\ndelete table inet {TABLE}\n");
        out.push_str(&format!("table inet {TABLE} {{\n"));
        let api = self.opened(around);
        for (name, of) in [("services", services), ("api", &api)] {
            out.push_str(&set(&format!("{name}4"), "ipv4_addr", of, false));
            out.push_str(&set(&format!("{name}6"), "ipv6_addr", of, true));
        }
        out.push_str(&self.input(&api));
        out.push_str(&self.forward(around));
        out.push_str("}\n");
        out
    }

    /// Where the API answers, on a node whose guests may use it.
    fn opened(&self, around: &Around) -> Vec<SocketAddr> {
        self.open_api
            .as_ref()
            .and_then(|api| around.resolved.get(api))
            .cloned()
            .unwrap_or_default()
    }

    fn input(&self, api: &[SocketAddr]) -> String {
        let mut out = String::from(
            "  chain input {\n    type filter hook input priority filter - 5; policy accept;\n",
        );
        for prefix in self.own_interfaces() {
            out.push_str(&format!("    iifname \"{prefix}*\" jump to-host\n"));
        }
        out.push_str("  }\n  chain to-host {\n");
        // The answer to what the node itself began: a health check, or the
        // balancer on its way to a member.
        out.push_str("    ct direction reply ct state established,related accept\n");
        out.push_str("    udp dport 67 accept\n");
        let resolver = crate::metadata::ADDRESS;
        out.push_str(&format!("    ip daddr {resolver} udp dport 53 accept\n"));
        let (at, port) = (self.metadata.ip(), self.metadata.port());
        let family = if at.is_ipv6() { "ip6" } else { "ip" };
        match at.is_unspecified() {
            true => out.push_str(&format!("    tcp dport {port} accept\n")),
            false => out.push_str(&format!(
                "    {family} daddr {at} tcp dport {port} accept\n"
            )),
        }
        // Without these no IPv6 neighbour finds this node at all.
        out.push_str(
            "    icmpv6 type { nd-router-solicit, nd-neighbor-solicit, nd-neighbor-advert } accept\n",
        );
        out.push_str("    ip daddr . tcp dport @api4 accept\n");
        out.push_str("    ip6 daddr . tcp dport @api6 accept\n");
        // An agent that reaches its API on this very machine has no address of
        // it that means anything to a guest: any of the machine's will do.
        for here in api.iter().filter(|a| a.ip().is_loopback()) {
            out.push_str(&format!("    tcp dport {} accept\n", here.port()));
        }
        // An address of the very interface it came in on: its own gateway answers
        // a ping, and a balancer on its segment takes a connection.
        out.push_str("    fib daddr . iif type != local counter drop\n");
        out.push_str("    icmp type echo-request accept\n");
        out.push_str("    ip6 daddr != fe80::/10 icmpv6 type echo-request accept\n");
        out.push_str("    ip daddr . tcp dport @services4 accept\n");
        out.push_str("    ip6 daddr . tcp dport @services6 accept\n");
        out.push_str("    counter drop\n  }\n");
        out
    }

    fn forward(&self, around: &Around) -> String {
        let mut out = String::from(
            "  chain forward {\n    type filter hook forward priority filter - 5; policy accept;\n",
        );
        out.push_str(&match self.routes_taps {
            true => format!("    iifname \"{}*\" jump from-guest\n", self.taps),
            false => format!("    iifname \"{}*\" counter drop\n", self.taps),
        });
        if let Some(prefix) = &self.bridges {
            out.push_str(&format!("    iifname \"{prefix}*\" jump from-guest\n"));
        }
        out.push_str("  }\n  chain from-guest {\n");
        // To another guest of this node: judged by what they are to each other.
        for prefix in self.own_interfaces() {
            out.push_str(&format!("    oifname \"{prefix}*\" return\n"));
        }
        out.push_str("    ct direction reply ct state established,related return\n");
        out.push_str("    ip daddr . tcp dport @api4 return\n");
        out.push_str("    ip6 daddr . tcp dport @api6 return\n");
        for (range, passes) in self.destinations(around) {
            let family = if range.address.is_ipv6() { "ip6" } else { "ip" };
            let verdict = if passes { "return" } else { "counter drop" };
            out.push_str(&format!("    {family} daddr {} {verdict}\n", range.range()));
        }
        out.push_str("  }\n");
        out
    }

    /// Where guests may be forwarded and where not, in the order it is asked.
    ///
    /// The machines of the cell first, then what somebody wrote, then what this node
    /// found out. Among those written the closest description of a destination
    /// decides, and a no before a yes; among those found the same, and the way out
    /// before the rest.
    fn destinations(&self, around: &Around) -> Vec<(Cidr, bool)> {
        let cell = around
            .resolved
            .values()
            .flatten()
            .map(SocketAddr::ip)
            .filter(|a| !a.is_loopback() && !a.is_unspecified())
            .map(|a| (Cidr::host(a), false));
        let written = closest_first(&[(&self.denied, false), (&self.allowed, true)]);
        let found = closest_first(&[(&around.way_out, true), (&around.connected, false)]);
        let mut out: Vec<(Cidr, bool)> = Vec::new();
        for (range, passes) in cell.chain(written).chain(found) {
            if !out.iter().any(|(r, _)| r.range() == range.range()) {
                out.push((range, passes));
            }
        }
        out
    }
}

/// These ranges with their verdicts, the longest prefix first. Of two that are the
/// same, the one that stands first here.
fn closest_first(of: &[(&Vec<Cidr>, bool)]) -> Vec<(Cidr, bool)> {
    let mut ranges: Vec<(Cidr, bool)> = of
        .iter()
        .flat_map(|(ranges, passes)| ranges.iter().map(|c| (*c, *passes)))
        .collect();
    ranges.sort_by_key(|(range, _)| std::cmp::Reverse(range.prefix_len));
    ranges
}

/// A network this machine is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct On {
    pub interface: String,
    pub range: Cidr,
}

/// The networks of a machine, from `ip -j addr show`, without the ones on
/// interfaces that are its guests'.
pub(crate) fn networks(shown: &Value, is_guests: &dyn Fn(&str) -> bool) -> Vec<On> {
    let mut out = Vec::new();
    for link in shown.as_array().into_iter().flatten() {
        let name = link["ifname"].as_str().unwrap_or_default();
        if is_guests(name) {
            continue;
        }
        for address in link["addr_info"].as_array().into_iter().flatten() {
            // On a link between two machines the network is what is at the other
            // end of it.
            let at = address["address"].as_str().or(address["local"].as_str());
            let length = address["prefixlen"].as_u64();
            let (Some(at), Some(length), Some("global")) = (at, length, address["scope"].as_str())
            else {
                continue;
            };
            if let Ok(range) = Cidr::parse(&format!("{at}/{length}")) {
                out.push(On {
                    interface: name.to_string(),
                    range,
                });
            }
        }
    }
    out
}

/// The networks a default route leads through, from `ip -j route show default`.
///
/// The one its gateway is on. A gateway with a link-local address, as IPv6 has
/// them, or none at all is on no network by its address, and then it is every
/// one of `on` with that interface.
fn leading_out(routes: &Value, on: &[On]) -> Vec<Cidr> {
    let mut out = Vec::new();
    for route in routes.as_array().into_iter().flatten() {
        let several = route["nexthops"].as_array();
        for hop in several.into_iter().flatten().chain([route]) {
            let Some(interface) = hop["dev"].as_str() else {
                continue;
            };
            let gateway = hop["gateway"].as_str().and_then(|g| g.parse().ok());
            let there = on.iter().filter(|n| n.interface == interface);
            let near = there
                .clone()
                .filter(|n| gateway.is_some_and(|g| n.range.contains(g)));
            match near.clone().next() {
                Some(_) => out.extend(near.map(|n| n.range)),
                None => out.extend(there.map(|n| n.range)),
            }
        }
    }
    out
}

/// Where an endpoint leads, or `None` when its name does not resolve now.
pub(crate) async fn resolve(endpoint: &str) -> Option<Vec<SocketAddr>> {
    if let Ok(at) = endpoint.parse() {
        return Some(vec![at]);
    }
    let found = tokio::time::timeout(PATIENCE, tokio::net::lookup_host(endpoint)).await;
    match found {
        Ok(Ok(found)) => Some(found.collect()),
        Ok(Err(error)) => {
            tracing::warn!(%endpoint, %error, "cannot tell where this is; what holds for it holds for where it was");
            None
        }
        Err(_) => {
            tracing::warn!(%endpoint, "its name takes too long; what holds for it holds for where it was");
            None
        }
    }
}

/// `host:port` of a URL, or of something that already is one.
pub fn endpoint_of(url: &str) -> String {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let host = rest.split('/').next().unwrap_or_default();
    let has_port = host
        .rsplit_once(':')
        .is_some_and(|(before, port)| port.parse::<u16>().is_ok() && !before.ends_with(':'))
        && (!host.starts_with('[') || host.contains("]:"));
    match (has_port, scheme) {
        (true, _) => host.to_string(),
        (false, "http") => format!("{host}:80"),
        (false, _) => format!("{host}:443"),
    }
}

/// A named set of addresses with a port, which unlike an anonymous one may be
/// empty.
fn set(name: &str, kind: &str, of: &[SocketAddr], v6: bool) -> String {
    let elements: Vec<String> = of
        .iter()
        .filter(|s| s.is_ipv6() == v6)
        .map(|s| format!("{} . {}", s.ip(), s.port()))
        .collect();
    let body = match elements.is_empty() {
        true => String::new(),
        false => format!("; elements = {{ {} }}", elements.join(", ")),
    };
    format!("  set {name} {{ type {kind} . inet_service{body}; }}\n")
}

async fn ip(args: &[&str]) -> Result<Value, String> {
    let said = |why: String| format!("`ip {}`: {why}", args.join(" "));
    let output = tokio::process::Command::new("ip")
        .args(args)
        .output()
        .await
        .map_err(|e| said(e.to_string()))?;
    if !output.status.success() {
        return Err(said(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    // Nothing at all is how some versions say that there is nothing.
    if output.stdout.trim_ascii().is_empty() {
        return Ok(Value::Array(Vec::new()));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| said(e.to_string()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn cidrs(of: &[&str]) -> Vec<Cidr> {
        of.iter().map(|c| Cidr::parse(c).unwrap()).collect()
    }

    fn guard() -> HostGuard {
        HostGuard {
            taps: "vt".into(),
            bridges: Some("vbr".into()),
            routes_taps: false,
            metadata: "169.254.169.254:80".parse().unwrap(),
            denied: Vec::new(),
            allowed: Vec::new(),
            cell: vec!["10.9.0.7:8443".into()],
            open_api: None,
        }
    }

    fn around() -> Around {
        Around {
            connected: cidrs(&["10.9.0.2/16", "192.168.1.2/24", "10.9.4.2/24"]),
            way_out: cidrs(&["10.9.0.2/16"]),
            resolved: [(
                "10.9.0.7:8443".into(),
                vec!["10.9.0.7:8443".parse().unwrap()],
            )]
            .into(),
        }
    }

    fn destinations(guard: &HostGuard) -> Vec<String> {
        let sign = |passes| if passes { "+" } else { "-" };
        let of = guard.destinations(&around());
        of.iter()
            .map(|(range, passes)| format!("{}{}", sign(*passes), range.range()))
            .collect()
    }

    #[test]
    fn a_prefix_that_would_match_the_uplink_is_refused() {
        for prefix in ["", "*", "vt\"", "v t"] {
            let taps = HostGuard {
                taps: prefix.into(),
                ..guard()
            };
            let bridges = HostGuard {
                bridges: Some(prefix.into()),
                ..guard()
            };
            assert!(
                taps.check().is_err() && bridges.check().is_err(),
                "{prefix}"
            );
        }
        assert!(guard().check().is_ok());
    }

    /// The network a node goes out through is open, the others it is on are not,
    /// and the closest description of a destination decides.
    #[test]
    fn the_networks_of_the_node_are_closed_except_its_way_out() {
        assert_eq!(
            destinations(&guard()),
            [
                "-10.9.0.7/32",
                "-192.168.1.0/24",
                "-10.9.4.0/24",
                "+10.9.0.0/16"
            ]
        );
        let told = HostGuard {
            denied: cidrs(&["10.0.0.0/8", "172.16.0.0/12"]),
            allowed: cidrs(&["192.168.1.0/24", "10.9.0.7/32", "172.16.5.0/24"]),
            ..guard()
        };
        assert_eq!(
            destinations(&told),
            [
                "-10.9.0.7/32",
                "+192.168.1.0/24",
                "+172.16.5.0/24",
                "-172.16.0.0/12",
                "-10.0.0.0/8",
                "-10.9.4.0/24",
                "+10.9.0.0/16"
            ]
        );
    }

    #[test]
    fn the_networks_of_a_machine_are_read_from_what_ip_says() {
        let addresses = json!([
            {"ifname": "lo", "addr_info": [{"local": "127.0.0.1", "prefixlen": 8, "scope": "host"}]},
            {"ifname": "eth0", "addr_info": [
                {"local": "10.9.0.2", "prefixlen": 16, "scope": "global"},
                {"local": "10.8.0.2", "prefixlen": 24, "scope": "global"},
                {"local": "2001:db8::2", "prefixlen": 64, "scope": "global"},
                {"local": "fe80::1", "prefixlen": 64, "scope": "link"}]},
            {"ifname": "wg0", "addr_info": [
                {"local": "10.7.0.1", "address": "10.7.0.2", "prefixlen": 32, "scope": "global"}]},
            {"ifname": "vbr1", "addr_info": [{"local": "10.0.0.1", "prefixlen": 24, "scope": "global"}]},
        ]);
        let on = networks(&addresses, &|name| {
            name.starts_with("vt") || name.starts_with("vbr")
        });
        let ranges = |of: &[Cidr]| of.iter().map(Cidr::range).collect::<Vec<_>>();
        let all: Vec<Cidr> = on.iter().map(|n| n.range).collect();
        assert_eq!(
            ranges(&all),
            ["10.9.0.0/16", "10.8.0.0/24", "2001:db8::/64", "10.7.0.2/32"]
        );
        let out = |routes| ranges(&leading_out(&routes, &on));
        let by = |gateway: &str| json!([{"dst": "default", "gateway": gateway, "dev": "eth0"}]);
        assert_eq!(out(by("10.9.0.1")), ["10.9.0.0/16"]);
        assert_eq!(
            out(json!([{"dst": "default", "nexthops": [{"gateway": "10.8.0.1", "dev": "eth0"}]}])),
            ["10.8.0.0/24"]
        );
        assert_eq!(
            out(json!([{"dst": "default", "dev": "wg0"}])),
            ["10.7.0.2/32"]
        );
        assert!(out(json!([])).is_empty());
    }

    #[test]
    fn an_endpoint_is_read_out_of_a_url() {
        for (url, at) in [
            ("https://10.0.0.1:8443", "10.0.0.1:8443"),
            ("https://api.example/v1", "api.example:443"),
            ("http://[fd00::1]:2379/", "[fd00::1]:2379"),
            ("http://[fd00::1]", "[fd00::1]:80"),
            (" 10.0.0.1:2379", "10.0.0.1:2379"),
        ] {
            assert_eq!(endpoint_of(url), at);
        }
    }

    #[test]
    fn a_node_on_a_fabric_judges_what_enters_by_a_tap() {
        let fabric = HostGuard {
            bridges: None,
            routes_taps: true,
            ..guard()
        };
        let text = fabric.ruleset(&around(), &[]);
        assert!(text.contains("iifname \"vt*\" jump to-host"), "{text}");
        assert!(text.contains("iifname \"vt*\" jump from-guest"), "{text}");
        assert!(!text.contains("vbr"), "{text}");
    }

    #[test]
    fn the_api_is_open_only_where_somebody_said_so() {
        let shut = guard().ruleset(&around(), &["10.0.0.9:443".parse().unwrap()]);
        assert!(shut.contains("elements = { 10.0.0.9 . 443 }"), "{shut}");
        assert!(!shut.contains("10.9.0.7 . 8443"), "{shut}");
        let open = HostGuard {
            open_api: Some("10.9.0.7:8443".into()),
            ..guard()
        };
        let text = open.ruleset(&around(), &[]);
        assert!(text.contains("elements = { 10.9.0.7 . 8443 }"), "{text}");
        // Its port, and the rest of that machine as little as before.
        assert!(text.contains("ip daddr 10.9.0.7/32 counter drop"), "{text}");
    }
}
