//! What the objects nobody can read take: ranges and groups on a node, and a
//! project's quota.
//!
//! [`crate::unread`] has the rule. This is what follows from it for the
//! questions a scheduler and a bill ask: a guest that cannot be read is on its
//! node all the same, and its room is not somebody else's.

use crate::{
    meta::ResourceName,
    network::Cidr,
    reconcile::{Footprint, Range},
    resources::{Instance, Node, Port, Quota, Subnet},
    unread::{Told, Unread},
};

/// A collection as it was read: the objects, and the ones nobody could read.
#[derive(Debug)]
pub struct Read<'a, T> {
    pub objects: &'a [T],
    pub unread: &'a [Unread],
}

impl<T> Clone for Read<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Read<'_, T> {}

/// Which ranges a port brings, however much of it can be read.
struct Segments<'a> {
    ports: Read<'a, Port>,
    subnets: Read<'a, Subnet>,
}

impl Segments<'_> {
    /// The object that keeps this port's range from being known for sure.
    fn unread(&self, port: &str) -> Option<String> {
        if let Some(unread) = self.ports.unread.iter().find(|p| p.name == port) {
            return Some(unread.name.clone());
        }
        let port = self
            .ports
            .objects
            .iter()
            .find(|p| p.meta.name.to_string() == port)?;
        self.subnets
            .unread
            .iter()
            .find(|s| s.name == port.spec.subnet)
            .map(|s| s.name.clone())
    }

    fn ranges(&self, port: &str) -> Vec<Range> {
        let mut readable = self.ports.objects.iter();
        if let Some(port) = readable.find(|p| p.meta.name.to_string() == port) {
            return self.range_of(&port.spec.subnet);
        }
        let Some(port) = self.ports.unread.iter().find(|p| p.name == port) else {
            return Vec::new();
        };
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
        let readable = self.subnets.objects.iter().map(|s| s.meta.name.to_string());
        readable
            .chain(self.subnets.unread.iter().map(|s| s.name.clone()))
            .filter(|subnet| unread.is_beside(subnet))
            .flat_map(|subnet| self.range_of(&subnet))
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
        let mut readable = self.subnets.objects.iter();
        if let Some(found) = readable.find(|s| s.meta.name.to_string() == subnet) {
            return range(&found.spec.cidr).into_iter().collect();
        }
        let Some(unread) = self.subnets.unread.iter().find(|s| s.name == subnet) else {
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

impl Unread {
    /// The nodes this guest is on or given to. Every one, when it does not say.
    pub fn may_be_on(&self, nodes: &[Node]) -> Vec<String> {
        let told = ["spec/node", "status/node"].map(|path| self.text(path));
        if told.iter().any(Told::is_unknown) {
            return nodes.iter().map(|n| n.meta.name.id().to_string()).collect();
        }
        let mut on: Vec<String> = told
            .into_iter()
            .filter_map(|node| match node {
                Told::Is(node) => Some(node.to_string()),
                _ => None,
            })
            .collect();
        on.dedup();
        on
    }
}

impl Footprint {
    /// The same with the objects nobody can read, as far as each says what it
    /// takes.
    ///
    /// An error, and it names the object, when it is this guest's own port or
    /// subnet that cannot be read: what it brings is then not known, and it
    /// waits. Anything else counts for the nodes it may be on.
    pub fn beside_unread(
        instance: &Instance,
        guests: Read<'_, Instance>,
        ports: Read<'_, Port>,
        subnets: Read<'_, Subnet>,
        nodes: &[Node],
    ) -> Result<Self, String> {
        let segments = Segments { ports, subnets };
        if let Some(unread) = instance.spec.ports.iter().find_map(|p| segments.unread(p)) {
            return Err(unread);
        }
        let mut found = Self::of(instance, guests.objects, ports.objects, subnets.objects);
        for other in guests
            .objects
            .iter()
            .filter(|other| other.meta.name != instance.meta.name && !other.meta.is_deleting())
        {
            let on = [other.spec.node.as_deref(), other.status.node.as_deref()];
            let unread = other
                .spec
                .ports
                .iter()
                .filter(|port| segments.unread(port).is_some());
            for range in unread.flat_map(|port| segments.ranges(port)) {
                let on = on.into_iter().flatten().filter(|n| !n.is_empty());
                found
                    .held
                    .extend(on.map(|n| (n.to_string(), range.clone())));
            }
        }
        for guest in guests.unread {
            let on = guest.may_be_on(nodes);
            for range in segments.of_unread_guest(guest) {
                found
                    .held
                    .extend(on.iter().map(|n| (n.clone(), range.clone())));
            }
        }
        Ok(found)
    }
}

/// Which `(group, node)` pairs guests nobody can read may stand for, beside
/// `instance`, which is in `mine`.
///
/// `field` is the group's place in the document. A guest that does not say its
/// group is taken for one of its own project's.
pub fn groups_of_unread(
    unread: &[Unread],
    field: &str,
    instance: &Instance,
    mine: Option<&str>,
    nodes: &[Node],
) -> Vec<(String, String)> {
    let Some(mine) = mine else {
        return Vec::new();
    };
    let beside = instance.meta.name.to_string();
    unread
        .iter()
        .filter(|guest| match guest.text(field) {
            // A group is a project's: another one may use the same word.
            Told::Is(group) => group == mine && guest.is_beside(&beside),
            Told::Nothing => false,
            Told::Unknown => guest.is_beside(&beside),
        })
        .flat_map(|guest| guest.may_be_on(nodes))
        .map(|node| (mine.to_string(), node))
        .collect()
}

/// What the objects nobody can read add to a project's count, and whether one of
/// them does not say all of it.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnreadHoldings<'a> {
    pub instances: &'a [Unread],
    pub volumes: &'a [Unread],
    pub floating_ips: &'a [Unread],
    pub load_balancers: &'a [Unread],
    pub snapshots: &'a [Unread],
    pub backups: &'a [Unread],
}

impl<'a> UnreadHoldings<'a> {
    /// `used` with these counted in. Where one does not say how much it is, the
    /// figure is at least what it last was: `before`.
    pub fn counted_in(&self, project: &ResourceName, used: &Quota, before: &Quota) -> Quota {
        let project = project.to_string();
        let of = |unread: &'a [Unread]| -> Vec<&'a Unread> {
            unread.iter().filter(|u| u.is_under(&project)).collect()
        };
        // The sum, or `None` as soon as one does not say.
        let sum = |unread: &[&Unread], field: &str| -> Option<u64> {
            unread
                .iter()
                .try_fold(0u64, |sum, u| match u.number(field) {
                    Told::Is(n) => Some(sum.saturating_add(n)),
                    Told::Nothing => Some(sum),
                    Told::Unknown => None,
                })
        };
        let add = |used: u64, before: u64, more: Option<u64>| match more {
            Some(more) => used.saturating_add(more),
            None => used.max(before),
        };
        let add32 = |used: u32, before: u32, more: Option<u64>| {
            add(used.into(), before.into(), more).min(u32::MAX.into()) as u32
        };
        let count = |used: u32, unread: &[&Unread]| used.saturating_add(unread.len() as u32);
        let guests = of(self.instances);
        let volumes = of(self.volumes);
        let snapshots = of(self.snapshots);
        let backups = of(self.backups);
        let devices =
            guests
                .iter()
                .try_fold(0u64, |sum, guest| match guest.texts("spec/devices") {
                    Told::Is(devices) => Some(sum + devices.len() as u64),
                    Told::Nothing => Some(sum),
                    Told::Unknown => None,
                });
        let disks = sum(&guests, "spec/root_disk_gib")
            .zip(sum(&volumes, "spec/size_gib"))
            .map(|(roots, volumes)| roots.saturating_add(volumes));
        Quota {
            instances: count(used.instances, &guests),
            vcpus: add32(used.vcpus, before.vcpus, sum(&guests, "spec/vcpus")),
            memory_mib: add(
                used.memory_mib,
                before.memory_mib,
                sum(&guests, "spec/memory_mib"),
            ),
            volumes: count(used.volumes, &volumes),
            volume_gib: add(used.volume_gib, before.volume_gib, disks),
            floating_ips: count(used.floating_ips, &of(self.floating_ips)),
            load_balancers: count(used.load_balancers, &of(self.load_balancers)),
            devices: add32(used.devices, before.devices, devices),
            snapshots: count(used.snapshots, &snapshots),
            snapshot_gib: add(
                used.snapshot_gib,
                before.snapshot_gib,
                sum(&snapshots, "status/size_gib"),
            ),
            backups: count(used.backups, &backups),
            backup_gib: add(
                used.backup_gib,
                before.backup_gib,
                sum(&backups, "status/size_gib"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{
        meta::{Meta, Placement},
        reconcile::LOCAL_NETWORK_DATAPATH,
        resources::{InstanceSpec, NodeSpec, NodeStatus, PortSpec, SubnetSpec},
    };

    const GUEST: &str = "projects/p1/instances/new";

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
        let spec = InstanceSpec {
            ports: vec!["projects/p1/ports/mine".into()],
            ..Default::default()
        };
        Instance::new(meta(GUEST), spec, Default::default())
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
        let found = Footprint::beside_unread(
            &guest(),
            Read {
                objects: &[],
                unread: guests,
            },
            Read {
                objects: &objects,
                unread: ports,
            },
            Read {
                objects: &readable,
                unread: subnets,
            },
            &nodes,
        )?;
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

    #[test]
    fn a_group_an_unreadable_guest_may_be_in_stays_occupied() {
        let nodes = [node("a"), node("b")];
        let field = "spec/placement_policy/anti_affinity_group";
        let occupied = |name: &str, spec: Value| {
            let document = json!({ "spec": spec, "status": { "node": null } });
            let unread = [Unread::document(name, document)];
            let found = groups_of_unread(&unread, field, &guest(), Some("db"), &nodes);
            found.into_iter().map(|(_, n)| n).collect::<String>()
        };
        let group =
            |g: &str| json!({ "node": "a", "placement_policy": { "anti_affinity_group": g } });
        let (mine, theirs) = ("projects/p1/instances/x", "projects/p2/instances/x");
        assert_eq!(occupied(mine, group("db")), "a");
        assert_eq!(occupied(mine, group("web")), "");
        assert_eq!(occupied(mine, json!({ "node": "b" })), "b");
        assert_eq!(occupied(theirs, json!({ "node": "b" })), "");
    }

    #[test]
    fn a_project_is_charged_for_what_cannot_be_read() {
        let project = ResourceName::parse("projects/p1").unwrap();
        let guest = |spec: Value| {
            [
                Unread::document("projects/p1/instances/x", json!({ "spec": spec })),
                Unread::named("projects/p2/instances/x"),
            ]
        };
        let used = Quota {
            instances: 1,
            vcpus: 2,
            memory_mib: 1024,
            ..Default::default()
        };
        let before = Quota {
            instances: 2,
            vcpus: 6,
            memory_mib: 5120,
            ..Default::default()
        };
        let counted = |guests: &[Unread]| {
            let unread = UnreadHoldings {
                instances: guests,
                ..Default::default()
            };
            let q = unread.counted_in(&project, &used, &before);
            (q.instances, q.vcpus, q.memory_mib)
        };
        let whole = guest(json!({
            "vcpus": 4, "memory_mib": 4096, "root_disk_gib": 1, "devices": [],
        }));
        assert_eq!(counted(&whole), (2, 6, 5120));
        // One that does not say leaves the last figure standing.
        assert_eq!(counted(&guest(json!({ "vcpus": 8 }))), (2, 10, 5120));
    }
}
