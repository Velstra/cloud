//! Which PCI devices the guests of this machine hold, and which ones a guest gets.
//!
//! sysfs cannot tell a device that was passed to a guest from a free one: both are
//! bound to `vfio-pci`. So a device counts as a guest's from the moment this node
//! decides to give it, and until the machine says that the guest's hypervisor has
//! ended or holds something else. One that shows nothing yet, does not answer or
//! cannot be asked about still has it.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

use velstra_cloud_model::{
    meta::ResourceName,
    pci::{self, DeviceClassSpec, DeviceUse},
    resources::{Instance, InstanceState},
    unread::Told,
};

use super::{Agent, reading::CellView, room::unread_here};
use crate::host::{HostState, Result as HostResult};

/// What a guest is told that waits because of [`unsaid`]. Its owner reads it, and what
/// this node cannot see may be another project's.
const CANNOT_TELL: &str = "this machine cannot say at the moment which devices are free";

/// What this node gave to guests that have not ended since. In memory: an agent that
/// starts anew has what the hypervisors and the objects say.
#[derive(Default)]
pub(super) struct Given(Mutex<BTreeMap<String, Vec<String>>>);

impl Given {
    /// Beside what it was given before and may still hold.
    fn note(&self, guest: &str, addresses: &[String]) {
        let mut given = self.0.lock().unwrap();
        let its = given.entry(guest.to_string()).or_default();
        for address in addresses {
            if !its.contains(address) {
                its.push(address.clone());
            }
        }
    }

    /// Take over what this look at the machine says. It has to be taken after the
    /// devices were given.
    fn settle(&self, host: &HostState) {
        let mut given = self.0.lock().unwrap();
        given.retain(|guest, its| match said_of(host, guest) {
            Said::Holds(devices) => {
                *its = devices.to_vec();
                true
            }
            Said::Nothing => true,
            Said::Ended => false,
        });
    }

    fn show(&self, host: &mut HostState) {
        for (guest, addresses) in self.0.lock().unwrap().iter() {
            let its = host.also_held.entry(guest.clone()).or_default();
            its.extend(addresses.iter().cloned());
        }
    }
}

/// What the machine says of the devices a guest was given.
enum Said<'a> {
    /// Its hypervisor holds these.
    Holds(&'a [String]),
    /// None is left that could hold any.
    Ended,
    /// It runs and has not named them, or nobody can tell.
    Nothing,
}

fn said_of<'a>(host: &'a HostState, guest: &str) -> Said<'a> {
    if host.is_silent_on_devices(guest) {
        return Said::Nothing;
    }
    let may_run = host.silent_on_disks.contains(guest)
        || host.unanswered.contains(guest)
        || host.receivers.contains_key(guest);
    match host.vms.get(guest) {
        Some(vm) if !vm.devices.is_empty() => Said::Holds(&vm.devices),
        Some(vm) if vm.state == InstanceState::Running => Said::Nothing,
        _ if may_run => Said::Nothing,
        _ => Said::Ended,
    }
}

/// Who holds what on this machine, by address: what the machine says, and what the
/// objects of its own guests do.
fn holders(host: &HostState, cell: &CellView, node: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut held: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut note = |guest: &str, address: &str| {
        let by = held.entry(address.to_string()).or_default();
        by.insert(guest.to_string());
    };
    let its_own = |i: &&Instance| i.status.node.as_deref() == Some(node);
    for guest in cell.instances.iter().filter(its_own) {
        let name = guest.meta.name.to_string();
        guest.status.devices.iter().for_each(|a| note(&name, a));
    }
    for guest in unread_here(cell, node, host) {
        if let Told::Is(addresses) = guest.texts("status/devices") {
            addresses.into_iter().for_each(|a| note(&guest.name, a));
        }
    }
    for guest in host.vms.keys().chain(host.also_held.keys()) {
        host.devices_of(guest).iter().for_each(|a| note(guest, a));
    }
    held
}

/// Whether somebody may hold a device that nothing names, and who, for the log of this
/// node. The guest that asks for one counts as well: what it is given now would pass for
/// what it holds.
fn unsaid(host: &HostState, held: &BTreeMap<String, BTreeSet<String>>) -> Option<String> {
    if host.may_run_others {
        return Some("this machine does not say which guests run on it".into());
    }
    let is_known = |other: &str| held.values().any(|by| by.contains(other));
    let mut silent = host.silent_on_devices.iter();
    let guest = silent.find(|guest| !is_known(guest))?;
    Some(format!(
        "nobody can say which devices {guest} holds, whose hypervisor may still run"
    ))
}

impl Agent {
    /// What there is on this machine, with the devices this node has just given.
    pub(super) async fn look(&self) -> HostResult<HostState> {
        let mut host = self.vmm.observe().await?;
        self.given.settle(&host);
        self.given.show(&mut host);
        Ok(host)
    }

    /// Mark the devices that are taken on this machine.
    ///
    /// Before the first guest is started, so that none is given a device another
    /// one holds, and again before the machine is reported on.
    pub(super) fn mark_held_devices(&self, host: &mut HostState, cell: &CellView) {
        self.given.show(host);
        let held = holders(host, cell, &self.config.node);
        mark(host, &held, None);
    }

    /// Which devices this guest is to be given.
    ///
    /// Those it had, when they still are what it asks for and nobody else has them: a
    /// guest that is started again keeps its device. Otherwise the choice is made from
    /// what this node has free right now, and a shortfall is returned as a sentence
    /// rather than as an empty list — a guest silently started without the accelerator
    /// it asked for is worse than one that does not start.
    ///
    /// The machine is asked again for it: other guests were started in the same pass.
    pub(super) async fn devices_for(
        &self,
        instance: &Instance,
        cell: &CellView,
    ) -> Result<Vec<String>, String> {
        let wanted = &instance.spec.devices;
        if wanted.is_empty() {
            return Ok(Vec::new());
        }
        let name = instance.meta.name.to_string();
        let classes = self.classes_of(wanted).await?;
        let cannot_tell = |why: &dyn std::fmt::Display| {
            tracing::warn!(instance = %name, "{CANNOT_TELL}, so it gets none: {why}");
            CANNOT_TELL.to_string()
        };
        let mut host = self.look().await.map_err(|e| cannot_tell(&e))?;
        let held = holders(&host, cell, &self.config.node);
        if let Some(why) = unsaid(&host, &held) {
            return Err(cannot_tell(&why));
        }
        mark(&mut host, &held, Some(&name));
        let earlier = match host.devices_of(&name) {
            none if none.is_empty() => instance.status.devices.clone(),
            held => held,
        };
        let given = match pci::still_fit(&earlier, wanted, &classes, &host.pci_devices) {
            true => earlier,
            false => {
                pci::assign(wanted, &classes, &host.pci_devices).map_err(|why| why.to_string())?
            }
        };
        self.given.note(&name, &given);
        Ok(given)
    }

    async fn classes_of(
        &self,
        wanted: &[String],
    ) -> Result<BTreeMap<String, DeviceClassSpec>, String> {
        let mut classes = BTreeMap::new();
        for id in wanted {
            if ResourceName::of_the_cell("device-classes", id).is_err() {
                return Err(format!("`{id}` is not an id of a device class"));
            }
            let class = self.cell.device_class(id).await;
            let class = class.map_err(|e| format!("could not read the device class {id}: {e}"))?;
            classes.extend(class.map(|class| (id.clone(), class.spec)));
        }
        Ok(classes)
    }
}

/// Mark what is held. What only `but` holds stays free: it is that guest's to have.
fn mark(host: &mut HostState, held: &BTreeMap<String, BTreeSet<String>>, but: Option<&str>) {
    for device in &mut host.pci_devices {
        let by = held.get(&device.address).into_iter().flatten();
        if let Some(instance) = by.into_iter().find(|by| Some(by.as_str()) != but) {
            device.state = DeviceUse::Guest {
                instance: instance.clone(),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A hypervisor that is there and does not answer may still hold what it was given.
    #[test]
    fn a_guest_that_does_not_answer_keeps_its_device() {
        let given = Given::default();
        given.note("web", &["0000:41:00.0".into()]);
        let mut host = HostState::default();
        host.unanswered.insert("web".into());
        given.settle(&host);
        given.show(&mut host);
        assert_eq!(host.devices_of("web"), ["0000:41:00.0"]);

        given.settle(&HostState::default());
        let mut after = HostState::default();
        given.show(&mut after);
        assert!(after.devices_of("web").is_empty());
    }
}
