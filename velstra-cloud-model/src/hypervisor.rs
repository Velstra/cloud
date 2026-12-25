//! Which hypervisor a guest runs under, and where that lets it go.
//!
//! Two facts decide it, and both are the running guest's and not its node's: a
//! package that was upgraded an hour ago changed the binary on the disk and
//! nothing about the process that started last week.
//!
//! **The machine type**, for QEMU. The board, its chipset and every default of
//! every device on it, under a name with a version: `pc-i440fx-10.0`. A guest
//! that is moved while it runs needs the same board at the other end. Without a
//! version QEMU gives its own newest, which is another one after an upgrade.
//!
//! **The release**, for Cloud Hypervisor, which has no machine types. Upstream
//! promises that a guest can be received by the two releases after its own, and
//! by no earlier one.

use serde::{Deserialize, Serialize};

use crate::resources::Node;

/// What this node starts guests with.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeHypervisor {
    /// `11.1.2`, `v54.2`: as the program says it.
    #[serde(default)]
    pub version: String,
    /// The machine types it can give a guest. Empty for a hypervisor that has
    /// none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub machine_types: Vec<String>,
    /// Those it still has, and one of its next releases will not. A guest that
    /// has one of them keeps it, and no guest is given one anew.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deprecated_machine_types: Vec<String>,
}

impl NodeHypervisor {
    fn has(&self, machine_type: &str) -> bool {
        let mut all = self
            .machine_types
            .iter()
            .chain(&self.deprecated_machine_types);
        all.any(|one| one == machine_type)
    }
}

/// What a running guest was started with, asked of its own process.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestHypervisor {
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub machine_type: String,
}

/// The hypervisor whose guests have a machine type.
pub const QEMU: &str = "qemu";

const CLOUD_HYPERVISOR: &str = "cloud-hypervisor";

/// The board every guest gets. Only its version is chosen.
const BOARD: &str = "pc-i440fx-";

/// How many releases later a Cloud Hypervisor guest can still be received.
const RELEASES_AHEAD: u32 = 2;

/// Why a running guest cannot be received by a node's hypervisor.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HypervisorMismatch {
    #[error(
        "this guest has not reported which hypervisor it runs under; stop it and start it once, \
         then it can be moved"
    )]
    GuestUnknown,
    #[error("the node does not say which release of its hypervisor it has")]
    NodeUnknown,
    #[error("the guest runs under {guest} and the node has {node}")]
    AnotherKind { guest: String, node: String },
    #[error("QEMU {version} there does not have its machine type {machine_type}")]
    LacksMachineType {
        machine_type: String,
        version: String,
    },
    #[error(
        "it runs under Cloud Hypervisor {guest} and the node has the older {node}; a guest moves \
         to the same release or a later one"
    )]
    Older { guest: String, node: String },
    #[error(
        "it runs under Cloud Hypervisor {guest} and the node has {node}; a guest moves at most \
         {RELEASES_AHEAD} releases ahead"
    )]
    TooFarAhead { guest: String, node: String },
}

/// Whether `to` can receive a guest that runs on `from`.
///
/// Only for a move that carries the guest's memory. One that is stopped here
/// and started there is given what that node has.
pub fn may_receive(
    guest: Option<&GuestHypervisor>,
    from: &Node,
    to: &Node,
) -> Result<(), HypervisorMismatch> {
    if from.status.vmm != to.status.vmm {
        return Err(HypervisorMismatch::AnotherKind {
            guest: from.status.vmm.clone(),
            node: to.status.vmm.clone(),
        });
    }
    let has = to.status.hypervisor.as_ref();
    match from.status.vmm.as_str() {
        QEMU => has_machine_type(guest, has),
        CLOUD_HYPERVISOR => is_close_enough(guest, has),
        _ => Ok(()),
    }
}

fn has_machine_type(
    guest: Option<&GuestHypervisor>,
    has: Option<&NodeHypervisor>,
) -> Result<(), HypervisorMismatch> {
    let machine_type = guest
        .map(|g| g.machine_type.as_str())
        .filter(|t| !t.is_empty())
        .ok_or(HypervisorMismatch::GuestUnknown)?;
    let has = has
        .filter(|h| !h.machine_types.is_empty())
        .ok_or(HypervisorMismatch::NodeUnknown)?;
    if has.has(machine_type) {
        return Ok(());
    }
    Err(HypervisorMismatch::LacksMachineType {
        machine_type: machine_type.to_string(),
        version: has.version.clone(),
    })
}

fn is_close_enough(
    guest: Option<&GuestHypervisor>,
    has: Option<&NodeHypervisor>,
) -> Result<(), HypervisorMismatch> {
    let guest = guest.map(|g| g.version.as_str()).unwrap_or_default();
    let node = has.map(|h| h.version.as_str()).unwrap_or_default();
    let runs = numbers(guest).ok_or(HypervisorMismatch::GuestUnknown)?;
    let receives = numbers(node).ok_or(HypervisorMismatch::NodeUnknown)?;
    let (guest, node) = (guest.to_string(), node.to_string());
    if receives < runs {
        return Err(HypervisorMismatch::Older { guest, node });
    }
    if receives.0 - runs.0 > RELEASES_AHEAD {
        return Err(HypervisorMismatch::TooFarAhead { guest, node });
    }
    Ok(())
}

/// The machine type a guest gets that has none yet: the newest that every QEMU
/// node of the cell has, so that it can be moved to each of them.
///
/// A node that has not said what it has is left out rather than waited for; it
/// receives nobody until it does. `None` when there is no such type, and then
/// the node that starts the guest takes its own newest.
pub fn newest_shared(nodes: &[Node]) -> Option<String> {
    let mut known = nodes
        .iter()
        .filter(|n| n.status.vmm == QEMU)
        .filter_map(|n| n.status.hypervisor.as_ref())
        .map(|h| &h.machine_types)
        .filter(|types| !types.is_empty());
    let first = known.next()?;
    let others: Vec<_> = known.collect();
    let shared: Vec<String> = first
        .iter()
        .filter(|t| others.iter().all(|types| types.contains(t)))
        .cloned()
        .collect();
    newest(&shared)
}

/// The machine type to start a guest with here: the one it was given, or this
/// QEMU's newest where that is not to be had.
pub fn to_start_with(given: Option<&str>, known: &NodeHypervisor) -> Option<String> {
    match given {
        Some(given) if known.has(given) => Some(given.to_string()),
        _ => newest(&known.machine_types),
    }
}

/// Of the versions of the board, the highest. By number: `9.2` is before `10.0`.
pub fn newest(types: &[String]) -> Option<String> {
    types
        .iter()
        .filter_map(|t| Some((board_version(t)?, t)))
        .max()
        .map(|(_, t)| t.clone())
}

/// The version of a machine type a guest can be given, `None` for every other
/// machine QEMU has.
pub fn board_version(machine_type: &str) -> Option<(u32, u32)> {
    let version = machine_type.strip_prefix(BOARD)?;
    let (major, minor) = version.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// The first two numbers of a release: `v54.2`, `54.2.0`, `v54.2-dirty`.
fn numbers(version: &str) -> Option<(u32, u32)> {
    let version = version.trim();
    let mut parts = version
        .strip_prefix('v')
        .unwrap_or(version)
        .split(|c: char| !c.is_ascii_digit());
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        meta::{Meta, Placement, ResourceName},
        resources::{NodeSpec, NodeStatus, Resource},
    };

    fn node(vmm: &str, version: &str, types: &[&str]) -> Node {
        Resource {
            meta: Meta::new(
                ResourceName::parse("nodes/n1").unwrap(),
                Placement::new("eu", "cell-1"),
            ),
            spec: NodeSpec::default(),
            status: NodeStatus {
                vmm: vmm.into(),
                hypervisor: Some(NodeHypervisor {
                    version: version.into(),
                    machine_types: types.iter().map(|t| t.to_string()).collect(),
                    ..Default::default()
                }),
                ..NodeStatus::default()
            },
        }
    }

    fn debian() -> Node {
        node("qemu", "10.0.13", &["pc-i440fx-9.2", "pc-i440fx-10.0"])
    }

    fn nixos() -> Node {
        node(
            "qemu",
            "11.1.2",
            &["pc-i440fx-11.1", "pc-i440fx-9.2", "pc-i440fx-10.0"],
        )
    }

    fn cloud_hypervisor(version: &str) -> Node {
        node("cloud-hypervisor", version, &[])
    }

    fn guest(version: &str, machine_type: &str) -> Option<GuestHypervisor> {
        Some(GuestHypervisor {
            version: version.into(),
            machine_type: machine_type.into(),
        })
    }

    #[test]
    fn a_new_guest_gets_the_newest_machine_type_every_node_has() {
        assert_eq!(
            newest_shared(&[nixos(), debian()]).as_deref(),
            Some("pc-i440fx-10.0")
        );
        assert_eq!(newest_shared(&[nixos()]).as_deref(), Some("pc-i440fx-11.1"));
    }

    #[test]
    fn a_node_with_no_machine_types_does_not_count_for_the_others() {
        let mut silent = nixos();
        silent.status.hypervisor = None;
        let cell = [cloud_hypervisor("v54.2"), silent, nixos()];
        assert_eq!(newest_shared(&cell).as_deref(), Some("pc-i440fx-11.1"));
        assert_eq!(newest_shared(&cell[..2]), None);
    }

    #[test]
    fn nodes_that_share_no_machine_type_give_none() {
        let old = node("qemu", "8.2.0", &["pc-i440fx-8.2"]);
        assert_eq!(newest_shared(&[old, debian()]), None);
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        let types = ["pc-i440fx-9.2", "pc-i440fx-10.0", "pc-i440fx-10.10", "q35"]
            .map(String::from)
            .to_vec();
        assert_eq!(newest(&types).as_deref(), Some("pc-i440fx-10.10"));
        assert_eq!(board_version("pc-q35-10.0"), None);
        assert_eq!(board_version("pc-i440fx-noble"), None);
    }

    #[test]
    fn a_guest_keeps_its_machine_type_where_it_is_to_be_had() {
        let known = nixos().status.hypervisor.unwrap();
        let start = |given| to_start_with(given, &known);
        assert_eq!(
            start(Some("pc-i440fx-9.2")).as_deref(),
            Some("pc-i440fx-9.2")
        );
        assert_eq!(
            start(Some("pc-i440fx-12.0")).as_deref(),
            Some("pc-i440fx-11.1")
        );
        assert_eq!(start(None).as_deref(), Some("pc-i440fx-11.1"));
        assert_eq!(
            to_start_with(Some("pc-i440fx-9.2"), &NodeHypervisor::default()),
            None
        );
    }

    #[test]
    fn a_qemu_guest_moves_to_every_node_with_its_machine_type() {
        let ten = guest("10.0.13", "pc-i440fx-10.0");
        assert_eq!(may_receive(ten.as_ref(), &debian(), &nixos()), Ok(()));
        let back = guest("11.1.2", "pc-i440fx-10.0");
        assert_eq!(may_receive(back.as_ref(), &nixos(), &debian()), Ok(()));

        let newer = guest("11.1.2", "pc-i440fx-11.1");
        let why = may_receive(newer.as_ref(), &nixos(), &debian()).unwrap_err();
        assert_eq!(
            why.to_string(),
            "QEMU 10.0.13 there does not have its machine type pc-i440fx-11.1"
        );
    }

    #[test]
    fn a_guest_that_reported_nothing_has_to_be_restarted_first() {
        let unknown = Err(HypervisorMismatch::GuestUnknown);
        assert_eq!(may_receive(None, &nixos(), &nixos()), unknown);
        assert_eq!(
            may_receive(guest("11.1.2", "").as_ref(), &nixos(), &nixos()),
            unknown
        );
        let v54 = cloud_hypervisor("v54.2");
        assert_eq!(may_receive(None, &v54, &v54), unknown);
    }

    #[test]
    fn a_node_that_reported_nothing_receives_nobody() {
        let mut silent = nixos();
        silent.status.hypervisor = None;
        let running = guest("11.1.2", "pc-i440fx-11.1");
        assert_eq!(
            may_receive(running.as_ref(), &nixos(), &silent),
            Err(HypervisorMismatch::NodeUnknown)
        );
    }

    #[test]
    fn a_deprecated_machine_type_is_kept_and_not_given_out() {
        let old = "pc-i440fx-6.0";
        let mut node = nixos();
        let has = node.status.hypervisor.as_mut().unwrap();
        has.deprecated_machine_types = vec![old.into()];
        assert_eq!(to_start_with(Some(old), has).as_deref(), Some(old));
        assert_ne!(to_start_with(None, has).as_deref(), Some(old));
        assert_eq!(
            may_receive(guest("11.1.2", old).as_ref(), &nixos(), &node),
            Ok(())
        );
        let only_deprecated = NodeHypervisor {
            machine_types: Vec::new(),
            ..node.status.hypervisor.clone().unwrap()
        };
        assert_eq!(to_start_with(None, &only_deprecated), None);
    }

    #[test]
    fn cloud_hypervisor_goes_up_to_two_releases_ahead_and_never_back() {
        let to = |version: &str| {
            let running = guest("v54.2", "");
            may_receive(
                running.as_ref(),
                &cloud_hypervisor("v54.2"),
                &cloud_hypervisor(version),
            )
        };
        for version in ["v54.2", "54.2.0", "v54.3", "v55.1", "v56.0"] {
            assert_eq!(to(version), Ok(()), "{version}");
        }
        for version in ["v54.1", "v53.1"] {
            let why = to(version).unwrap_err();
            assert!(matches!(why, HypervisorMismatch::Older { .. }), "{version}");
        }
        let why = to("v57.0").unwrap_err();
        assert!(matches!(why, HypervisorMismatch::TooFarAhead { .. }));
        assert!(why.to_string().contains("at most 2 releases"), "{why}");
        assert_eq!(to("unknown"), Err(HypervisorMismatch::NodeUnknown));
    }

    /// The process counts and not the binary, which an upgrade may have replaced.
    #[test]
    fn what_the_guest_runs_under_counts_and_not_what_its_node_has_now() {
        let running = guest("v54.2", "");
        let upgraded = cloud_hypervisor("v57.0");
        assert!(may_receive(running.as_ref(), &upgraded, &upgraded).is_err());
    }

    #[test]
    fn a_guest_does_not_change_its_hypervisor_on_the_way() {
        let running = guest("11.1.2", "pc-i440fx-11.1");
        let why = may_receive(running.as_ref(), &nixos(), &cloud_hypervisor("v54.2")).unwrap_err();
        assert_eq!(
            why.to_string(),
            "the guest runs under qemu and the node has cloud-hypervisor"
        );
    }

    #[test]
    fn nodes_with_neither_have_nothing_to_compare() {
        let other = node("fake", "", &[]);
        assert_eq!(may_receive(None, &other, &other), Ok(()));
    }
}
