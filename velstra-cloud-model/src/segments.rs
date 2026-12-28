//! Which ranges are on which node, from everything that puts one there.
//!
//! A guest has its ranges on the node that holds it, on the one it was given to,
//! and from the moment a move is asked for on the one it is going to. This is the
//! one reading of that, for the scheduler, for a move, for an evacuation and for
//! the API that explains them.
//!
//! What nobody can read counts as well, as far as it says what it takes. See
//! [`crate::unread`].

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    holdings::Read,
    migration::Migration,
    network::Cidr,
    reconcile::{Footprint, Range},
    resources::{Instance, Network, Node, Port, Subnet},
    room::arriving,
    unread::{Told, Unread},
};

/// What the ranges of a cell are read from.
///
/// The migrations have to be read before the guests. The other way round, a guest
/// that arrives in between is neither on its way nor there.
#[derive(Clone, Copy)]
pub struct Cell<'a> {
    pub migrations: Read<'a, Migration>,
    pub guests: Read<'a, Instance>,
    pub ports: Read<'a, Port>,
    pub subnets: Read<'a, Subnet>,
    pub networks: Read<'a, Network>,
    pub nodes: &'a [Node],
}

/// One guest's range on one node.
struct Held {
    guest: String,
    node: String,
    range: Range,
}

/// The ranges of every guest, and the nodes each is on.
pub struct Segments<'a> {
    wiring: Wiring<'a>,
    held: Vec<Held>,
}

impl<'a> Segments<'a> {
    pub fn of(cell: &Cell<'a>) -> Self {
        let wiring = Wiring::of(cell);
        let arriving = arriving(cell.nodes, cell.migrations);
        let known = cell
            .guests
            .objects
            .iter()
            // A guest being deleted is on its way off the node, and its segment
            // with it. A stopped one still counts: its ports keep their taps and
            // its segment its bridge, and it may start again.
            .filter(|guest| !guest.meta.is_deleting())
            .map(|guest| {
                let on = [&guest.spec.node, &guest.status.node];
                let on: Vec<String> = on.into_iter().flatten().cloned().collect();
                let ports = guest.spec.ports.iter();
                let ranges: Vec<Range> = ports.flat_map(|port| wiring.ranges(port)).collect();
                (guest.meta.name.to_string(), on, ranges)
            });
        let unread = cell.guests.unread.iter().map(|guest| {
            let on = guest.may_be_on(cell.nodes);
            (guest.name.clone(), on, wiring.of_unread_guest(guest))
        });
        let mut held = Vec::new();
        for (guest, on, ranges) in known.chain(unread) {
            let coming = arriving.get(&guest).into_iter().flatten().cloned();
            let on: BTreeSet<String> = on.into_iter().chain(coming).collect();
            for node in on.iter().filter(|node| !node.is_empty()) {
                held.extend(ranges.iter().map(|range| Held {
                    guest: guest.clone(),
                    node: node.clone(),
                    range: range.clone(),
                }));
            }
        }
        Self { wiring, held }
    }

    /// What this guest brings to a node, beside what is on each already.
    ///
    /// An error, and it names the object, when it is this guest's own port, subnet
    /// or network that cannot be read: what it brings is then not known, and it
    /// waits.
    pub fn footprint_of(&self, guest: &Instance) -> Result<Footprint, String> {
        let wiring = &self.wiring;
        if let Some(unread) = guest.spec.ports.iter().find_map(|p| wiring.unread(p)) {
            return Err(unread);
        }
        let own = guest.spec.ports.iter();
        let mut own_ports = own.clone().filter_map(|port| wiring.ports.get(port));
        let name = guest.meta.name.to_string();
        let others = self.held.iter().filter(|held| held.guest != name);
        Ok(Footprint {
            wants: own.flat_map(|port| wiring.ranges(port)).collect(),
            held: others.map(|h| (h.node.clone(), h.range.clone())).collect(),
            has_rules: own_ports.any(|port| !port.spec.security_groups.is_empty()),
            tied: Vec::new(),
        })
    }
}

/// Which ranges a port brings, however much of it can be read.
struct Wiring<'a> {
    ports: BTreeMap<String, &'a Port>,
    unread_ports: &'a [Unread],
    subnets: BTreeMap<String, &'a Subnet>,
    unread_subnets: &'a [Unread],
    /// The networks that are a bridge of the machine itself. No node sets up a
    /// segment for one, so their ranges are in nobody's way.
    bridged: BTreeSet<String>,
    /// The networks that do not even say that.
    unread_networks: BTreeSet<&'a str>,
}

impl<'a> Wiring<'a> {
    fn of(cell: &Cell<'a>) -> Self {
        let networks = cell.networks;
        let known = networks.objects.iter();
        let mut bridged: BTreeSet<String> = known
            .filter(|network| !network.spec.host_bridge.is_empty())
            .map(|network| network.meta.name.to_string())
            .collect();
        let mut unread_networks = BTreeSet::new();
        for network in networks.unread {
            match network.text("spec/host_bridge") {
                Told::Is(bridge) if !bridge.is_empty() => {
                    bridged.insert(network.name.clone());
                }
                Told::Is(_) | Told::Nothing => {}
                Told::Unknown => {
                    unread_networks.insert(network.name.as_str());
                }
            }
        }
        let ports = cell.ports.objects.iter();
        let subnets = cell.subnets.objects.iter();
        Self {
            ports: ports.map(|p| (p.meta.name.to_string(), p)).collect(),
            unread_ports: cell.ports.unread,
            subnets: subnets.map(|s| (s.meta.name.to_string(), s)).collect(),
            unread_subnets: cell.subnets.unread,
            bridged,
            unread_networks,
        }
    }

    /// The object that keeps this port's range from being known for sure.
    fn unread(&self, port: &str) -> Option<String> {
        if let Some(unread) = self.unread_ports.iter().find(|p| p.name == port) {
            return Some(unread.name.clone());
        }
        let port = &self.ports.get(port)?.spec;
        if self.unread_networks.contains(port.network.as_str()) {
            return Some(port.network.clone());
        }
        if self.bridged.contains(&port.network) {
            return None;
        }
        let subnet = self.unread_subnets.iter().find(|s| s.name == port.subnet)?;
        Some(subnet.name.clone())
    }

    fn ranges(&self, port: &str) -> Vec<Range> {
        if let Some(port) = self.ports.get(port) {
            return match self.bridged.contains(&port.spec.network) {
                true => Vec::new(),
                false => self.range_of(&port.spec.subnet),
            };
        }
        let Some(port) = self.unread_ports.iter().find(|p| p.name == port) else {
            return Vec::new();
        };
        if matches!(port.text("spec/network"), Told::Is(n) if self.bridged.contains(n)) {
            return Vec::new();
        }
        match port.text("spec/subnet") {
            Told::Is(subnet) => self.range_of(subnet),
            Told::Nothing => Vec::new(),
            Told::Unknown => self.any_beside(port),
        }
    }

    fn of_unread_guest(&self, guest: &Unread) -> Vec<Range> {
        match guest.texts("spec/ports") {
            Told::Is(ports) => ports.iter().flat_map(|port| self.ranges(port)).collect(),
            Told::Nothing => Vec::new(),
            Told::Unknown => self.any_beside(guest),
        }
    }

    /// Every subnet of its project: it may be on any of them.
    fn any_beside(&self, unread: &Unread) -> Vec<Range> {
        let named = self.unread_subnets.iter().map(|s| &s.name);
        named
            .chain(self.subnets.keys())
            .filter(|subnet| unread.is_beside(subnet))
            .flat_map(|subnet| self.range_of(subnet))
            .collect()
    }

    /// One range, or everything when the subnet does not say.
    fn range_of(&self, subnet: &str) -> Vec<Range> {
        let range = |cidr: &str| {
            Cidr::parse(cidr).ok().map(|cidr| Range {
                subnet: subnet.to_string(),
                cidr,
            })
        };
        if let Some(found) = self.subnets.get(subnet) {
            return range(&found.spec.cidr).into_iter().collect();
        }
        let Some(unread) = self.unread_subnets.iter().find(|s| s.name == subnet) else {
            return Vec::new();
        };
        match unread.text("spec/cidr") {
            Told::Is(cidr) => range(cidr).into_iter().collect(),
            _ => ["0.0.0.0/0", "::/0"]
                .into_iter()
                .filter_map(range)
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        meta::{Meta, Placement, ResourceName},
        migration::MigrationSpec,
        reconcile::LOCAL_NETWORK_DATAPATH,
        resources::{InstanceSpec, NetworkSpec, NodeSpec, NodeStatus, PortSpec, SubnetSpec},
    };

    const GUEST: &str = "projects/p1/instances/new";
    const OTHER: &str = "projects/p2/instances/x";

    impl Cell<'_> {
        fn empty() -> Self {
            Cell {
                migrations: read(&[]),
                guests: read(&[]),
                ports: read(&[]),
                subnets: read(&[]),
                networks: read(&[]),
                nodes: &[],
            }
        }
    }

    fn read<T>(objects: &[T]) -> Read<'_, T> {
        Read {
            objects,
            unread: &[],
        }
    }

    fn meta(name: &str) -> Meta {
        Meta::new(ResourceName::parse(name).unwrap(), Placement::new("", ""))
    }

    fn node(id: &str) -> Node {
        let status = NodeStatus {
            datapath: LOCAL_NETWORK_DATAPATH.into(),
            ..Default::default()
        };
        Node::new(meta(&format!("nodes/{id}")), NodeSpec::default(), status)
    }

    fn guest() -> Instance {
        guest_with(GUEST, "projects/p1/ports/mine", None)
    }

    fn guest_with(name: &str, port: &str, on: Option<&str>) -> Instance {
        let spec = InstanceSpec {
            ports: vec![port.into()],
            node: on.map(String::from),
            ..Default::default()
        };
        Instance::new(meta(name), spec, Default::default())
    }

    fn port(name: &str, subnet: &str) -> Port {
        let spec = PortSpec {
            subnet: subnet.into(),
            ..Default::default()
        };
        Port::new(meta(name), spec, Default::default())
    }

    fn subnet(name: &str, cidr: &str) -> Subnet {
        let spec = SubnetSpec {
            cidr: cidr.into(),
            ..Default::default()
        };
        Subnet::new(meta(name), spec, Default::default())
    }

    /// The nodes the new guest cannot go to.
    fn clashes(guests: &[Unread], ports: &[Unread], subnets: &[Unread]) -> Result<String, String> {
        let nodes = [node("a"), node("b")];
        let readable = [
            subnet("projects/p1/subnets/mine", "10.0.0.0/24"),
            subnet("projects/p2/subnets/same", "10.0.0.0/24"),
            subnet("projects/p2/subnets/other", "10.9.0.0/24"),
        ];
        let objects = [
            port("projects/p1/ports/mine", "projects/p1/subnets/mine"),
            port("projects/p2/ports/same", "projects/p2/subnets/same"),
            port("projects/p2/ports/other", "projects/p2/subnets/other"),
        ];
        let readable: Vec<Subnet> = readable
            .into_iter()
            .filter(|s| !subnets.iter().any(|u| u.name == s.meta.name.to_string()))
            .collect();
        let objects: Vec<Port> = objects
            .into_iter()
            .filter(|p| !ports.iter().any(|u| u.name == p.meta.name.to_string()))
            .collect();
        let cell = Cell {
            guests: Read {
                objects: &[],
                unread: guests,
            },
            ports: Read {
                objects: &objects,
                unread: ports,
            },
            subnets: Read {
                objects: &readable,
                unread: subnets,
            },
            nodes: &nodes,
            ..Cell::empty()
        };
        let found = Segments::of(&cell).footprint_of(&guest())?;
        let refused = nodes.iter().filter(|n| found.clash_on(n).is_some());
        Ok(refused.map(|n| n.meta.name.id()).collect())
    }

    fn other(spec: Value, on: Value) -> Vec<Unread> {
        let document = json!({ "spec": spec, "status": { "node": on } });
        vec![Unread::document("projects/p2/instances/x", document)]
    }

    #[test]
    fn the_range_of_an_unreadable_guest_stays_taken_on_its_node_only() {
        let same = json!({ "node": "a", "ports": ["projects/p2/ports/same"] });
        assert_eq!(
            clashes(&other(same.clone(), json!("a")), &[], &[]).unwrap(),
            "a"
        );
        let far = json!({ "node": "a", "ports": ["projects/p2/ports/other"] });
        assert_eq!(clashes(&other(far, json!("a")), &[], &[]).unwrap(), "");
        // Not saying where it is, it may be on any; not saying its ports, on any
        // of its project's subnets.
        let nowhere = json!({ "ports": ["projects/p2/ports/same"] });
        assert_eq!(
            clashes(&other(nowhere, json!(null)), &[], &[]).unwrap(),
            "ab"
        );
        let any = json!({ "node": "b" });
        assert_eq!(clashes(&other(any, json!("b")), &[], &[]).unwrap(), "b");
    }

    #[test]
    fn a_guest_waits_only_for_its_own_port_and_subnet() {
        let mine = |kind: &str| [Unread::named(format!("projects/p1/{kind}/mine"))];
        assert_eq!(
            clashes(&[], &mine("ports"), &[]).unwrap_err(),
            "projects/p1/ports/mine"
        );
        assert_eq!(
            clashes(&[], &[], &mine("subnets")).unwrap_err(),
            "projects/p1/subnets/mine"
        );
        let theirs = [Unread::named("projects/p2/ports/same")];
        assert_eq!(clashes(&[], &theirs, &[]).unwrap(), "");
        let on_a = json!({ "node": "a", "ports": ["projects/p2/ports/same"] });
        let on_a = other(on_a, json!("a"));
        assert_eq!(clashes(&on_a, &theirs, &[]).unwrap(), "a");
        let range = [Unread::named("projects/p2/subnets/same")];
        assert_eq!(clashes(&on_a, &[], &range).unwrap(), "a");
    }

    /// Two projects on one range: the guest of one is asked about, and the other's
    /// is on node `a`.
    struct Pair {
        ports: Vec<Port>,
        subnets: Vec<Subnet>,
        networks: Vec<Network>,
        other: Instance,
    }

    impl Pair {
        fn new() -> Self {
            let port = |project: &str| {
                let mut port = port(
                    &format!("projects/{project}/ports/mine"),
                    &format!("projects/{project}/subnets/s"),
                );
                port.spec.network = format!("projects/{project}/networks/n");
                port
            };
            let network = |project: &str| {
                let name = format!("projects/{project}/networks/n");
                Network::new(meta(&name), NetworkSpec::default(), Default::default())
            };
            let subnet =
                |project: &str| subnet(&format!("projects/{project}/subnets/s"), "10.0.0.0/24");
            Self {
                ports: ["p1", "p2"].map(port).into(),
                subnets: ["p1", "p2"].map(subnet).into(),
                networks: ["p1", "p2"].map(network).into(),
                other: guest_with(OTHER, "projects/p2/ports/mine", Some("a")),
            }
        }

        fn footprint(&self, migrations: Read<'_, Migration>) -> Footprint {
            let nodes = ["a", "b", "c"].map(node);
            Segments::of(&Cell {
                migrations,
                guests: read(std::slice::from_ref(&self.other)),
                ports: read(&self.ports),
                subnets: read(&self.subnets),
                networks: read(&self.networks),
                nodes: &nodes,
            })
            .footprint_of(&guest())
            .unwrap()
        }

        /// The nodes on which this guest would be in the other one's way.
        fn clashes(&self, migrations: Read<'_, Migration>) -> String {
            let found = self.footprint(migrations);
            let nodes = ["a", "b", "c"].map(node);
            let refused = nodes.iter().filter(|n| found.clash_on(n).is_some());
            refused.map(|n| n.meta.name.id()).collect()
        }
    }

    fn moving(guest: &str, to: &str) -> Migration {
        let spec = MigrationSpec {
            instance: guest.into(),
            from_node: "a".into(),
            to_node: to.into(),
            ..Default::default()
        };
        Migration::new(meta("migrations/m"), spec, Default::default())
    }

    /// From the moment a move is asked for its guest's range is on both nodes, and
    /// when it is over only where the guest is.
    #[test]
    fn a_guest_on_its_way_has_its_range_where_it_is_going() {
        let pair = Pair::new();
        assert_eq!(pair.clashes(read(&[])), "a");
        assert_eq!(pair.clashes(read(&[moving(OTHER, "b")])), "ab");
        assert_eq!(pair.clashes(read(&[moving(GUEST, "b")])), "a", "its own");
        let mut over = moving(OTHER, "b");
        over.status.completed_at = Some(crate::meta::Timestamp(1));
        assert_eq!(pair.clashes(read(&[over])), "a");
    }

    #[test]
    fn a_move_nobody_can_read_counts_as_far_as_it_says() {
        let clashes = |spec: Value| {
            let unread = [Unread::document(
                "migrations/m",
                json!({ "spec": spec, "status": {} }),
            )];
            Pair::new().clashes(Read {
                objects: &[],
                unread: &unread,
            })
        };
        assert_eq!(clashes(json!({ "instance": OTHER, "to_node": "b" })), "ab");
        assert_eq!(clashes(json!({ "instance": OTHER })), "abc");
    }

    /// A guest on the machine's own wire has an address from there. No node makes a
    /// segment for it, on either side.
    #[test]
    fn a_network_that_is_a_bridge_of_the_node_takes_no_range() {
        for project in ["p1", "p2"] {
            let mut pair = Pair::new();
            let name = format!("projects/{project}/networks/n");
            let mut networks = pair.networks.iter_mut();
            let network = networks.find(|n| n.meta.name.to_string() == name);
            network.unwrap().spec.host_bridge = "br0".into();
            assert_eq!(pair.clashes(read(&[])), "", "{project}");
        }
    }

    /// A guest whose network cannot be read waits: whether it brings a range is not
    /// known. Somebody else's counts as one that does.
    #[test]
    fn a_network_nobody_can_read_may_take_a_range() {
        let pair = Pair::new();
        let nodes = [node("a")];
        let found = |document: Value, project: &str| {
            let name = format!("projects/{project}/networks/n");
            let unread = [Unread::document(name.clone(), document)];
            let others = pair.networks.iter();
            let others: Vec<Network> = others
                .filter(|n| n.meta.name.to_string() != name)
                .cloned()
                .collect();
            let cell = Cell {
                guests: read(std::slice::from_ref(&pair.other)),
                ports: read(&pair.ports),
                subnets: read(&pair.subnets),
                networks: Read {
                    objects: &others,
                    unread: &unread,
                },
                nodes: &nodes,
                ..Cell::empty()
            };
            let found = Segments::of(&cell).footprint_of(&guest())?;
            Ok::<bool, String>(found.clash_on(&nodes[0]).is_some())
        };
        let nothing = || json!({ "spec": {} });
        let bridged = || json!({ "spec": { "host_bridge": "br0" } });
        assert_eq!(
            found(nothing(), "p1").unwrap_err(),
            "projects/p1/networks/n"
        );
        assert!(found(nothing(), "p2").unwrap());
        assert!(!found(bridged(), "p1").unwrap());
        assert!(!found(bridged(), "p2").unwrap());
    }
}
