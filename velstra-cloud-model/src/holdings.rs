//! What the objects nobody can read take: groups on a node, and a project's quota.
//! Their ranges are in [`crate::segments`].
//!
//! [`crate::unread`] has the rule. This is what follows from it for the
//! questions a scheduler and a bill ask: a guest that cannot be read is on its
//! node all the same, and its room is not somebody else's.

use crate::{
    meta::ResourceName,
    resources::{Instance, Node, Quota},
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
        resources::NodeSpec,
    };

    const GUEST: &str = "projects/p1/instances/new";

    fn meta(name: &str) -> Meta {
        Meta::new(ResourceName::parse(name).unwrap(), Placement::new("", ""))
    }

    fn node(id: &str) -> Node {
        let name = meta(&format!("nodes/{id}"));
        Node::new(name, NodeSpec::default(), Default::default())
    }

    fn guest() -> Instance {
        Instance::new(meta(GUEST), Default::default(), Default::default())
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
