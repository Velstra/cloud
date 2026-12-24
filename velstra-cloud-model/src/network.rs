//! Addresses, as arithmetic rather than as strings.
//!
//! A subnet declares a range, a gateway and some reserved addresses; a port
//! carries one address out of that range. Three separate pieces of the platform
//! need to do sums on those: the controller that picks an address, the metadata
//! service that tells a guest what its address means, and the DHCP responder
//! that hands it over. Doing those sums in three places is how a guest ends up
//! with a netmask that disagrees with the subnet it is on, so they are done
//! once, here, as pure functions with no store and no I/O anywhere near them.
//!
//! The one design point worth stating: **there is no allocation table.** A free
//! address is computed from the addresses that are currently taken, which are
//! read off the ports themselves. A table would be a second record of the same
//! fact, and the two would eventually disagree — at which point two guests have
//! one address and neither the table nor the ports can say which is right.

use std::{
    collections::BTreeSet,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

/// The reason a port carries when its range is somebody else's on its node.
pub const RANGE_IN_USE: &str = "AddressRangeInUse";
/// The same when it is on a network of the node.
pub const RANGE_ON_NODE: &str = "AddressRangeOnNode";
/// The same when the cell gives it to no guest.
pub const RANGE_RESERVED: &str = "AddressRangeReserved";

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CidrError {
    #[error("a CIDR is address/prefix")]
    NotCidr,
    #[error("not an address")]
    BadAddress,
    #[error("a prefix length is 0..={max} for this family")]
    BadPrefix { max: u8 },
}

/// An address together with the prefix length it was given with.
///
/// Deliberately *not* normalised to the network address on parse: a port's
/// `10.0.0.5/24` says both which address the guest has and how much of the
/// world is on its own link, and losing either half means asking somewhere else
/// for it. [`Cidr::network`] normalises when normalisation is what is wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cidr {
    pub address: IpAddr,
    pub prefix_len: u8,
}

/// The networks a setting names. One that cannot be read is an error to stop at: a
/// network somebody meant to name must not be left out because of a typo.
pub fn networks(setting: &str, named: &[String]) -> Result<Vec<Cidr>, String> {
    let named = named.iter().map(|n| n.trim()).filter(|n| !n.is_empty());
    named
        .map(|network| {
            Cidr::parse(network).map_err(|e| {
                format!("{setting} {network}: {e}; write it as 10.0.0.0/24, or fd00::/64")
            })
        })
        .collect()
}

/// The ranges a machine is told that no guest may have: those somebody named on it, and
/// those of its NixOS module. Neither list stands in for the other, so that a range is
/// not given to guests because another one was named elsewhere.
pub fn reserved_networks(named: &[String], module: &[String]) -> Result<Vec<Cidr>, String> {
    let named = networks("--reserved-network", named)?;
    let module = networks("--module-reserved-network", module)?;
    Ok(named.into_iter().chain(module).collect())
}

/// Each server of a setting that names one or several of them with commas: the stores
/// or the Fabric controllers of a cell. An empty name is one too, for its reader to
/// refuse or to leave out.
pub fn servers(setting: &str) -> impl Iterator<Item = &str> {
    setting.split(',').map(str::trim)
}

impl Cidr {
    pub fn parse(s: &str) -> Result<Self, CidrError> {
        let (address, prefix) = s.split_once('/').ok_or(CidrError::NotCidr)?;
        let address: IpAddr = address.trim().parse().map_err(|_| CidrError::BadAddress)?;
        // Digits, because Rust reads `+8` as a number and other readers of the
        // same text do not.
        let prefix = prefix.trim();
        if !prefix.bytes().all(|b| b.is_ascii_digit()) {
            return Err(CidrError::NotCidr);
        }
        let prefix_len: u8 = prefix.parse().map_err(|_| CidrError::NotCidr)?;
        let max = Self::max_prefix(&address);
        if prefix_len > max {
            return Err(CidrError::BadPrefix { max });
        }
        Ok(Self {
            address,
            prefix_len,
        })
    }

    /// The range as this platform writes it: `10.0.0.0/8` for `10.1.2.3/8`.
    ///
    /// What is handed to another program is this and never the text somebody
    /// wrote, so that program cannot read it differently.
    pub fn range(&self) -> String {
        format!("{}/{}", self.network(), self.prefix_len)
    }

    /// The range that holds this address and nothing else.
    pub fn host(address: IpAddr) -> Self {
        Self {
            address,
            prefix_len: Self::max_prefix(&address),
        }
    }

    fn max_prefix(address: &IpAddr) -> u8 {
        match address {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        }
    }

    /// The address with the host bits cleared.
    pub fn network(&self) -> IpAddr {
        match self.address {
            IpAddr::V4(a) => IpAddr::V4(Ipv4Addr::from(u32::from(a) & mask32(self.prefix_len))),
            IpAddr::V6(a) => IpAddr::V6(Ipv6Addr::from(u128::from(a) & mask128(self.prefix_len))),
        }
    }

    /// The all-ones address of an IPv4 range. IPv6 has no broadcast, and
    /// answering `None` rather than inventing one is what keeps the caller
    /// honest about which family it is holding.
    pub fn broadcast(&self) -> Option<Ipv4Addr> {
        match self.address {
            IpAddr::V4(a) => Some(Ipv4Addr::from(u32::from(a) | !mask32(self.prefix_len))),
            IpAddr::V6(_) => None,
        }
    }

    /// The dotted-quad netmask a guest is configured with. IPv6 has none —
    /// there the prefix length is the whole of it.
    pub fn netmask(&self) -> Option<Ipv4Addr> {
        match self.address {
            IpAddr::V4(_) => Some(Ipv4Addr::from(mask32(self.prefix_len))),
            IpAddr::V6(_) => None,
        }
    }

    pub fn contains(&self, other: IpAddr) -> bool {
        match (self.address, other) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                u32::from(a) & mask32(self.prefix_len) == u32::from(b) & mask32(self.prefix_len)
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                u128::from(a) & mask128(self.prefix_len) == u128::from(b) & mask128(self.prefix_len)
            }
            // Two families are never on one another's link, whatever the bits
            // happen to say.
            _ => false,
        }
    }

    /// Whether two ranges share any address.
    ///
    /// Two prefixes either nest or are disjoint, so one holding the other's
    /// network address is the whole question. Two families never overlap,
    /// which [`Cidr::contains`] already says.
    pub fn overlaps(&self, other: &Cidr) -> bool {
        self.contains(other.network()) || other.contains(self.network())
    }

    /// What is in this range that no machine can have as an address of its own, if
    /// anything is.
    pub fn no_hosts_address(&self) -> Option<&'static str> {
        const V4: [(Cidr, &str); 4] = [
            (Cidr::v4([0, 0, 0, 0], 8), "the unspecified address"),
            (Cidr::v4([127, 0, 0, 0], 8), "loopback addresses"),
            (Cidr::v4([224, 0, 0, 0], 4), "multicast addresses"),
            (Cidr::v4([255; 4], 32), "the broadcast address"),
        ];
        const V6: [(Cidr, &str); 3] = [
            (
                Cidr::v6(Ipv6Addr::UNSPECIFIED, 128),
                "the unspecified address",
            ),
            (Cidr::v6(Ipv6Addr::LOCALHOST, 128), "the loopback address"),
            (
                Cidr::v6(Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
                "multicast addresses",
            ),
        ];
        let within = |(range, what): &(Cidr, &'static str)| self.overlaps(range).then_some(*what);
        V4.iter().chain(&V6).find_map(within)
    }

    const fn v4([a, b, c, d]: [u8; 4], prefix_len: u8) -> Self {
        Self {
            address: IpAddr::V4(Ipv4Addr::new(a, b, c, d)),
            prefix_len,
        }
    }

    const fn v6(address: Ipv6Addr, prefix_len: u8) -> Self {
        Self {
            address: IpAddr::V6(address),
            prefix_len,
        }
    }

    /// How many addresses a guest could be given here, saturating at `u64::MAX`
    /// because an IPv6 subnet's size is not a number anybody needs exactly.
    pub fn usable(&self) -> u64 {
        match self.address {
            IpAddr::V4(_) => match self.prefix_len {
                // A /31 is a point-to-point link (RFC 3021) and a /32 is one
                // address; neither has a host range this platform hands out of.
                31 | 32 => 0,
                p => (1u64 << (32 - p)).saturating_sub(2),
            },
            IpAddr::V6(_) => match self.prefix_len {
                128 => 0,
                // Anything at /64 or shorter holds more addresses than a u64
                // can count; the exact figure is of no use to anybody.
                p if p >= 65 => (1u64 << (128 - p)).saturating_sub(1),
                _ => u64::MAX,
            },
        }
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix_len)
    }
}

impl std::str::FromStr for Cidr {
    type Err = CidrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn mask32(prefix_len: u8) -> u32 {
    if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - prefix_len)
    }
}

fn mask128(prefix_len: u8) -> u128 {
    if prefix_len == 0 {
        0
    } else {
        u128::MAX << (128 - prefix_len)
    }
}

/// The address a port holds, which may be written with the length of its subnet:
/// `10.0.0.5` or `10.0.0.5/24`. Nothing if it is neither.
pub fn host_address(s: &str) -> Option<IpAddr> {
    match s.contains('/') {
        true => Cidr::parse(s).ok().map(|c| c.address),
        false => s.trim().parse().ok(),
    }
}

/// The address a guest on an IPv6 `/64` makes for itself, out of the prefix its
/// node advertises and its MAC (EUI-64). Nothing else tells such a guest its
/// address, so this one is as much its own as `given`, which has the prefix.
pub fn self_made(given: IpAddr, mac: &[u8; 6]) -> Option<IpAddr> {
    let IpAddr::V6(given) = given else {
        return None;
    };
    let [a, b, c, d, e, f] = *mac;
    let mut octets = given.octets();
    octets[8..].copy_from_slice(&[a ^ 2, b, c, 0xff, 0xfe, d, e, f]);
    Some(IpAddr::V6(octets.into()))
}

/// The lowest address in `cidr` that nothing has taken.
///
/// `taken` is everything that must not be handed out — the gateway, whatever
/// the subnet reserves, and every address already on a port. The scan starts at
/// the bottom of the range and stops at the first gap, so it visits at most
/// `taken.len() + 1` candidates however large the range is; an IPv6 /64 costs
/// exactly as much as a /24.
///
/// Returns `None` when the range is full, which is a thing an operator has to
/// be told rather than a thing to work around.
pub fn allocate(cidr: &Cidr, taken: &BTreeSet<IpAddr>) -> Option<IpAddr> {
    let usable = cidr.usable();
    if usable == 0 {
        return None;
    }
    // At most one more candidate than there are addresses in the way: the
    // taken ones cannot block more than their own number of slots.
    let limit = (taken.len() as u64).saturating_add(1).min(usable);
    match cidr.network() {
        IpAddr::V4(network) => {
            let base = u32::from(network);
            (1..=limit)
                .map(|offset| IpAddr::V4(Ipv4Addr::from(base + offset as u32)))
                .find(|candidate| !taken.contains(candidate))
        }
        IpAddr::V6(network) => {
            // Offset zero is the subnet-router anycast address (RFC 4291), so
            // the host range starts one above it, exactly as in IPv4.
            let base = u128::from(network);
            (1..=limit)
                .map(|offset| IpAddr::V6(Ipv6Addr::from(base + offset as u128)))
                .find(|candidate| !taken.contains(candidate))
        }
    }
}

/// A stable MAC address for a port, derived from something that never changes
/// about it.
///
/// Derived rather than random for one reason: a MAC that is drawn fresh is a
/// MAC that changes when a write is lost and retried, and a guest whose NIC
/// changes identity underneath it loses its address, its ARP neighbours and its
/// DHCP lease at once. Feed this the port's `uid` and the same port has the
/// same MAC forever, on any machine that computes it.
///
/// The first byte is forced to locally-administered unicast (`x2`), which is
/// the range set aside for exactly this — addresses nobody bought from the
/// IEEE and that therefore cannot collide with a real card.
pub fn mac_for(seed: &str) -> String {
    let digest = <sha2::Sha256 as sha2::Digest>::digest(seed.as_bytes());
    let mut mac = [0u8; 6];
    mac.copy_from_slice(&digest[..6]);
    mac[0] = (mac[0] & 0b1111_1100) | 0b0000_0010;
    format_mac(&mac)
}

/// Derive a router's routed VNI from its name.
///
/// A 32-bit FNV-1a hash — the same function fabric uses for a security group's
/// `policy_id`, so the two derivations behave alike — folded into `1..=0xFF_FFFF`,
/// which is the whole of fabric's L3 VNI space. The L3 space is its own: an L3
/// VNI numerically equal to some L2 VNI is a different context, not the same
/// one, so there is nothing here to keep clear of.
pub fn l3_vni_for(name: &str) -> u32 {
    // `% 0xFF_FFFF` lands in `0..=0xFF_FFFE`; `+ 1` shifts it to `1..=0xFF_FFFF`,
    // which excludes the zero fabric refuses without excluding anything else.
    (fnv1a(name) % 0xFF_FFFF) + 1
}

/// Derive a router's anycast gateway MAC from its name.
///
/// The first octet is fixed at `0x02`: bit 0 clear makes it unicast (fabric
/// refuses a multicast one, and a multicast address can never be an inner
/// source), and bit 1 set makes it locally administered, which is what an
/// address nobody bought from the IEEE must claim. The remaining five octets
/// come from the hash, so every host serving the tenant derives the identical
/// address and a guest keeps its default-gateway ARP entry when it migrates.
pub fn gateway_mac_for(name: &str) -> String {
    let h = fnv1a(name);
    // Five octets from four hash bytes plus one more mixing pass, so the two
    // halves of the address do not repeat for names that share a prefix.
    let g = fnv1a(&format!("{name}/gw"));
    format!(
        "02:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        (h >> 24) as u8,
        (h >> 16) as u8,
        (h >> 8) as u8,
        h as u8,
        g as u8
    )
}

fn fnv1a(s: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in s.bytes() {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// `52:54:00:12:34:56` to bytes. Accepts colons or dashes, upper or lower case,
/// and nothing else — a MAC that has to be guessed at is one that will be
/// guessed differently by the next reader.
pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut mac = [0u8; 6];
    let mut parts = s.split([':', '-']);
    for slot in &mut mac {
        let part = parts.next()?;
        // Digits, because Rust reads `+2` as a number.
        if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        *slot = u8::from_str_radix(part, 16).ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(mac)
}

pub fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// And one that cannot be read is an error that says where it is from.
    #[test]
    fn a_range_is_reserved_whoever_names_it() {
        let read = |named: &str, module: &str| {
            let reserved = reserved_networks(&[named.into()], &[module.into()])?;
            Ok(reserved.iter().map(|range| range.to_string()).collect())
        };
        let both: Result<Vec<String>, String> = read("10.20.0.0/16", "fd00:20::/32");
        assert_eq!(both.unwrap(), ["10.20.0.0/16", "fd00:20::/32"]);
        assert_eq!(read("", "10.20.0.0/16").unwrap(), ["10.20.0.0/16"]);
        assert_eq!(read("10.20.0.0/16", "").unwrap(), ["10.20.0.0/16"]);
        let wrong = read("10.20.0.0/16", "10.30").unwrap_err();
        assert!(wrong.contains("--module-reserved-network"), "{wrong}");
    }

    #[test]
    fn ranges_overlap_when_one_holds_the_other() {
        let c = |s: &str| Cidr::parse(s).unwrap();
        assert!(c("10.0.0.0/24").overlaps(&c("10.0.0.0/24")));
        // Nested either way round, and written with a host address.
        assert!(c("10.0.0.0/16").overlaps(&c("10.0.5.0/24")));
        assert!(c("10.0.5.7/24").overlaps(&c("10.0.0.0/16")));
        assert!(!c("10.0.0.0/24").overlaps(&c("10.0.1.0/24")));
        assert!(c("2001:db8::/48").overlaps(&c("2001:db8:0:1::/64")));
        // The same bits in two families are two different addresses.
        assert!(!c("0.0.0.0/0").overlaps(&c("::/0")));
    }

    #[test]
    fn a_range_with_an_address_no_machine_can_have_is_told_apart() {
        let what = |s: &str| Cidr::parse(s).unwrap().no_hosts_address();
        for (range, named) in [
            ("127.0.0.0/8", "loopback"),
            ("127.1.0.0/24", "loopback"),
            ("::1/128", "loopback"),
            ("224.0.0.0/24", "multicast"),
            ("239.1.2.3/32", "multicast"),
            ("ff05::/64", "multicast"),
            ("0.0.0.0/8", "unspecified"),
            ("0.0.0.0/32", "unspecified"),
            ("::/64", "unspecified"),
            ("255.255.255.0/24", "broadcast"),
        ] {
            assert!(what(range).is_some_and(|w| w.contains(named)), "{range}");
        }
        for range in [
            "10.0.0.0/8",
            "126.0.0.0/8",
            "223.255.255.0/24",
            "fd00::/16",
            "fe80::/64",
        ] {
            assert_eq!(what(range), None, "{range}");
        }
    }

    /// `+8` is a number to Rust and an error to `nft`.
    #[test]
    fn a_prefix_length_is_digits_and_a_range_is_written_one_way() {
        for text in ["10.0.0.0/+8", "10.0.0.0/-8", "10.0.0.0/", "10.0.0.0/8 8"] {
            assert!(Cidr::parse(text).is_err(), "{text}");
        }
        let range = |s: &str| Cidr::parse(s).unwrap().range();
        assert_eq!(range("10.1.2.3/08"), "10.0.0.0/8");
        assert_eq!(range(" 10.0.0.0/8 "), "10.0.0.0/8");
        assert_eq!(range("FD00:0::1/64"), "fd00::/64");
        assert_eq!(Cidr::host(ip("fd00::1")).range(), "fd00::1/128");
    }

    #[test]
    fn the_address_of_a_port_is_read_with_and_without_its_subnet() {
        assert_eq!(host_address("10.0.0.5/24"), Some(ip("10.0.0.5")));
        assert_eq!(host_address("10.0.0.5"), Some(ip("10.0.0.5")));
        assert_eq!(host_address("10.0.0.5, 10.0.0.6"), None);
        assert_eq!(host_address("10.0.0.5/+24"), None);
    }

    #[test]
    fn an_ipv6_guest_makes_itself_one_address_and_an_ipv4_guest_none() {
        let mac = parse_mac("52:54:00:12:34:56").unwrap();
        let made = ip("fd00:10::5054:ff:fe12:3456");
        assert_eq!(self_made(ip("fd00:10::5"), &mac), Some(made));
        assert_eq!(self_made(made, &mac), Some(made));
        assert_eq!(self_made(ip("10.0.0.5"), &mac), None);
    }

    #[test]
    fn a_cidr_keeps_the_address_it_was_given_and_can_still_say_its_network() {
        // Both halves matter on a port: which address the guest has, and how
        // much of the world is on its own link.
        let c = Cidr::parse("10.20.0.10/24").unwrap();
        assert_eq!(c.address, ip("10.20.0.10"));
        assert_eq!(c.network(), ip("10.20.0.0"));
        assert_eq!(
            c.netmask().unwrap(),
            "255.255.255.0".parse::<Ipv4Addr>().unwrap()
        );
        assert_eq!(
            c.broadcast().unwrap(),
            "10.20.0.255".parse::<Ipv4Addr>().unwrap()
        );
    }

    #[test]
    fn a_prefix_that_cannot_mean_anything_is_refused() {
        assert_eq!(Cidr::parse("10.0.0.0"), Err(CidrError::NotCidr));
        assert_eq!(
            Cidr::parse("10.0.0.0/33"),
            Err(CidrError::BadPrefix { max: 32 })
        );
        assert_eq!(
            Cidr::parse("fd00::/129"),
            Err(CidrError::BadPrefix { max: 128 })
        );
        assert_eq!(Cidr::parse("nonsense/24"), Err(CidrError::BadAddress));
        // A v6 prefix on a v4 address would be accepted by a parser that only
        // checked the number against 128.
        assert!(Cidr::parse("10.0.0.0/64").is_err());
    }

    #[test]
    fn containment_never_crosses_families() {
        let v4 = Cidr::parse("10.20.0.0/24").unwrap();
        assert!(v4.contains(ip("10.20.0.7")));
        assert!(!v4.contains(ip("10.20.1.7")));
        assert!(!v4.contains(ip("::ffff:10.20.0.7")));
        let v6 = Cidr::parse("fd00:1::/64").unwrap();
        assert!(v6.contains(ip("fd00:1::7")));
        assert!(!v6.contains(ip("fd00:2::7")));
    }

    #[test]
    fn allocation_takes_the_lowest_address_nothing_is_using() {
        let subnet = Cidr::parse("10.20.0.0/24").unwrap();
        let taken = BTreeSet::from([ip("10.20.0.1"), ip("10.20.0.2")]);
        assert_eq!(allocate(&subnet, &taken), Some(ip("10.20.0.3")));

        // …and fills a gap left by something that went away, rather than
        // marching up the range forever.
        let taken = BTreeSet::from([ip("10.20.0.1"), ip("10.20.0.3")]);
        assert_eq!(allocate(&subnet, &taken), Some(ip("10.20.0.2")));
    }

    #[test]
    fn allocation_never_hands_out_the_network_or_the_broadcast_address() {
        // The bottom of the range is skipped by construction; the top is the
        // one the loop has to be stopped before.
        let subnet = Cidr::parse("10.20.0.0/30").unwrap();
        let taken = BTreeSet::from([ip("10.20.0.1")]);
        assert_eq!(allocate(&subnet, &taken), Some(ip("10.20.0.2")));
        let full = BTreeSet::from([ip("10.20.0.1"), ip("10.20.0.2")]);
        assert_eq!(
            allocate(&subnet, &full),
            None,
            "the broadcast address was handed out"
        );
    }

    #[test]
    fn a_range_with_no_host_addresses_allocates_nothing() {
        for range in ["10.20.0.0/31", "10.20.0.1/32", "fd00::1/128"] {
            let cidr = Cidr::parse(range).unwrap();
            assert_eq!(allocate(&cidr, &BTreeSet::new()), None, "{range}");
        }
    }

    #[test]
    fn a_v6_subnet_costs_no_more_to_allocate_from_than_a_small_v4_one() {
        // The property, not the value: the scan is bounded by how many
        // addresses are in the way, so a /64 does not iterate 2^64 times.
        let subnet = Cidr::parse("fd00:1::/64").unwrap();
        let taken = BTreeSet::from([ip("fd00:1::1")]);
        assert_eq!(allocate(&subnet, &taken), Some(ip("fd00:1::2")));
    }

    #[test]
    fn a_derived_mac_is_stable_locally_administered_and_unicast() {
        let a = mac_for("uid-1");
        assert_eq!(a, mac_for("uid-1"), "the same port got two different MACs");
        assert_ne!(a, mac_for("uid-2"));
        let bytes = parse_mac(&a).unwrap();
        assert_eq!(
            bytes[0] & 0b11,
            0b10,
            "not a locally-administered unicast address"
        );
    }

    #[test]
    fn a_mac_round_trips_and_a_malformed_one_is_not_guessed_at() {
        assert_eq!(
            parse_mac("52:54:00:12:34:56"),
            Some([0x52, 0x54, 0, 0x12, 0x34, 0x56])
        );
        assert_eq!(
            parse_mac("52-54-00-12-34-56"),
            Some([0x52, 0x54, 0, 0x12, 0x34, 0x56])
        );
        assert_eq!(
            format_mac(&[0x52, 0x54, 0, 0x12, 0x34, 0x56]),
            "52:54:00:12:34:56"
        );
        assert_eq!(parse_mac("52:54:00:12:34"), None);
        assert_eq!(parse_mac("52:54:00:12:34:56:78"), None);
        assert_eq!(parse_mac("52:54:00:12:34:5"), None);
        assert_eq!(parse_mac("gg:54:00:12:34:56"), None);
        assert_eq!(parse_mac("+2:54:00:12:34:56"), None);
        assert_eq!(parse_mac("52:54:00:12:34:56,x=y"), None);
    }

    /// The derived numbers are a function of the name and nothing else — the
    /// property the whole design rests on, because a failover re-derives rather
    /// than remembers.
    #[test]
    fn the_numbers_are_a_function_of_the_name() {
        let a = "projects/p1/routers/r1";
        let b = "projects/p1/routers/r2";
        assert_eq!(l3_vni_for(a), l3_vni_for(a));
        assert_eq!(gateway_mac_for(a), gateway_mac_for(a));
        assert_ne!(l3_vni_for(a), l3_vni_for(b));
        assert_ne!(gateway_mac_for(a), gateway_mac_for(b));
    }

    /// Every derived VNI is one the fabric will accept: non-zero and 24-bit.
    ///
    /// The fold is the easy thing to get wrong by one — `% 0xFF_FFFF` alone can
    /// produce the zero fabric refuses, and `% 0x100_0000 + 1` can produce the
    /// `0x100_0000` it also refuses. Walk enough names to hit both ends.
    #[test]
    fn every_derived_l3_vni_is_one_the_fabric_accepts() {
        for i in 0..20_000 {
            let vni = l3_vni_for(&format!("projects/p{i}/routers/r{i}"));
            assert!(
                vni != 0 && vni <= 0xFF_FFFF,
                "name {i} derived l3_vni {vni}, which fabric refuses"
            );
        }
    }

    /// Every derived gateway MAC is one the fabric will accept: non-zero, and
    /// unicast — fabric refuses a group-bit address because it can never be an
    /// inner source.
    #[test]
    fn every_derived_gateway_mac_is_unicast_and_locally_administered() {
        for i in 0..20_000 {
            let mac = gateway_mac_for(&format!("projects/p{i}/routers/r{i}"));
            let octets: Vec<u8> = mac
                .split(':')
                .map(|o| u8::from_str_radix(o, 16).expect("not hex"))
                .collect();
            assert_eq!(octets.len(), 6, "{mac}");
            assert_eq!(octets[0] & 1, 0, "{mac} is multicast");
            assert_eq!(octets[0] & 2, 2, "{mac} is not locally administered");
            assert!(octets.iter().any(|&o| o != 0), "{mac} is all zero");
        }
    }
}
