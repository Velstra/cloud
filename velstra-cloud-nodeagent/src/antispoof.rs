//! What a guest may claim to be, enforced where every frame is seen.
//!
//! **The gap this closes.** On the local datapath a guest was identified by
//! its source address and nothing else. The metadata service reads the peer's
//! address and hands over that guest's user-data and SSH keys; the firewall
//! jumps into a port's chains on the address the platform allocated; a routed
//! floating IP is delivered to an address. So a guest that took its
//! neighbour's address — one gratuitous ARP — read the neighbour's keys, was
//! unfiltered (it matched no jump, and the forward policy is accept), and
//! intercepted anything sent to it. The Velstra fabric binds address and MAC
//! to a port when it creates one; nothing here did.
//!
//! **Why the `bridge` family and not `inet`.** The `forward` hook of the
//! `inet` family is only traversed for packets the host *routes*. Two guests
//! on one segment are bridged, so their frames never reach it — unless
//! `br_netfilter` happens to be loaded, which nothing here arranges and which
//! a machine that also runs Docker has and a bare one does not. A security
//! property that depends on what else is installed is not a security property.
//! The `bridge` family hooks the bridge's own path and sees every frame,
//! whoever it is for.
//!
//! **What is bound.** For each tap: the addresses the platform gave that port,
//! in ARP and in IP, and — where the platform chose it — the MAC, both as the
//! frame's source and as the client hardware address inside a DHCP request. A
//! frame arriving on a tap claiming anything else is dropped and counted.
//! Nothing is said about traffic *to* a guest: that is the firewall's
//! question, and this one is only "are you who you say you are".
//!
//! **Why DHCP's `chaddr` is bound here.** The DHCP responder promises to
//! identify a guest by `(tap, chaddr)` (see [`crate::dhcp`]). On a shared
//! bridge it cannot keep that promise by itself: its socket is bound to the
//! bridge, which every guest on the segment shares, so it learns the segment
//! and not the tap, and the MAC written *inside* the BOOTP payload is all that
//! is left to pick the guest out — a MAC any guest can write. The frame's
//! `ether saddr` is already bound to the tap above, but `chaddr` is a field of
//! the payload, not of the frame, so a guest could ask with its own source MAC
//! and its neighbour's `chaddr` and be handed the neighbour's lease: address,
//! hostname and options. This table sees the real ingress tap, so it is where
//! the second half of the pair is checked.
//!
//! **A tap nobody can judge is closed**, in both directions: what the guest
//! sends before anything looks at it, and what is meant for it on its way out
//! of the bridge, which is also where a frame the host itself routed passes.
//!
//! **A tap with no address may ask for one, and that is all.** A port the
//! platform has not addressed yet has nothing to send from, and whatever it does
//! send is a claim to an address nobody gave it.
//!
//! **On a wire of the machine's own only the MAC is bound.** Whoever runs that
//! network hands out the addresses there, and this platform does not know them.
//!
//! **What a guest is not.** It is no router and no DHCP server, so it sends
//! neither's messages: a neighbour would take its default route or its resolver
//! from them. And on IPv6 an advertisement is a claim to the address it names,
//! whatever address it is sent from, so that one is checked and not only the
//! source.
//!
//! **What it may choose for itself.** An IPv6 guest makes addresses nobody gave it:
//! a link-local one, and on a `/64` temporary ones, which most systems use for
//! whatever they begin. It may have any that is nobody's: not an address this node
//! knows of a port, of a gateway, of a balancer or from a rule, and not one another
//! guest of the segment has been using. Only so many at a time, because the node
//! remembers every neighbour it hears of and has room for a limited number.
//!
//! Who has been using which is kept in the table, and is carried over when the table
//! is written again: see [`carried_over`].

mod carried;

use std::collections::{BTreeMap, BTreeSet};

pub use carried::carried_over;

/// The table this module owns, and nothing else writes.
pub const TABLE: &str = "velstra-antispoof";

/// One tap and what the guest behind it may claim.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Bound {
    /// The port's full name, which is what a counter is reported against.
    pub port: String,
    /// The tap the frames arrive on. Matched on here — unlike the firewall,
    /// which cannot — because the `bridge` family sees the real ingress
    /// interface. By *name*, so a tap that is not up yet does not stop the
    /// table loading.
    pub tap: String,
    /// The addresses this port holds, both families where it has both.
    pub addresses: Vec<String>,
    /// The MAC the platform gave the guest, when it chose one.
    pub mac: Option<String>,
    /// Whether the addresses on its wire are somebody else's to give.
    pub foreign: bool,
    /// Where it may choose addresses of its own, as a prefix.
    pub range: Option<String>,
    /// Nothing crosses this tap at all. See [`crate::nftfilter::Guarded::closed`].
    pub closed: bool,
}

/// What a tap was caught claiming.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spoofed {
    pub packets: u64,
    pub bytes: u64,
}

/// The DHCP server's port, which every client request is sent to.
const DHCP_SERVER_PORT: u16 = 67;

/// Where `chaddr` starts, in bits from the start of the transport header: the
/// UDP header (8 bytes), then BOOTP's op, htype, hlen, hops (1 each), xid (4),
/// secs, flags (2 each) and ciaddr, yiaddr, siaddr, giaddr (4 each) — 36
/// bytes in all.
const CHADDR_BIT: u32 = (8 + 28) * 8;

/// A MAC as the hexadecimal number nft compares a raw payload field with, or
/// `None` for one that is not a MAC.
fn chaddr_hex(mac: &str) -> Option<String> {
    let octets = velstra_cloud_model::network::parse_mac(mac)?;
    Some(velstra_cloud_model::network::format_mac(&octets).replace(':', ""))
}

/// The chain a tap's checks live in.
pub fn chain(tap: &str) -> String {
    format!("claim-{tap}")
}

/// How many addresses a guest has at a time that nobody gave it, and for how long
/// one counts as its own after it was last heard of.
const CHOSEN_AT_ONCE: u16 = 64;
const CHOSEN_FOR: &str = "1h";

/// The whole table, as `nft -f -` takes it. `taken` are the IPv6 addresses and
/// ranges no guest may choose.
///
/// One chain per tap, entered by ingress interface, and a terminal drop with a
/// counter on it. The counter is the point of the terminal rule: "how often did
/// this guest claim something that is not its own" is the question an operator
/// asks after an incident, and it cannot be answered afterwards.
pub fn ruleset(bound: &[Bound], taken: &[String]) -> String {
    let closed: Vec<&str> = bound
        .iter()
        .filter(|b| b.closed && !b.tap.is_empty())
        .map(|b| b.tap.as_str())
        .collect();
    let bound: Vec<&Bound> = bound
        .iter()
        .filter(|b| !b.closed && !b.tap.is_empty())
        .collect();

    let mut out = String::new();
    // Written whole and replaced atomically — `add` then `delete` then the
    // body — the idiom the filter and NAT tables both use. `nft -f` is
    // *additive*: without this prelude the second pass appends its rules to the
    // first's, so a departed port kept its `claim-<tap>` chain and its
    // `iifname` jump, a re-addressed port went on accepting its old address,
    // and every pass duplicated every rule. The steady-state cache hid it; a
    // real change was where it showed.
    out.push_str(&format!("add table bridge {TABLE}\n"));
    out.push_str(&format!("delete table bridge {TABLE}\n"));
    out.push_str(&format!("table bridge {TABLE} {{\n"));
    out.push_str(&sets(&bound, taken));
    if !closed.is_empty() {
        out.push_str(
            "  chain closed {\n    type filter hook postrouting priority 0; policy accept;\n",
        );
        for tap in &closed {
            out.push_str(&format!("    oifname \"{tap}\" counter drop\n"));
        }
        out.push_str("  }\n");
    }
    // Priority below the bridge filter's default so this runs before anything
    // an operator adds there, and on `prerouting` because the question is
    // about a frame's *origin* — asked as it arrives, before any decision
    // depends on the answer.
    out.push_str(
        "  chain claims {\n    type filter hook prerouting priority dstnat; policy accept;\n",
    );
    for tap in &closed {
        out.push_str(&format!("    iifname \"{tap}\" counter drop\n"));
    }
    if bound.is_empty() {
        out.push_str("  }\n}\n");
        return out;
    }
    for b in &bound {
        // `iifname` and not `iif`: `iif` resolves the name to an interface
        // index when the table is *loaded*, so a tap that is not up yet makes
        // the whole ruleset fail — and taps come and go with guests. Checked
        // against a real `nft`, which refuses `iif "vtporta"` outright with
        // "Interface does not exist".
        out.push_str(&format!(
            "    iifname \"{}\" jump {}\n",
            b.tap,
            chain(&b.tap)
        ));
    }
    out.push_str("  }\n");

    for b in &bound {
        out.push_str(&format!("  chain {} {{\n", chain(&b.tap)));
        // The MAC first, when the platform chose one: an address claim made
        // from a MAC that is not this port's is already a lie, whatever the
        // address says.
        if let Some(mac) = b.mac.as_deref().filter(|m| !m.is_empty()) {
            out.push_str(&format!("    ether saddr != {mac} counter drop\n"));
            out.push_str(&format!("    arp saddr ether != {mac} counter drop\n"));
            // And the MAC a DHCP request names inside its payload: see the
            // module doc. `chaddr` sits 28 bytes into BOOTP, after the 8-byte
            // UDP header — bit 288 of the transport header, 48 bits wide.
            // Before the address accepts below, because a renewal comes from
            // the guest's own address and would otherwise be let through on
            // that alone. Only where the MAC parses: the DHCP responder
            // answers nothing for a port whose MAC does not, so there is no
            // lease behind it to protect.
            if let Some(hex) = chaddr_hex(mac) {
                out.push_str(&format!(
                    "    udp dport {DHCP_SERVER_PORT} @th,{CHADDR_BIT},48 != 0x{hex} counter drop\n"
                ));
            }
        }
        if b.foreign {
            out.push_str("    counter accept\n  }\n");
            continue;
        }
        out.push_str(NOT_A_GUESTS);
        out.push_str(&neighbour_discovery(b));
        for address in &b.addresses {
            if address.contains(':') {
                out.push_str(&format!("    ip6 saddr {address} counter accept\n"));
            } else {
                // ARP is where a claim is *made*: the sender protocol address
                // is what a neighbour will believe. Checked in its own right,
                // because an ARP frame carries no IP header for the rule below
                // to look at.
                out.push_str(&format!(
                    "    arp operation request arp saddr ip {address} counter accept\n"
                ));
                out.push_str(&format!(
                    "    arp operation reply arp saddr ip {address} counter accept\n"
                ));
                out.push_str(&format!("    ip saddr {address} counter accept\n"));
            }
        }
        if let Some(range) = &b.range {
            out.push_str(&chosen(&b.tap, "", "ip6 saddr", range));
        }
        // Everything a guest needs before it has an address of its own. A DHCP
        // discover is sent from 0.0.0.0, so a rule that insisted on the
        // allocated address would refuse the guest the very thing that gives
        // it one.
        out.push_str("    ip saddr 0.0.0.0 udp dport 67 counter accept\n");
        // And before it uses one it asks whether anybody else does.
        out.push_str("    arp operation request arp saddr ip 0.0.0.0 counter accept\n");
        // Anything else claiming to be somebody. Counted, so an operator can
        // ask afterwards.
        out.push_str("    counter drop\n");
        out.push_str("  }\n");
    }
    out.push_str("}\n");
    out
}

/// The answers of a DHCP server and of a router, which no guest gives.
const NOT_A_GUESTS: &str = "    udp sport { 67, 547 } counter drop
    icmpv6 type { nd-router-advert, nd-redirect } counter drop
";

/// The addresses an IPv6 guest makes for itself on any link.
const LINK_LOCAL: &str = "fe80::/10";

impl Bound {
    /// Whether it has an IPv6 address. One that has none says nothing on IPv6.
    fn speaks_v6(&self) -> bool {
        !self.foreign && self.addresses.iter().any(|a| a.contains(':'))
    }

    fn may_choose_in(&self) -> String {
        match &self.range {
            Some(range) => format!("{{ {range}, {LINK_LOCAL} }}"),
            None => LINK_LOCAL.to_string(),
        }
    }
}

/// How an IPv6 guest finds its neighbours and its router: from its own addresses,
/// from its link-local one, and from none at all before it has one.
fn neighbour_discovery(b: &Bound) -> String {
    const CLAIM: &str = "icmpv6 type nd-neighbor-advert ";
    const ASKING: &str = "icmpv6 type { nd-router-solicit, nd-neighbor-solicit, \
                          mld-listener-report, mld2-listener-report } ";
    if !b.speaks_v6() {
        return String::new();
    }
    let mut out = String::new();
    for address in b.addresses.iter().filter(|a| a.contains(':')) {
        out.push_str(&format!(
            "    {CLAIM}icmpv6 taddr {address} counter accept\n"
        ));
    }
    out.push_str(&chosen(&b.tap, CLAIM, "icmpv6 taddr", &b.may_choose_in()));
    out.push_str(&format!("    {CLAIM}counter drop\n"));
    out.push_str(&format!("    {ASKING}ip6 saddr :: counter accept\n"));
    out.push_str(&chosen(&b.tap, ASKING, "ip6 saddr", LINK_LOCAL));
    out
}

/// What is known of the addresses nobody gave out.
fn sets(bound: &[&Bound], taken: &[String]) -> String {
    let mut out =
        String::from("  set taken {\n    type ipv6_addr\n    flags interval\n    auto-merge\n");
    if !taken.is_empty() {
        out.push_str(&format!("    elements = {{ {} }}\n", taken.join(", ")));
    }
    out.push_str(&format!(
        "  }}\n  set chosen {{\n    type ifname . ipv6_addr\n    size 65535\n    \
         flags dynamic,timeout\n    timeout {CHOSEN_FOR}\n  }}\n"
    ));
    for b in bound.iter().filter(|b| b.speaks_v6()) {
        out.push_str(&format!(
            "  set {} {{\n    type ipv6_addr\n    size {CHOSEN_AT_ONCE}\n    \
             flags dynamic,timeout\n    timeout {CHOSEN_FOR}\n  }}\n",
            chosen_by(&b.tap)
        ));
    }
    out
}

fn chosen_by(tap: &str) -> String {
    format!("chosen-{tap}")
}

/// Let through a frame of the kind `when` whose `field` is an address in `range`
/// that is nobody else's, and note whose it is now. One too many goes on to
/// whatever drop comes next.
fn chosen(tap: &str, when: &str, field: &str, range: &str) -> String {
    let when = format!("    {when}{field} {range}");
    let mine = chosen_by(tap);
    let noted = |how: &str| {
        format!("{how} @{mine} {{ {field} }} {how} @chosen {{ meta ibrname . {field} }}")
    };
    format!(
        "{when} {field} @taken counter drop
{when} {field} @{mine} {} counter accept
{when} meta ibrname . {field} @chosen counter drop
{when} {} counter accept
",
        noted("update"),
        noted("add")
    )
}

/// The taps a listing of this table lets through, once they are who they say, and
/// the ones it closes.
pub fn taps_in(listing: &serde_json::Value) -> (BTreeSet<String>, BTreeSet<String>) {
    let entries = listing["nftables"].as_array().into_iter().flatten();
    let rules = entries.filter_map(|entry| entry.get("rule"));
    let taps = rules
        .filter(|rule| rule["chain"] == "claims")
        .filter_map(|rule| {
            let expressions = rule["expr"].as_array()?;
            let tap = expressions.first()?["match"]["right"].as_str()?;
            let closed = expressions.iter().any(|e| e.get("drop").is_some());
            Some((tap.to_string(), closed))
        });
    let (closed, open): (Vec<_>, Vec<_>) = taps.partition(|(_, closed)| *closed);
    let names = |taps: Vec<(String, bool)>| taps.into_iter().map(|(tap, _)| tap).collect();
    (names(open), names(closed))
}

/// What each port was caught claiming, read from `nft -j list table`.
///
/// The terminal drop of each chain, by the chain's name. A chain nothing has
/// hit yet reports zero rather than being absent: "nobody has tried" and "this
/// port is not guarded" are different answers and a caller must not have to
/// guess which one an empty map means.
pub fn spoofed(listing: &serde_json::Value, bound: &[Bound]) -> BTreeMap<String, Spoofed> {
    let mut out: BTreeMap<String, Spoofed> = bound
        .iter()
        .filter(|b| !b.closed && !b.tap.is_empty())
        .map(|b| (b.port.clone(), Spoofed::default()))
        .collect();
    let by_chain: BTreeMap<String, &Bound> = bound.iter().map(|b| (chain(&b.tap), b)).collect();

    let Some(items) = listing.get("nftables").and_then(|n| n.as_array()) else {
        return out;
    };
    for item in items {
        let Some(rule) = item.get("rule") else {
            continue;
        };
        if rule.get("table").and_then(|t| t.as_str()) != Some(TABLE) {
            continue;
        }
        let Some(chain_name) = rule.get("chain").and_then(|c| c.as_str()) else {
            continue;
        };
        let Some(b) = by_chain.get(chain_name) else {
            continue;
        };
        let Some(expressions) = rule.get("expr").and_then(|e| e.as_array()) else {
            continue;
        };
        // The terminal drop: a rule that counts and drops and matches nothing
        // else. Any other counted rule in the chain is an *accept*.
        let drops = expressions.iter().any(|e| e.get("drop").is_some());
        if !drops {
            continue;
        }
        // The MAC rule also drops, and it is a real catch too — both are "this
        // guest claimed something that is not its own", so both are counted
        // into the same number.
        for e in expressions {
            let Some(counter) = e.get("counter") else {
                continue;
            };
            let entry = out.entry(b.port.clone()).or_default();
            entry.packets += counter
                .get("packets")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            entry.bytes += counter
                .get("bytes")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(tap: &str, address: &str, mac: Option<&str>) -> Bound {
        Bound {
            port: format!("projects/p1/ports/{tap}"),
            tap: tap.to_string(),
            addresses: vec![address.to_string()],
            mac: mac.map(str::to_string),
            foreign: false,
            range: None,
            closed: false,
        }
    }

    /// The order is what makes it safe: what is taken first, and what somebody
    /// else has been using before anything is noted as one's own.
    #[test]
    fn an_ipv6_guest_chooses_addresses_that_are_nobodys() {
        let given = bound("vta", "fd00:10::5", Some("52:54:00:aa:bb:cc"));
        let choosing = Bound {
            range: Some("fd00:10::/64".into()),
            ..given.clone()
        };
        let text = ruleset(&[choosing], &["fd00:10::1".into(), "fd00:10::6".into()]);
        assert!(
            text.contains("elements = { fd00:10::1, fd00:10::6 }"),
            "{text}"
        );
        let order = [
            "ip6 saddr fd00:10::5 counter accept",
            "ip6 saddr fd00:10::/64 ip6 saddr @taken counter drop",
            "ip6 saddr fd00:10::/64 ip6 saddr @chosen-vta update",
            "ip6 saddr fd00:10::/64 meta ibrname . ip6 saddr @chosen counter drop",
            "ip6 saddr fd00:10::/64 add @chosen-vta",
        ]
        .map(|rule| text.find(rule).unwrap_or_else(|| panic!("{rule}: {text}")));
        assert!(order.is_sorted(), "{text}");
        // Elsewhere than on a /64 it makes none but its link-local one.
        let text = ruleset(&[given], &[]);
        assert!(
            text.contains("ip6 saddr fe80::/10 add @chosen-vta"),
            "{text}"
        );
        assert!(!text.contains("fd00:10::/64"), "{text}");
        // And without IPv6 there is nothing to choose.
        let text = ruleset(&[bound("vtb", "10.0.0.5", None)], &[]);
        assert!(!text.contains("chosen-vtb"), "{text}");
    }

    /// Nothing is known of the guest, so nothing about it can be matched on
    /// but the wire it is on.
    #[test]
    fn a_tap_nobody_can_judge_is_closed_both_ways_and_its_neighbour_is_not() {
        let shut = Bound {
            port: "projects/p1/ports/shut".into(),
            tap: "vtshut".into(),
            closed: true,
            ..Default::default()
        };
        let rules = ruleset(&[shut.clone(), bound("vtopen", "10.0.0.5", None)], &[]);
        assert!(rules.contains("iifname \"vtshut\" counter drop"), "{rules}");
        assert!(rules.contains("oifname \"vtshut\" counter drop"), "{rules}");
        assert!(rules.contains("hook postrouting"), "{rules}");
        assert!(
            rules.contains("iifname \"vtopen\" jump claim-vtopen"),
            "{rules}"
        );
        assert!(!rules.contains("oifname \"vtopen\""), "{rules}");
        assert!(ruleset(&[shut], &[]).contains("iifname \"vtshut\" counter drop"));
    }

    /// A guest may claim its own address and nothing else — and the claim is
    /// checked in ARP, which is where one is actually made.
    ///
    /// The attack this closes: guest B sends a gratuitous ARP for guest A's
    /// address. Afterwards the metadata service, which identifies a caller by
    /// its source address alone, hands B the user-data and SSH keys the
    /// platform wrote for A; B matches no firewall jump, so it is unfiltered
    /// in both directions; and anything sent to A's address arrives at B.
    #[test]
    fn a_guest_may_claim_its_own_address_and_nothing_else() {
        let text = ruleset(
            &[bound("vta", "10.19.136.2", Some("52:54:00:aa:bb:cc"))],
            &[],
        );

        // Entered by the wire the frame arrived on. That is the whole reason
        // this table is in the `bridge` family: the `inet` forward hook never
        // sees a frame from one guest to its neighbour on the same segment.
        assert!(text.contains("table bridge velstra-antispoof"), "{text}");
        assert!(text.contains("hook prerouting"), "{text}");
        assert!(text.contains("iifname \"vta\" jump claim-vta"), "{text}");

        // ARP, in its own right: an ARP frame carries no IP header, so a rule
        // matching `ip saddr` would let every forged claim through.
        assert!(
            text.contains("arp operation request arp saddr ip 10.19.136.2"),
            "nothing checked the sender's ARP claim: {text}"
        );
        assert!(
            text.contains("arp operation reply arp saddr ip 10.19.136.2"),
            "a gratuitous ARP is a reply, and it was unchecked: {text}"
        );
        assert!(
            text.contains("ip saddr 10.19.136.2 counter accept"),
            "{text}"
        );
        assert!(
            text.contains("ether saddr != 52:54:00:aa:bb:cc counter drop"),
            "the MAC the platform chose was not bound: {text}"
        );

        // And a terminal drop, with a counter on it: "how often did this guest
        // claim something that is not its own" is the question afterwards.
        assert!(text.contains("counter drop"), "{text}");

        // DHCP still works. A discover comes from 0.0.0.0, so a rule insisting
        // on the allocated address would refuse a guest the very exchange that
        // gives it one.
        assert!(
            text.contains("ip saddr 0.0.0.0 udp dport 67 counter accept"),
            "a guest could not ask for its own address: {text}"
        );
    }

    /// **A guest cannot ask for its neighbour's lease.**
    ///
    /// On a shared bridge the DHCP responder hears the segment, not the tap,
    /// and picks the guest out by the `chaddr` inside the request — which the
    /// guest writes. Bound here to the tap the frame really arrived on, so the
    /// `(tap, chaddr)` identity the responder promises is the kernel's.
    #[test]
    fn a_dhcp_request_may_only_name_the_ports_own_mac() {
        let text = ruleset(
            &[bound("vta", "10.19.136.2", Some("52:54:00:AA:bb:cc"))],
            &[],
        );
        let rule = "    udp dport 67 @th,288,48 != 0x525400aabbcc counter drop\n";
        assert!(
            text.contains(rule),
            "a DHCP request could name any MAC: {text}"
        );
        // Ahead of every accept: a renewal comes from the guest's own
        // address, and the DISCOVER from 0.0.0.0 — both are accepted by
        // rules that know nothing of the payload.
        let at = text.find(rule).unwrap();
        for accept in [
            "ip saddr 10.19.136.2 counter accept",
            "ip saddr 0.0.0.0 udp dport 67 counter accept",
        ] {
            let later = text.find(accept).unwrap_or_else(|| panic!("{text}"));
            assert!(at < later, "{accept} comes first: {text}");
        }

        // No MAC chosen by the platform: nothing to compare against, and the
        // responder has no lease for such a port either.
        let unknown = ruleset(&[bound("vtb", "10.19.136.3", None)], &[]);
        assert!(!unknown.contains("@th"), "{unknown}");
        // A MAC that does not parse is not turned into a number nft would
        // read as something else.
        assert_eq!(chaddr_hex("52:54:00:aa:bb"), None);
        assert_eq!(chaddr_hex("not a mac"), None);
        assert_eq!(
            chaddr_hex("02-00-00-00-00-01").as_deref(),
            Some("020000000001")
        );
    }

    /// A port without an address may ask for one, and one on a wire whose
    /// addresses are somebody else's sends from any: there only the MAC is known.
    #[test]
    fn a_port_with_no_address_asks_for_one_and_a_foreign_one_is_bound_to_its_mac() {
        let mut unaddressed = bound("vtb", "10.19.136.3", Some("52:54:00:aa:bb:cc"));
        unaddressed.addresses.clear();
        let foreign = Bound {
            foreign: true,
            ..unaddressed.clone()
        };
        let asking = ruleset(&[unaddressed], &[]);
        assert!(!asking.contains("ip6 saddr"), "{asking}");
        assert!(
            asking.contains("ip saddr 0.0.0.0 udp dport 67 counter accept"),
            "{asking}"
        );
        assert!(asking.ends_with("    counter drop\n  }\n}\n"), "{asking}");
        let text = ruleset(&[foreign], &[]);
        assert!(text.contains("ether saddr != 52:54:00:aa:bb:cc"), "{text}");
        assert!(text.ends_with("    counter accept\n  }\n}\n"), "{text}");
        // With nobody on it the table still exists: one that is absent is one
        // whose counters cannot be read, and "nobody has tried" would be
        // indistinguishable from "nothing is guarded".
        assert!(ruleset(&[], &[]).contains("table bridge velstra-antispoof"));
    }

    /// **The table is replaced, not added to.**
    ///
    /// `nft -f` is additive. Without an `add`/`delete` prelude the second pass
    /// appended to the first — a port that went away kept its `claim` chain and
    /// its `iifname` jump, and a spoofer whose old rule still stood went on
    /// being accepted. The prelude replaces the whole table atomically.
    #[test]
    fn the_antispoof_table_is_replaced_and_not_added_to() {
        let text = ruleset(&[bound("vtb", "10.19.136.3", None)], &[]);
        assert!(
            text.contains("delete table bridge velstra-antispoof"),
            "no delete prelude, so nft appends: {text}"
        );
        // The add has to precede the delete, or the delete fails on a table
        // that is not there yet and the whole file is refused.
        let add = text.find("add table bridge velstra-antispoof");
        let del = text.find("delete table bridge velstra-antispoof");
        assert!(add < del, "the delete comes before the add: {text}");
        // A port that is gone this pass leaves no chain behind.
        assert!(!text.contains("claim-vtgone"), "{text}");
    }

    /// Both families, each checked in its own terms.
    #[test]
    fn a_dual_stack_guest_is_bound_on_both() {
        let mut b = bound("vtc", "10.19.136.4", None);
        b.addresses.push("fd00:1::4".into());
        let text = ruleset(&[b], &[]);
        assert!(text.contains("ip saddr 10.19.136.4"), "{text}");
        assert!(text.contains("ip6 saddr fd00:1::4"), "{text}");
        // Neighbour discovery needs a source of `::` before an address is
        // settled, exactly as DHCP does for v4 — and nothing else does.
        assert!(
            text.contains("mld2-listener-report } ip6 saddr :: counter accept"),
            "{text}"
        );
        // An advertisement is a claim to the address it names.
        assert!(
            text.contains("nd-neighbor-advert icmpv6 taddr fd00:1::4 counter accept"),
            "{text}"
        );
    }

    /// The counter is read back per port, and a port nobody has attacked
    /// reports zero rather than being missing.
    #[test]
    fn what_a_port_was_caught_claiming_is_read_back_by_name() {
        let guarded = vec![bound("vta", "10.19.136.2", None)];
        let listing = serde_json::json!({ "nftables": [
            { "rule": { "table": TABLE, "chain": "claim-vta", "expr": [
                { "counter": { "packets": 7, "bytes": 420 } },
                { "drop": null }
            ] } },
            // An accept in the same chain is not a catch.
            { "rule": { "table": TABLE, "chain": "claim-vta", "expr": [
                { "counter": { "packets": 99, "bytes": 9999 } },
                { "accept": null }
            ] } },
        ]});
        let seen = spoofed(&listing, &guarded);
        let caught = seen
            .get("projects/p1/ports/vta")
            .expect("a guarded port reports, even at zero");
        assert_eq!(caught.packets, 7);
        assert_eq!(caught.bytes, 420);

        let quiet = spoofed(&serde_json::json!({ "nftables": [] }), &guarded);
        assert_eq!(
            quiet.get("projects/p1/ports/vta").copied(),
            Some(Spoofed::default()),
            "a port nobody has attacked went missing instead of reporting zero"
        );
    }
}
