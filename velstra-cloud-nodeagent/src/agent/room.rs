//! What is taken on this machine, by every guest that is on it.
//!
//! The scheduler gives a machine's room out by what the machine reports, so a
//! guest that is left out of the count has its memory and its devices given to
//! somebody else. That includes a guest nobody can read: what can still be made
//! out of it is counted, and the hypervisor knows the size of what it runs.

use std::collections::BTreeMap;

use velstra_cloud_model::{
    resources::{Capacity, Instance},
    unread::{Told, Unread},
};

use super::reading::CellView;
use crate::host::HostState;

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
pub(super) fn of_the_unread(cell: &CellView, node: &str, host: &HostState) -> Capacity {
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
/// free one — both are bound to `vfio-pci`. Only the instance objects know, and
/// only this node's own instances matter, because a device is a piece of this
/// machine.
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
    for device in &mut host.pci_devices {
        if let Some(instance) = held.get(&device.address) {
            device.state = velstra_cloud_model::pci::DeviceUse::Guest {
                instance: instance.clone(),
            };
        }
    }
}
