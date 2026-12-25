//! What is taken on this machine, by every guest that is on it.
//!
//! The scheduler gives a machine's room out by what the machine reports, so a
//! guest that is left out of the count has its memory and its devices given to
//! somebody else. That includes a guest nobody can read: what can still be made
//! out of it is counted, and the hypervisor knows the size of what it runs.

use std::collections::BTreeMap;

use velstra_cloud_model::{
    handover::is_open,
    resources::{Capacity, Instance},
    room::node_of,
    unread::{Told, Unread},
};

use super::{Agent, reading::CellView};
use crate::host::HostState;

/// What these guests take of this machine, and the ones nobody could read.
pub(super) fn taken(
    cell: &CellView,
    node: &str,
    host: &HostState,
    guests: &[&Instance],
) -> Capacity {
    let unread = of_the_unread(cell, node, host);
    let here = guests.iter().filter(|guest| !guest.meta.is_deleting());
    here.fold(unread, |room, guest| Capacity {
        vcpus: room.vcpus + guest.spec.vcpus,
        memory_mib: room.memory_mib + guest.spec.memory_mib,
        disk_gib: room.disk_gib + guest.spec.root_disk_gib,
        ..room
    })
}

impl Agent {
    /// Whether this machine has the memory for a guest that wants to come here, and if
    /// not, what is missing.
    ///
    /// Whoever asked for the move has counted already, by what this node reported and
    /// by what it knew was on its way. Two that ask in the same moment know nothing
    /// of each other. This node sees both.
    pub(super) async fn has_memory_for(
        &self,
        guest: &Instance,
        host: &HostState,
        cell: &CellView,
    ) -> Result<(), String> {
        let node = self.config.node.as_str();
        let capacity = self.vmm.capacity().await.map_err(|e| {
            format!("{node} cannot say how much memory it has, so it takes no guest: {e}")
        })?;
        let arriving = |name: &str| {
            let mut moves = cell.migrations.iter().filter(|m| is_open(m));
            moves.any(|m| m.guest() == name && m.destination() == node)
        };
        let is_coming = |name: &str| {
            host.receivers.contains_key(name) || (host.vms.contains_key(name) && arriving(name))
        };
        // Each guest that is this node's, each it is listening for, and each that is
        // here already and still has to be handed over.
        let promised: Vec<&Instance> = cell
            .instances
            .iter()
            .filter(|other| other.meta.name != guest.meta.name)
            .filter(|other| node_of(other) == Some(node) || is_coming(&other.meta.name.to_string()))
            .collect();
        let taken = taken(cell, node, host, &promised).memory_mib;
        let left = capacity.memory_mib.saturating_sub(taken);
        if left >= guest.spec.memory_mib {
            return Ok(());
        }
        Err(format!(
            "{node} has {left} MiB of memory left, and {} needs {} MiB",
            guest.meta.name, guest.spec.memory_mib
        ))
    }
}

/// The guests nobody could read that are on this machine: they say so, or they
/// do not say where they are and run here.
fn unread_here<'a>(
    cell: &'a CellView,
    node: &'a str,
    host: &'a HostState,
) -> impl Iterator<Item = &'a Unread> {
    cell.unread_guests().filter(move |guest| {
        let on = guest.text("status/node");
        on == Told::Is(node) || (on.is_unknown() && host.vms.contains_key(&guest.name))
    })
}

/// What the guests nobody could read take of this machine.
fn of_the_unread(cell: &CellView, node: &str, host: &HostState) -> Capacity {
    unread_here(cell, node, host).fold(Capacity::default(), |room, guest| {
        let running = host.vms.get(&guest.name).and_then(|vm| vm.size.as_ref());
        let said = |path: &str| match guest.number(path) {
            Told::Is(number) => Some(number),
            _ => None,
        };
        let vcpus = said("spec/vcpus").and_then(|n| u32::try_from(n).ok());
        Capacity {
            vcpus: room.vcpus + vcpus.or(running.map(|r| r.vcpus)).unwrap_or(0),
            memory_mib: room.memory_mib
                + said("spec/memory_mib")
                    .or(running.map(|r| r.memory_mib))
                    .unwrap_or(0),
            disk_gib: room.disk_gib
                + said("spec/root_disk_gib")
                    .or(running.map(|r| r.root_disk_gib))
                    .unwrap_or(0),
            ..room
        }
    })
}

/// Mark the devices this node's guests are holding.
///
/// The VMM reports sysfs, which cannot tell a device passed to a guest from a
/// free one — both are bound to `vfio-pci`. The instance objects know, and what a
/// running guest was given. Only this node's own instances matter, because a device
/// is a piece of this machine.
///
/// Before the first guest is started, so that none is given a device another
/// one holds, and again before the machine is reported on.
pub(super) fn mark_held_devices(host: &mut HostState, cell: &CellView, node: &str) {
    let mut held: BTreeMap<String, String> = cell
        .instances
        .iter()
        .filter(|i: &&Instance| i.status.node.as_deref() == Some(node))
        .flat_map(|i| {
            let name = i.meta.name.to_string();
            let addresses = i.status.devices.iter();
            addresses.map(move |address| (address.clone(), name.clone()))
        })
        .collect();
    for guest in unread_here(cell, node, host) {
        if let Told::Is(addresses) = guest.texts("status/devices") {
            held.extend(
                addresses
                    .into_iter()
                    .map(|address| (address.to_string(), guest.name.clone())),
            );
        }
    }
    for (name, guest) in &host.vms {
        let addresses = guest.devices.iter();
        held.extend(addresses.map(|address| (address.clone(), name.clone())));
    }
    for device in &mut host.pci_devices {
        if let Some(instance) = held.get(&device.address) {
            device.state = velstra_cloud_model::pci::DeviceUse::Guest {
                instance: instance.clone(),
            };
        }
    }
}
