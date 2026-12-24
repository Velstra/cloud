//! Security-group rules as nftables, for the datapath that has no fabric.
//!
//! Until this existed, a cell on the local datapath could not have a firewall
//! at all. The tap datapath refused a port carrying rules — honestly, with a
//! sentence, which is better than accepting them and filtering nothing — but
//! the consequence was that a home or single-node cell had one choice: no
//! rules, or no guests.
//!
//! The kernel already has what is needed: every guest holds an address this
//! node handed out, so a `forward` chain matching on addresses is precisely a
//! per-port firewall, and nftables counts what it drops without being asked
//! twice.
//!
//! **On the address, not on the interface.** The first shape matched
//! `iifname`/`oifname` against the guest's tap, which is what a tap datapath
//! makes it tempting to do — and it matched nothing at all. A guest's tap is
//! enslaved to a bridge, the routing decision is taken on the bridge, and the
//! interface the `forward` hook sees is therefore the bridge. Every guest on a
//! segment shares it. The address does not: it is the one thing that
//! identifies a port to the kernel at the layer this hook runs at.
//!
//! **Deny per direction, once a port has a rule in that direction** — also one
//! that admits a group with nobody in it, and so comes to no allowance. A port
//! with no rules at all is unfiltered. A port that carries ingress rules is
//! denied inbound except for those; a port that carries egress rules is denied
//! outbound except for those. A direction nobody has written a rule for is
//! open, which is the platform's stated stance — `velstra_cloud_model::security`
//! says it in as many words, and the REST contract publishes it as something a
//! client may rely on.
//!
//! It used to deny both directions the moment a port carried any rule at all,
//! which meant a port with one ingress rule got an egress chain whose only
//! entry was the drop: every guest with a security group could be reached and
//! could reach nothing. That is the failure the model's own doc argues
//! against — "a guest that cannot reach anything cannot finish its own boot,
//! and a platform whose default leaves every new instance broken teaches
//! people to attach a permit-everything group and stop thinking about it".
//!
//! The property that reading was protecting survives intact: adding a rule
//! still cannot widen anything. An egress rule added to a port that had none
//! turns egress from open into that-rule-only, which narrows; the same the
//! other way round.
//!
//! Established traffic comes back. A rule saying "TCP 443 from anywhere" is a
//! rule about who may *start* a conversation; making the answer to an
//! allowed request depend on a second rule in the other direction is how
//! everybody's first firewall breaks.
//!
//! What is deliberately not here:
//!
//! * **Rules the model already refuses.** `protocol: any`, TCP or UDP without
//!   ports, and ranges over sixty-four ports are turned away where they are
//!   written — see [`velstra_cloud_model::security::programmable`] — so
//!   nothing in this file has to decide what to do with them.
//! * **Logging every packet.** A counter per rule says how much matched; a log
//!   line per packet is a way to fill a disk during an incident.

use std::collections::BTreeMap;

use velstra_cloud_model::security::{Allowed, Direction, Protocol, ResolvedRule};

/// The table this module owns, and nothing else writes.
pub const TABLE: &str = "velstra-filter";

/// The same rules, in the `bridge` family — where two guests on one bridge
/// actually meet.
///
/// The `inet` table's `forward` hook is traversed only for packets the host
/// *routes*. Two guests on one segment share a bridge, and a frame from one to
/// the other is switched, never routed: it goes past that hook without being
/// judged — unless `br_netfilter` happens to be loaded, which a machine that
/// also runs Docker has and a bare one does not. A security property that
/// depends on what else is installed is not a security property, and the
/// console showed a firewall that did not apply to the guest next door.
///
/// So the per-port rules are written a second time here, entered by interface
/// rather than by address, because the bridge family sees the real ingress
/// and egress port of a frame. After the anti-spoof table the tap and the
/// address are bound to each other, so the two tables agree by construction.
///
/// **An answer is told from a question only where the kernel can.** A
/// bridge-family `ct state` is tracked only when `nf_conntrack_bridge` is
/// loaded; without it every frame is `untracked`. A port with rules then
/// exchanges nothing with its neighbours, because a rule that cannot be applied
/// is no reason to leave the port open. `localnet` asks for the module and says
/// so on the port when it is not there.
pub const BRIDGE_TABLE: &str = "velstra-filter-bridge";

/// One port, its addresses, and what it is allowed.
///
/// Written to a file as well as into the kernel — see
/// `localnet::LocalNet::recorded` — and none of the fields has a default there.
/// A record of another version that lacks one is a record this agent cannot
/// read, and not one that says "no rules".
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Guarded {
    /// The port's full name, which is what a counter is reported against.
    pub port: String,
    /// The tap this node made for it. Not matched on — see the module doc —
    /// but it is what the chain is named after, because it is short, unique
    /// and stable across passes.
    pub tap: String,
    /// The MAC the platform gave this port, when it chose one.
    ///
    /// Not used by the firewall — it matches addresses — but carried here so
    /// one description of a port serves both tables: `antispoof` binds the
    /// address to the wire it may arrive on, and doing that from a second,
    /// separately-built list is how the two drift.
    pub mac: Option<String>,
    /// The addresses the guest holds. Both families where it has both.
    ///
    /// While there is none, [`crate::antispoof`] lets it send nothing but the
    /// question for one.
    pub addresses: Vec<String>,
    /// Whether it is on a wire of the machine's own, where this platform hands
    /// out no addresses. Its rules are entered by the tap there.
    pub foreign: bool,
    /// The IPv6 `/64` of its segment, where a guest makes addresses for itself
    /// that are in nobody's list; see [`crate::antispoof`].
    pub range: Option<String>,
    /// What the port may do. A direction it does not restrict is unfiltered.
    pub allowed: Allowed,
    /// Nothing passes, either way. For a port nobody can say anything about,
    /// not even its address — so it is closed by its tap, in
    /// [`crate::antispoof`], and the rest of this is empty.
    pub closed: bool,
}

/// The chain every frame between two of this node's bridges goes through.
pub const CROSS_SEGMENT: &str = "cross-segment";

/// The routed public addresses a frame between two segments may be for.
const ROUTED_PUBLIC_V4: &str = "routed_public_v4";
const ROUTED_PUBLIC_V6: &str = "routed_public_v6";

/// What keeps this node's segments apart from one another.
///
/// **Every segment on a node is a connected route on one host with forwarding
/// on.** A guest that set a route to another segment's range — another
/// network, another project — was forwarded there, because nothing in this
/// table said otherwise: the `forward` policy accepts, and the per-port chains
/// exist only for ports that carry rules. Tenant separation on this datapath
/// was a matter of nobody trying.
///
/// So a frame that enters on one of this node's bridges and leaves on a
/// different one is dropped — first thing in the `forward` chain, before the
/// established/related accept, so a flow that was already open is cut as well
/// rather than living on for as long as it keeps talking.
///
/// **One exception: a routed public address.** That address is meant to be
/// reached from anywhere, a guest on the same node included, so a frame whose
/// connection was opened *to* such an address passes on to the ordinary
/// rules — and is judged there by the target port's own ingress chain, like
/// any other traffic to it. Keyed on the connection's original destination,
/// not on the packet's, so the answer comes back and the guest holding the
/// address still cannot use it as a source to open anything towards a private
/// address on another segment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Isolation {
    /// The prefix every bridge this node makes starts with — the same prefix
    /// `localnet` keys all of its removals on.
    pub prefix: String,
    /// The bridges this node holds a segment on.
    pub bridges: Vec<String>,
    /// The routed public addresses held by guests on this node.
    pub routed_public: Vec<std::net::IpAddr>,
    /// The bridges whose guests make IPv6 addresses for themselves, each with the
    /// range they are in and the addresses in it that are known.
    pub choosing: Vec<Choosing>,
}

/// See [`Isolation::choosing`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Choosing {
    pub bridge: String,
    pub range: String,
    pub known: Vec<String>,
}

impl Choosing {
    /// Nothing new comes in for an address a guest chose: whose it is, and so
    /// which rules it is under, is not known where frames are routed. It is what a
    /// guest begins things from. On the segment itself its tap says whose it is.
    fn unasked(&self) -> String {
        let Self { bridge, range, .. } = self;
        let but = match self.known.is_empty() {
            true => String::new(),
            false => format!("ip6 daddr != {{ {} }} ", self.known.join(", ")),
        };
        format!(
            "    iifname != \"{bridge}\" oifname \"{bridge}\" ip6 daddr {range} {but}counter drop\n"
        )
    }
}

impl Isolation {
    /// Any bridge of this node's, as the right-hand side of an
    /// `iifname`/`oifname` match — `None` when there is nothing to keep apart.
    ///
    /// The prefix as a wildcard where there is one that is safe to write. That
    /// covers a bridge no segment names any more as well: a guest whose port
    /// the control plane has forgotten is still running on it (see
    /// `localnet::LocalNet::removals`), and it is not owed a route into
    /// everybody else. Otherwise the named bridges. **Never a bare `*`**: that
    /// is every interface on the machine, and the drop would take the uplink
    /// with it.
    pub fn any_bridge(&self) -> Option<String> {
        let safe = !self.prefix.is_empty()
            && self
                .prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if safe {
            return Some(format!("\"{}*\"", self.prefix));
        }
        if self.bridges.is_empty() {
            return None;
        }
        let names: Vec<String> = self.bridges.iter().map(|b| format!("\"{b}\"")).collect();
        Some(format!("{{ {} }}", names.join(", ")))
    }
}

/// How two neighbours find each other, which is ARP on IPv4 and judged as little.
const NEIGHBOURS: &str = "    icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert } accept\n";

/// The whole ruleset, computed from nothing but the ports and the segments.
///
/// Written whole and replaced atomically — `add` then `delete` then the body,
/// which is the idiom that leaves no window in which a guest is unfiltered.
/// The same shape [`crate::localnet::LocalNet::ruleset`] uses, for the same
/// reason: a ruleset assembled by adding and removing individual rules is one
/// whose state depends on every pass that came before.
///
/// The separation between segments ([`Isolation`]) is written whether or not
/// any port carries a rule: it is not a security group somebody chose, it is
/// what makes two tenants on one node two tenants.
pub fn ruleset(guarded: &[Guarded], isolation: &Isolation) -> String {
    let filtered: Vec<&Guarded> = guarded.iter().filter(|g| g.is_restricted()).collect();
    let any_bridge = isolation.any_bridge();
    let mut out = String::new();
    out.push_str(&format!("add table inet {TABLE}\n"));
    out.push_str(&format!("delete table inet {TABLE}\n"));
    out.push_str(&format!("table inet {TABLE} {{\n"));
    if any_bridge.is_some() {
        let (v4, v6): (Vec<std::net::IpAddr>, Vec<std::net::IpAddr>) = isolation
            .routed_public
            .iter()
            .copied()
            .partition(|a| a.is_ipv4());
        out.push_str(&address_set(ROUTED_PUBLIC_V4, "ipv4_addr", &v4));
        out.push_str(&address_set(ROUTED_PUBLIC_V6, "ipv6_addr", &v6));
    }
    // Priority just below the fabric's would-be place and above nothing else
    // on the machine: `filter` is where a forward decision belongs, and the
    // NAT table this node also writes is on a different hook entirely.
    out.push_str(
        "  chain forward {\n    type filter hook forward priority filter; policy accept;\n",
    );
    // First, and before the established/related accept: see [`Isolation`].
    if let Some(any) = &any_bridge {
        out.push_str(&format!(
            "    iifname {any} oifname {any} jump {CROSS_SEGMENT}\n"
        ));
    }
    if !filtered.is_empty() || !isolation.choosing.is_empty() {
        // The answer to something this node already allowed. Before the
        // per-port chains, because a reply must not have to match an egress
        // rule somebody did not think to write.
        out.push_str("    ct state established,related counter accept\n");
        // Never routed, but with `br_netfilter` this hook sees what is switched.
        out.push_str(NEIGHBOURS);
    }
    for segment in &isolation.choosing {
        out.push_str(&segment.unasked());
    }
    out.push_str(&from_an_address_of_its_own(&filtered, ""));
    // Every egress first: a frame between two guests of this node is judged by
    // both, and what the one admits must not decide what the other may send.
    //
    // Ingress is "towards the guest", so the guest is the destination. Egress is
    // the other way. Naming them from the guest's point of view is what a person
    // writing a rule means.
    for direction in [Direction::Egress, Direction::Ingress] {
        let which = match direction {
            Direction::Ingress => "daddr",
            Direction::Egress => "saddr",
        };
        for (g, address) in entered(&filtered, direction) {
            out.push_str(&format!(
                "    {} {which} {address} jump {}\n",
                family_of(address),
                chain(&g.tap, direction)
            ));
        }
    }
    out.push_str("  }\n");
    out.push_str(&to_the_node(&filtered));
    if any_bridge.is_some() {
        out.push_str(&format!("  chain {CROSS_SEGMENT} {{\n"));
        // A frame that stays on its own segment is not this chain's business.
        // Switched frames never reach the `forward` hook at all — unless
        // `br_netfilter` is loaded, as it is on a machine that also runs
        // Docker, and then they arrive here with the bridge as both ends.
        for bridge in &isolation.bridges {
            out.push_str(&format!(
                "    iifname \"{bridge}\" oifname \"{bridge}\" return\n"
            ));
        }
        // A connection opened to a routed public address: on to the ordinary
        // rules, which judge it by the target port's ingress chain.
        out.push_str(&format!(
            "    ct original ip daddr @{ROUTED_PUBLIC_V4} return\n"
        ));
        out.push_str(&format!(
            "    ct original ip6 daddr @{ROUTED_PUBLIC_V6} return\n"
        ));
        // Everything else between two segments. Counted, so "why can my guest
        // not reach that" has a number to look at.
        out.push_str("    counter drop\n");
        out.push_str("  }\n");
    }
    out.push_str(&judging(&filtered, true, chain));
    out.push_str("}\n");
    out
}

/// Each address of each port that has something to say about a direction.
///
/// **Only the direction this port actually has rules in.** No jump means no chain
/// means no drop: the direction is carried by the `forward` policy, which accepts.
fn entered<'a>(
    filtered: &'a [&Guarded],
    direction: Direction,
) -> impl Iterator<Item = (&'a Guarded, &'a str)> {
    filtered
        .iter()
        .filter(move |g| restricts(g, direction))
        .flat_map(|g| g.addresses.iter().map(move |a| (*g, a.as_str())))
}

/// The egress rules of a guest are for whatever it sends from. An address it made
/// for itself is in no list, but the MAC it sends it with is its own.
fn from_an_address_of_its_own(filtered: &[&Guarded], what: &str) -> String {
    let judged = filtered.iter().filter(|g| restricts(g, Direction::Egress));
    judged
        .filter_map(|g| Some((g, g.range.as_ref()?, g.mac.as_ref()?)))
        .map(|(g, range, mac)| {
            let out = chain(&g.tap, Direction::Egress);
            format!("    ether saddr {mac} ip6 saddr {range} {what}jump {out}\n")
        })
        .collect()
}

/// What a guest sends to a balancer of this node is for the node itself and passes
/// no `forward` hook. The metadata service is no choice of the tenant.
fn to_the_node(filtered: &[&Guarded]) -> String {
    let mut out = String::from(
        "  chain input {\n    type filter hook input priority filter; policy accept;\n",
    );
    let mut judged = entered(filtered, Direction::Egress).peekable();
    if judged.peek().is_some() {
        out.push_str("    ct state established,related accept\n");
    }
    for (g, address) in judged {
        let but = match family_of(address) {
            "ip" => format!("ip daddr != {} ", crate::metadata::ADDRESS),
            _ => String::new(),
        };
        out.push_str(&format!(
            "    {} saddr {address} {but}meta l4proto tcp jump {}\n",
            family_of(address),
            chain(&g.tap, Direction::Egress)
        ));
    }
    out.push_str(&from_an_address_of_its_own(filtered, "meta l4proto tcp "));
    out.push_str("  }\n");
    out
}

/// The chains of every port, one for each direction somebody wrote a rule for.
/// What a rule allows goes back to where it came from, so the other end is judged
/// as well; everything else is dropped. A chain with nothing in it but its own
/// drop is a direction whose rules come to nothing.
///
/// `tracked` is whether the kernel follows connections there. Where it does not,
/// an answer cannot be told from a question.
fn judging(filtered: &[&Guarded], tracked: bool, name: fn(&str, Direction) -> String) -> String {
    let mut out = String::new();
    for g in filtered {
        for direction in [Direction::Ingress, Direction::Egress] {
            if !restricts(g, direction) {
                continue;
            }
            out.push_str(&format!("  chain {} {{\n", name(&g.tap, direction)));
            let rules = g.allowed.rules.iter();
            for rule in rules.filter(|r| tracked && r.direction == direction) {
                if let Some(line) = matcher(rule, direction) {
                    out.push_str(&format!("    {line} counter return\n"));
                }
            }
            // The deny, counted. This is the number that answers "what was
            // dropped", and it is per port and per direction because that is
            // the granularity somebody debugging has a question about.
            out.push_str("    counter drop\n");
            out.push_str("  }\n");
        }
    }
    out
}

/// A named set of addresses, empty or not — a named set may be empty where an
/// anonymous one may not, which is what lets the chain refer to it always.
fn address_set(name: &str, kind: &str, addresses: &[std::net::IpAddr]) -> String {
    let elements: Vec<String> = addresses.iter().map(ToString::to_string).collect();
    let mut out = format!("  set {name} {{\n    type {kind}\n");
    if !elements.is_empty() {
        out.push_str(&format!("    elements = {{ {} }}\n", elements.join(", ")));
    }
    out.push_str("  }\n");
    out
}

/// The bridge-family half of the firewall. See [`BRIDGE_TABLE`].
///
/// Same `matcher`, same per-direction chains, same terminal drop — with two
/// differences that are the whole point: the jump is on `iifname`/`oifname`
/// rather than on the address, for both families whatever the port was given,
/// because every guest has an IPv6 link-local address nobody gave it; and the
/// chains carry their own suffix (`-bin`/`-bout`) so `counters` keeps the two
/// tables' drops apart. An ARP frame is never judged by an IP rule.
///
/// `tracked` is whether the kernel follows connections on a bridge.
pub fn ruleset_bridge(guarded: &[Guarded], tracked: bool) -> String {
    let filtered: Vec<&Guarded> = guarded
        .iter()
        .filter(|g| g.is_restricted() && !g.tap.is_empty())
        .collect();
    let mut out = String::new();
    out.push_str(&format!("add table bridge {BRIDGE_TABLE}\n"));
    out.push_str(&format!("delete table bridge {BRIDGE_TABLE}\n"));
    out.push_str(&format!("table bridge {BRIDGE_TABLE} {{\n"));
    out.push_str(
        "  chain forward {\n    type filter hook forward priority filter; policy accept;\n",
    );
    if filtered.is_empty() {
        out.push_str("  }\n}\n");
        return out;
    }
    if tracked {
        out.push_str("    ct state established,related counter accept\n");
    }
    out.push_str(NEIGHBOURS);
    for direction in [Direction::Egress, Direction::Ingress] {
        // Towards the guest is *out of* the bridge into its tap; away from it is
        // *in from* its tap.
        let which = match direction {
            Direction::Ingress => "oifname",
            Direction::Egress => "iifname",
        };
        for g in filtered.iter().filter(|g| restricts(g, direction)) {
            out.push_str(&format!(
                "    {which} \"{}\" meta protocol {{ ip, ip6 }} jump {}\n",
                g.tap,
                bridge_chain(&g.tap, direction)
            ));
        }
    }
    out.push_str("  }\n");
    out.push_str(&judging(&filtered, tracked, bridge_chain));
    out.push_str("}\n");
    out
}

/// The bridge-family chain for one tap and one direction. A different suffix
/// from [`chain`], so a listing of both tables never counts one drop twice.
pub fn bridge_chain(tap: &str, direction: Direction) -> String {
    let side = match direction {
        Direction::Ingress => "bin",
        Direction::Egress => "bout",
    };
    format!("{tap}-{side}")
}

impl Guarded {
    /// A port nothing crosses at all.
    pub fn closed(port: &str, tap: &str) -> Self {
        Self {
            port: port.to_string(),
            tap: tap.to_string(),
            closed: true,
            ..Default::default()
        }
    }

    /// The same port with nothing let through either way that is not an answer.
    /// For one whose rules could not be written.
    pub fn shut(&self) -> Self {
        Self {
            allowed: Allowed {
                rules: Vec::new(),
                restricted: [Direction::Ingress, Direction::Egress].into(),
            },
            ..self.clone()
        }
    }

    /// Whether anything at all is judged on this port.
    pub fn is_restricted(&self) -> bool {
        !self.allowed.restricted.is_empty()
    }
}

/// Whether this port has anything to say about that direction.
///
/// The whole of the per-direction stance: a direction somebody wrote a rule for
/// is denied except for what it comes to, and any other is left to the
/// `forward` policy, which accepts. Not read off the rules themselves: a rule
/// that admits a group with nobody in it comes to none, and leaves the
/// direction closed.
fn restricts(g: &Guarded, direction: Direction) -> bool {
    g.allowed.restricted.contains(&direction)
}

/// `ip` or `ip6`, from an address or prefix.
fn family_of(address: &str) -> &'static str {
    if address.contains(':') { "ip6" } else { "ip" }
}

/// The chain name for one tap and one direction.
///
/// Derived from the tap, which is itself derived from the port name, so the
/// same port is the same chain on every pass and nothing has to be remembered.
pub fn chain(tap: &str, direction: Direction) -> String {
    let side = match direction {
        Direction::Ingress => "in",
        Direction::Egress => "out",
    };
    format!("{tap}-{side}")
}

/// One rule as an nftables match, or `None` for one that cannot be expressed.
///
/// `None` is not silence: the caller has already refused unprogrammable rules
/// at the API, so reaching it means the model and this file disagree, and
/// dropping the rule is the safe direction — it narrows, never widens.
fn matcher(rule: &ResolvedRule, direction: Direction) -> Option<String> {
    let family = if rule.remote.contains(':') {
        "ip6"
    } else {
        "ip"
    };
    // The remote is where the *other* end is, which is the source for traffic
    // coming towards the guest and the destination for traffic leaving it.
    let side = match direction {
        Direction::Ingress => "saddr",
        Direction::Egress => "daddr",
    };
    let mut parts = Vec::new();
    // `0.0.0.0/0` and `::/0` are "anywhere", and writing them out as a match
    // would refuse the other family for no reason.
    if !matches!(rule.remote.as_str(), "0.0.0.0/0" | "::/0") {
        parts.push(format!("{family} {side} {}", rule.remote));
    }
    match rule.protocol {
        Protocol::Tcp | Protocol::Udp => {
            let proto = if rule.protocol == Protocol::Tcp {
                "tcp"
            } else {
                "udp"
            };
            let ports = rule.ports?;
            // `dport` in both directions, and that is not an oversight. A
            // port number in a security rule always names the service being
            // reached: ingress 443 is somebody connecting *to* the guest's
            // 443, egress 443 is the guest connecting *to* somebody's 443.
            // Both are the destination port of the packet being judged. The
            // address is the field that flips, because that one really does
            // mean "the other end".
            if ports.from == ports.to {
                parts.push(format!("{proto} dport {}", ports.from));
            } else {
                parts.push(format!("{proto} dport {}-{}", ports.from, ports.to));
            }
        }
        Protocol::Icmp => {
            // **The family follows the rule, not the remote string.**
            //
            // Both families are named separately because nftables does: a cell
            // that is dual-stack has guests that are pinged over both. The
            // choice used to be made from whether the *remote* contained a
            // colon — which is the wrong fact. A remote that is a real prefix
            // does settle it: `10.0.0.0/8` can only be v4. But `0.0.0.0/0` is
            // how "allow ping from anywhere" is written, and it is deliberately
            // a statement about both families (the address match above is
            // dropped for exactly that reason) — so it emitted `icmp` alone,
            // and every ICMPv6 to that guest fell through to the terminal drop.
            //
            // One set rather than two rules, so "what matched" stays one number
            // per rule and `counters()` keeps its shape.
            parts.push(match rule.remote.as_str() {
                "0.0.0.0/0" | "::/0" => "meta l4proto { icmp, ipv6-icmp }".to_string(),
                _ if family == "ip6" => "meta l4proto ipv6-icmp".to_string(),
                _ => "meta l4proto icmp".to_string(),
            });
        }
        // Refused where it is written; see the module doc.
        Protocol::Any => return None,
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// What each port's chains have counted, read from `nft -j list table`.
///
/// Keyed by port name, and by direction inside that, so the answer to "what is
/// being dropped on this guest" is one lookup. Missing rather than zero for a
/// port with no chains: nothing has been counted because nothing is filtering,
/// and reporting zero would say the opposite.
pub fn counters(listing: &serde_json::Value, guarded: &[Guarded]) -> BTreeMap<String, Dropped> {
    let by_chain: BTreeMap<String, (u64, u64)> = listing
        .get("nftables")
        .and_then(|n| n.as_array())
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| {
            let rule = entry.get("rule")?;
            let chain = rule.get("chain")?.as_str()?.to_string();
            // The drop is the rule with no match expression before the verdict
            // — the last one in every chain this file writes.
            let expr = rule.get("expr")?.as_array()?;
            let drops = expr.iter().any(|e| e.get("drop").is_some());
            if !drops {
                return None;
            }
            let counter = expr.iter().find_map(|e| e.get("counter"))?;
            Some((
                chain,
                (
                    counter.get("packets")?.as_u64()?,
                    counter.get("bytes")?.as_u64()?,
                ),
            ))
        })
        .collect();
    let mut out = BTreeMap::new();
    for g in guarded.iter().filter(|g| g.is_restricted()) {
        // Both tables, summed: a drop is a drop whichever hook judged the
        // frame, and the question this answers — "why can my guest not reach
        // that" — does not care whether the other end was routed or switched.
        let sum = |a: Option<(u64, u64)>, b: Option<(u64, u64)>| -> Option<(u64, u64)> {
            match (a, b) {
                (None, None) => None,
                (x, y) => {
                    let (xp, xb) = x.unwrap_or_default();
                    let (yp, yb) = y.unwrap_or_default();
                    Some((xp + yp, xb + yb))
                }
            }
        };
        let inbound = sum(
            by_chain.get(&chain(&g.tap, Direction::Ingress)).copied(),
            by_chain
                .get(&bridge_chain(&g.tap, Direction::Ingress))
                .copied(),
        );
        let outbound = sum(
            by_chain.get(&chain(&g.tap, Direction::Egress)).copied(),
            by_chain
                .get(&bridge_chain(&g.tap, Direction::Egress))
                .copied(),
        );
        if inbound.is_none() && outbound.is_none() {
            continue;
        }
        let (in_packets, in_bytes) = inbound.unwrap_or_default();
        let (out_packets, out_bytes) = outbound.unwrap_or_default();
        out.insert(
            g.port.clone(),
            Dropped {
                inbound_packets: in_packets,
                inbound_bytes: in_bytes,
                outbound_packets: out_packets,
                outbound_bytes: out_bytes,
            },
        );
    }
    out
}

/// What one port's firewall has turned away.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Dropped {
    pub inbound_packets: u64,
    pub inbound_bytes: u64,
    pub outbound_packets: u64,
    pub outbound_bytes: u64,
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::security::PortRange;

    use super::*;

    fn rule(
        direction: Direction,
        protocol: Protocol,
        ports: Option<(u16, u16)>,
        remote: &str,
    ) -> ResolvedRule {
        ResolvedRule {
            direction,
            protocol,
            ports: ports.map(|(from, to)| PortRange { from, to }),
            remote: remote.to_string(),
        }
    }

    fn guarded(rules: Vec<ResolvedRule>) -> Guarded {
        Guarded {
            closed: false,
            mac: None,
            foreign: false,
            range: None,
            port: "projects/p1/ports/web".into(),
            tap: "vt0web1a2b".into(),
            addresses: vec!["10.19.136.5".into()],
            allowed: rules.into(),
        }
    }

    /// The per-port half alone: no segments on the node, so nothing to keep
    /// apart, and the table reads exactly as it did before there was a
    /// second half.
    fn per_port(guarded: &[Guarded]) -> String {
        ruleset(guarded, &Isolation::default())
    }

    /// Two segments, as `localnet` describes them: two tenants on one node.
    fn two_segments(routed_public: &[&str]) -> Isolation {
        Isolation {
            prefix: "vbr".into(),
            bridges: vec!["vbrfront5ddb".into(), "vbrback8a3f".into()],
            routed_public: routed_public.iter().map(|a| a.parse().unwrap()).collect(),
            choosing: Vec::new(),
        }
    }

    /// **Two segments on one node do not route into each other.**
    ///
    /// Every segment is a connected route on one host with forwarding on, and
    /// the `forward` chain was a bare `policy accept` unless some port carried
    /// a rule — so a guest that set a route to another tenant's range was
    /// forwarded there. With no rules anywhere, the frame between two bridges
    /// is dropped all the same.
    #[test]
    fn two_segments_with_no_rules_anywhere_do_not_route_into_each_other() {
        let text = ruleset(&[guarded(Vec::new())], &two_segments(&[]));
        assert!(
            text.contains("    iifname \"vbr*\" oifname \"vbr*\" jump cross-segment\n"),
            "nothing sends a frame between two bridges to be judged: {text}"
        );
        let chain = text
            .split("  chain cross-segment {\n")
            .nth(1)
            .and_then(|rest| rest.split("  }\n").next())
            .unwrap_or_else(|| panic!("no cross-segment chain: {text}"));
        assert!(
            chain.ends_with("    counter drop\n"),
            "the chain does not end in a drop: {chain}"
        );
        // Each bridge's own traffic is let back out: under `br_netfilter` a
        // switched frame arrives here with the bridge as both ends.
        assert!(
            chain.contains("    iifname \"vbrfront5ddb\" oifname \"vbrfront5ddb\" return\n"),
            "{chain}"
        );
        assert!(
            chain.contains("    iifname \"vbrback8a3f\" oifname \"vbrback8a3f\" return\n"),
            "{chain}"
        );
        // Still no per-port chain for a port with no rules.
        assert!(!text.contains("vt0web1a2b"), "{text}");
    }

    /// **An open flow between two segments is cut too.** The jump comes
    /// before the established/related accept, or a connection opened before
    /// the drop existed would live on for as long as it kept talking.
    #[test]
    fn the_separation_comes_before_the_established_accept() {
        let text = ruleset(
            &[guarded(vec![rule(
                Direction::Ingress,
                Protocol::Tcp,
                Some((443, 443)),
                "0.0.0.0/0",
            )])],
            &two_segments(&[]),
        );
        let jump = text
            .find("jump cross-segment")
            .unwrap_or_else(|| panic!("{text}"));
        let established = text
            .find("ct state established,related")
            .unwrap_or_else(|| panic!("{text}"));
        assert!(jump < established, "{text}");
        // And it is the first rule of the chain: nothing ahead of it accepts.
        assert!(
            text.contains(
                "policy accept;\n    iifname \"vbr*\" oifname \"vbr*\" jump cross-segment\n"
            ),
            "{text}"
        );
    }

    /// **A routed public address is reachable from the guest next door —
    /// through its own ingress rules — and nothing else across segments is.**
    ///
    /// The exception is keyed on where the connection was opened *to*, so
    /// both halves of a conversation with the public address pass, and the
    /// guest holding it cannot use it as a source to reach a private address
    /// on another segment.
    #[test]
    fn a_routed_public_address_is_the_one_way_across() {
        let text = ruleset(
            &[guarded(Vec::new())],
            &two_segments(&["203.0.113.10", "2001:db8::10"]),
        );
        assert!(
            text.contains(
                "  set routed_public_v4 {\n    type ipv4_addr\n    elements = { 203.0.113.10 }\n  }\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "  set routed_public_v6 {\n    type ipv6_addr\n    elements = { 2001:db8::10 }\n  }\n"
            ),
            "{text}"
        );
        assert!(
            text.contains("    ct original ip daddr @routed_public_v4 return\n"),
            "{text}"
        );
        assert!(
            text.contains("    ct original ip6 daddr @routed_public_v6 return\n"),
            "{text}"
        );
        // Never on the packet's own source: that would let the holder of a
        // public address open anything it liked towards another segment.
        assert!(!text.contains("saddr @routed_public"), "{text}");
    }

    /// No routed address on the node still writes both sets, empty: the chain
    /// refers to them either way, and an anonymous set may not be empty.
    #[test]
    fn with_no_routed_address_the_sets_are_there_and_empty() {
        let text = ruleset(&[], &two_segments(&[]));
        assert!(
            text.contains("  set routed_public_v4 {\n    type ipv4_addr\n  }\n"),
            "{text}"
        );
        assert!(
            text.contains("  set routed_public_v6 {\n    type ipv6_addr\n  }\n"),
            "{text}"
        );
    }

    /// The wildcard is only ever the prefix. An empty prefix would be `"*"` —
    /// every interface on the machine, uplink included — so the named bridges
    /// stand in for it; and with neither there is nothing to separate.
    #[test]
    fn the_separation_never_matches_every_interface() {
        let named = Isolation {
            prefix: String::new(),
            bridges: vec!["vbra".into(), "vbrb".into()],
            routed_public: Vec::new(),
            choosing: Vec::new(),
        };
        assert_eq!(
            named.any_bridge().as_deref(),
            Some("{ \"vbra\", \"vbrb\" }")
        );
        let text = ruleset(&[], &named);
        assert!(
            text.contains("iifname { \"vbra\", \"vbrb\" } oifname { \"vbra\", \"vbrb\" } jump"),
            "{text}"
        );
        assert!(!text.contains("\"*\""), "{text}");
        // A prefix nft would read as something else is not written as a
        // wildcard either.
        let odd = Isolation {
            prefix: "v\"br".into(),
            ..named.clone()
        };
        assert_eq!(odd.any_bridge(), named.any_bridge());
        let none = Isolation::default();
        assert_eq!(none.any_bridge(), None);
        assert!(!per_port(&[]).contains("cross-segment"));
    }

    /// A port with no rules is not filtered — which is what it was before this
    /// existed, and what a cell with no security groups expects.
    #[test]
    fn a_port_with_no_rules_is_left_alone() {
        let text = per_port(&[guarded(Vec::new())]);
        assert!(!text.contains("vt0web1a2b"), "{text}");
        assert!(text.contains("policy accept"), "{text}");
        let bridged = ruleset_bridge(&[guarded(Vec::new())], true);
        assert!(!bridged.contains("vt0web1a2b"), "{bridged}");
        assert!(bridged.contains("policy accept"), "{bridged}");
    }

    /// **A guest on the same segment is judged by the same rules as the world.**
    ///
    /// The `inet` forward hook sees only what the host routes; two guests on
    /// one bridge are switched past it. The bridge-family table enters the
    /// port's chains by interface, where the frame actually is.
    #[test]
    fn a_guest_on_the_same_segment_is_judged_by_the_same_rules_as_the_world() {
        let port = guarded(vec![rule(
            Direction::Ingress,
            Protocol::Tcp,
            Some((443, 443)),
            "0.0.0.0/0",
        )]);
        let text = ruleset_bridge(std::slice::from_ref(&port), true);
        assert!(
            text.contains("table bridge velstra-filter-bridge"),
            "{text}"
        );
        assert!(
            text.contains("oifname \"vt0web1a2b\" meta protocol { ip, ip6 } jump vt0web1a2b-bin"),
            "{text}"
        );
        assert!(text.contains("tcp dport 443 counter return"), "{text}");
        // No egress rule: no egress chain, no egress jump — the same
        // per-direction stance the inet table takes.
        assert!(!text.contains("vt0web1a2b-bout"), "{text}");
        // Where the kernel cannot tell an answer from a question, the port is shut
        // towards its neighbours rather than open to them.
        let blind = ruleset_bridge(&[port], false);
        assert!(!blind.contains("ct state"), "{blind}");
        assert!(
            blind.contains("chain vt0web1a2b-bin {\n    counter drop"),
            "{blind}"
        );
        // Replaced whole, like every table here.
        assert!(
            text.contains("delete table bridge velstra-filter-bridge"),
            "{text}"
        );
    }

    /// The two tables' drops are read as one number per port and direction:
    /// the chains carry different suffixes so nothing is counted twice, and the
    /// sum is what "why can my guest not reach that" wants.
    #[test]
    fn drops_from_both_tables_are_read_as_one_per_port() {
        let listing = serde_json::json!({"nftables": [
            {"rule": {"chain": "vt0web1a2b-in", "expr": [
                {"counter": {"packets": 12, "bytes": 800}}, {"drop": null}]}},
            {"rule": {"chain": "vt0web1a2b-bin", "expr": [
                {"counter": {"packets": 5, "bytes": 300}}, {"drop": null}]}},
        ]});
        let ports = [guarded(vec![rule(
            Direction::Ingress,
            Protocol::Tcp,
            Some((443, 443)),
            "0.0.0.0/0",
        )])];
        let got = counters(&listing, &ports);
        let d = got.get("projects/p1/ports/web").expect("the port");
        assert_eq!(d.inbound_packets, 17);
        assert_eq!(d.inbound_bytes, 1100);
        assert_eq!(d.outbound_packets, 0);
    }

    /// One rule makes that rule the whole of what is allowed. Anything else
    /// and adding a rule would silently widen a port.
    #[test]
    fn one_rule_makes_everything_else_a_drop() {
        let text = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Tcp,
            Some((443, 443)),
            "0.0.0.0/0",
        )])]);
        assert!(text.contains("tcp dport 443 counter return"), "{text}");
        assert!(text.contains("counter drop"), "{text}");
    }

    /// The reply to something this node allowed comes back without needing a
    /// second rule. Everybody's first firewall breaks on this.
    #[test]
    fn the_answer_to_an_allowed_request_is_not_a_second_rule() {
        let text = per_port(&[guarded(vec![rule(
            Direction::Egress,
            Protocol::Tcp,
            Some((443, 443)),
            "0.0.0.0/0",
        )])]);
        assert!(
            text.contains("ct state established,related counter accept"),
            "{text}"
        );
    }

    /// Towards the guest is towards its address; away from it is away from
    /// its address. Getting this the wrong way round is a firewall that looks
    /// right and blocks everything.
    #[test]
    fn the_directions_are_named_from_the_guests_point_of_view() {
        // A rule each way, so both chains exist and both jumps can be read.
        let text = per_port(&[guarded(vec![
            rule(
                Direction::Ingress,
                Protocol::Tcp,
                Some((22, 22)),
                "10.0.0.0/8",
            ),
            rule(
                Direction::Egress,
                Protocol::Tcp,
                Some((53, 53)),
                "0.0.0.0/0",
            ),
        ])]);
        assert!(
            text.contains("ip daddr 10.19.136.5 jump vt0web1a2b-in"),
            "{text}"
        );
        assert!(
            text.contains("ip saddr 10.19.136.5 jump vt0web1a2b-out"),
            "{text}"
        );
        assert!(text.contains("ip saddr 10.0.0.0/8 tcp dport 22"), "{text}");
    }

    /// **A port with only ingress rules still reaches the world.**
    ///
    /// The platform's stance is written down twice — in
    /// `velstra_cloud_model::security` and in the REST contract, as something a
    /// client may rely on — and this table said the opposite: any rule at all
    /// closed *both* directions, so a guest with a security group could be
    /// reached and could reach nothing. It could not resolve a name, fetch a
    /// package, or finish its own cloud-init.
    #[test]
    fn a_port_with_only_ingress_rules_still_reaches_the_world() {
        let text = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Tcp,
            Some((443, 443)),
            "0.0.0.0/0",
        )])]);
        assert!(
            text.contains("ip daddr 10.19.136.5 jump vt0web1a2b-in"),
            "the ingress rule was not programmed: {text}"
        );
        assert!(
            !text.contains("jump vt0web1a2b-out"),
            "a port with no egress rule was sent into an egress chain: {text}"
        );
        assert!(
            !text.contains("chain vt0web1a2b-out"),
            "an egress chain was written whose only rule is the drop: {text}"
        );
    }

    /// And the other way round: an egress-only port is closed outbound except
    /// for what it names, and left open inbound.
    #[test]
    fn a_port_with_only_egress_rules_is_not_closed_inbound() {
        let text = per_port(&[guarded(vec![rule(
            Direction::Egress,
            Protocol::Udp,
            Some((53, 53)),
            "0.0.0.0/0",
        )])]);
        assert!(
            text.contains("chain vt0web1a2b-out"),
            "the egress rule was not programmed: {text}"
        );
        assert!(
            !text.contains("chain vt0web1a2b-in"),
            "an ingress chain was written whose only rule is the drop: {text}"
        );
    }

    /// Adding a rule still cannot widen anything — the property the
    /// both-directions reading was protecting.
    #[test]
    fn adding_an_egress_rule_narrows_egress_rather_than_widening_it() {
        let open = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Tcp,
            Some((443, 443)),
            "0.0.0.0/0",
        )])]);
        let narrowed = per_port(&[guarded(vec![
            rule(
                Direction::Ingress,
                Protocol::Tcp,
                Some((443, 443)),
                "0.0.0.0/0",
            ),
            rule(
                Direction::Egress,
                Protocol::Tcp,
                Some((53, 53)),
                "0.0.0.0/0",
            ),
        ])]);
        assert!(!open.contains("chain vt0web1a2b-out"), "{open}");
        assert!(narrowed.contains("chain vt0web1a2b-out"), "{narrowed}");
        assert!(
            narrowed.contains("counter drop"),
            "the new egress chain does not end in a drop: {narrowed}"
        );
    }

    #[test]
    fn a_v6_remote_is_matched_in_the_v6_family() {
        let text = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Tcp,
            Some((443, 443)),
            "fd00:19::/64",
        )])]);
        assert!(text.contains("ip6 saddr fd00:19::/64"), "{text}");
    }

    /// "From anywhere" is written out in the model and must not become a match
    /// on one family — a `0.0.0.0/0` rule that refused v6 would be a rule
    /// nobody wrote.
    #[test]
    fn anywhere_matches_both_families() {
        let text = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Tcp,
            Some((80, 80)),
            "::/0",
        )])]);
        assert!(!text.contains("saddr ::/0"), "{text}");
        assert!(text.contains("tcp dport 80 counter return"), "{text}");
    }

    #[test]
    fn a_range_is_a_range() {
        let text = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Udp,
            Some((30_000, 30_010)),
            "0.0.0.0/0",
        )])]);
        assert!(text.contains("udp dport 30000-30010"), "{text}");
    }

    #[test]
    fn icmp_is_named_per_family() {
        // A real prefix settles the family: `10.0.0.0/8` can only be v4.
        // "Anywhere" does not, and has its own test.
        let v4 = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Icmp,
            None,
            "10.0.0.0/8",
        )])]);
        assert!(v4.contains("meta l4proto icmp"), "{v4}");
        assert!(!v4.contains("ipv6-icmp"), "{v4}");
        let v6 = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Icmp,
            None,
            "fd00::/8",
        )])]);
        assert!(v6.contains("meta l4proto ipv6-icmp"), "{v6}");
    }

    /// **"Allow ping from anywhere" means from anywhere, on either family.**
    ///
    /// The family used to be chosen from whether the *remote* carried a colon,
    /// which is a fact about the remote and not about the packet. `0.0.0.0/0`
    /// is how the rule is written, and it emitted `icmp` alone — so on a guest
    /// with a v6 address every ICMPv6 hit the terminal drop, on a port whose
    /// operator had asked for ICMP and been told it was in force. Ping,
    /// traceroute and any Packet Too Big for a flow conntrack does not hold.
    #[test]
    fn an_icmp_rule_from_anywhere_reaches_a_guest_on_either_family() {
        let text = per_port(&[guarded(vec![rule(
            Direction::Ingress,
            Protocol::Icmp,
            None,
            "0.0.0.0/0",
        )])]);
        assert!(
            text.contains("ipv6-icmp"),
            "a rule from anywhere refused ICMPv6: {text}"
        );
        assert!(
            text.contains("icmp"),
            "a rule from anywhere refused ICMPv4: {text}"
        );
    }

    /// A rule that admits a group nobody is in comes to no allowance, and
    /// closes its direction all the same.
    #[test]
    fn a_direction_whose_rules_come_to_nothing_is_closed() {
        let port = Guarded {
            allowed: Allowed {
                rules: Vec::new(),
                restricted: [Direction::Ingress].into(),
            },
            ..guarded(Vec::new())
        };
        let routed = per_port(std::slice::from_ref(&port));
        assert!(
            routed.contains("ip daddr 10.19.136.5 jump vt0web1a2b-in"),
            "{routed}"
        );
        assert!(
            routed.contains("chain vt0web1a2b-in {\n    counter drop"),
            "{routed}"
        );
        assert!(!routed.contains("vt0web1a2b-out"), "{routed}");
        let switched = ruleset_bridge(std::slice::from_ref(&port), true);
        assert!(
            switched.contains("chain vt0web1a2b-bin {\n    counter drop"),
            "{switched}"
        );
        assert!(!switched.contains("vt0web1a2b-bout"), "{switched}");
    }

    /// Two passes over an unchanged world write the same bytes, which is what
    /// lets the caller tell "nothing to do" from "something moved".
    #[test]
    fn the_ruleset_is_stable() {
        let ports = vec![
            guarded(vec![rule(
                Direction::Ingress,
                Protocol::Tcp,
                Some((443, 443)),
                "0.0.0.0/0",
            )]),
            Guarded {
                closed: false,
                mac: None,
                foreign: false,
                range: None,
                port: "projects/p1/ports/db".into(),
                tap: "vt0db99ff".into(),
                addresses: vec!["10.19.136.6".into()],
                allowed: vec![rule(
                    Direction::Ingress,
                    Protocol::Tcp,
                    Some((5432, 5432)),
                    "10.0.0.0/8",
                )]
                .into(),
            },
        ];
        assert_eq!(per_port(&ports), per_port(&ports));
    }

    #[test]
    fn what_was_dropped_is_read_back_per_port_and_direction() {
        let listing = serde_json::json!({"nftables": [
            {"rule": {"chain": "vt0web1a2b-in", "expr": [
                {"counter": {"packets": 12, "bytes": 800}}, {"drop": null}]}},
            {"rule": {"chain": "vt0web1a2b-out", "expr": [
                {"counter": {"packets": 3, "bytes": 200}}, {"drop": null}]}},
            // An accept's counter is not a drop and must not be read as one.
            {"rule": {"chain": "vt0web1a2b-in", "expr": [
                {"match": {}}, {"counter": {"packets": 900, "bytes": 90000}}, {"accept": null}]}},
        ]});
        let ports = [guarded(vec![rule(
            Direction::Ingress,
            Protocol::Tcp,
            Some((443, 443)),
            "0.0.0.0/0",
        )])];
        let seen = counters(&listing, &ports);
        assert_eq!(
            seen.get("projects/p1/ports/web").copied(),
            Some(Dropped {
                inbound_packets: 12,
                inbound_bytes: 800,
                outbound_packets: 3,
                outbound_bytes: 200,
            })
        );
    }

    /// A port nothing is filtering reports nothing, rather than zero: zero
    /// would say "nothing was dropped", and the truth is "nothing was judged".
    #[test]
    fn a_port_with_no_chains_reports_nothing_rather_than_zero() {
        let ports = [guarded(Vec::new())];
        assert!(counters(&serde_json::json!({"nftables": []}), &ports).is_empty());
    }
}
