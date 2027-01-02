//! Making ready for a guest that is on its way to this machine, and saying whether it
//! can be started here.
//!
//! A cold move has no receiver that would show that this machine is ready. So it is
//! asked, and the source stops nothing before it has said yes: a guest that is stopped
//! for a machine that cannot start it runs nowhere.

use std::collections::{BTreeMap, BTreeSet};

use velstra_cloud_model::{
    disk_id::Whose,
    handover::{self, TAKES_THE_GUEST},
    meta::{Condition, ConditionStatus, set_condition},
    migration::Migration,
    references::stranger_in,
    resources::{Instance, InstanceState, Port},
};

use super::{Agent, closed::NotReady, reading::CellView, taps_of};
use crate::host::{HostError, HostState};

/// A guest on its way here, and what this node knows while it makes ready for it.
pub(super) struct Arrival<'a> {
    pub migration: &'a Migration,
    pub instance: Option<&'a Instance>,
    pub host: &'a HostState,
    pub taps: &'a BTreeMap<String, String>,
    pub cell: &'a CellView,
    /// The guests of cold moves this node takes already.
    pub accepted: &'a BTreeSet<String>,
}

impl<'a> Arrival<'a> {
    pub fn guest(&self) -> Result<&'a Instance, NotReady> {
        // Not an error on the machine — a thing to wait for, said out loud
        // so nobody has to guess which half is late.
        let name = self.migration.guest();
        let missing = || format!("{name} is not in this cell's store yet");
        let instance = self.instance.ok_or_else(missing)?;
        match stranger_in(instance) {
            Some(stranger) => Err(stranger.to_string().into()),
            None => Ok(instance),
        }
    }
}

/// The ports of a guest on its way here, and their taps on this machine.
pub(super) struct Wires {
    pub ports: BTreeMap<String, Port>,
    pub taps: BTreeMap<String, String>,
}

/// The guests of cold moves this node has said it takes. Nothing on the machine shows
/// them, and their memory is spoken for.
pub(super) fn accepted_here(mine: &[&Migration]) -> BTreeSet<String> {
    let open = mine.iter().filter(|m| handover::is_open(m));
    let accepted = open.filter(|m| !handover::is_transfer(m) && handover::is_accepted(m));
    accepted.map(|m| m.guest().to_string()).collect()
}

/// Write on a cold move whether this node takes its guest.
pub(super) fn say_whether_it_is_taken(next: &mut Migration, answer: &Result<(), String>) {
    let (status, reason, why) = match answer {
        Ok(()) => (ConditionStatus::True, "Ready", ""),
        Err(why) => (ConditionStatus::False, "NotNow", why.as_str()),
    };
    let said = Condition::new(TAKES_THE_GUEST, status, reason, why, next.meta.generation);
    set_condition(&mut next.status.conditions, said);
}

impl Agent {
    /// Everything that can be made ready here for a guest that is stopped on its source
    /// and started here, before the source stops it.
    pub(super) async fn prepare_to_start(&self, arrival: &Arrival<'_>) -> Result<(), String> {
        let ready = async {
            let instance = arrival.guest()?;
            self.has_memory_for(instance, arrival).await?;
            self.wire_for_arrival(instance, arrival).await
        };
        match ready.await {
            Ok(_) => Ok(()),
            Err(NotReady::Failed(why)) => Err(why),
            Err(NotReady::Unfiltered { port, why }) => {
                // Asked again soon: it takes seconds, and nobody writes to the cell then.
                self.closed_ports.note(&port, &why);
                Err(format!("{port} stays closed for now: {why}"))
            }
        }
    }

    /// Whether this machine has what the source may then give up: the guest running, or
    /// the disk of one that is wanted stopped.
    pub(super) async fn has_it(
        &self,
        instance: &Instance,
        host: &HostState,
        cell: &CellView,
    ) -> bool {
        let name = instance.meta.name.to_string();
        if instance.status.state == InstanceState::Running {
            return host.runs(&name);
        }
        if !instance.spec.boot_volume.is_empty() {
            return true;
        }
        match self.vmm.root_disk_gib(&name).await {
            Ok(None) => false,
            Ok(Some(_)) => {
                let whose = self.whose_disk(instance, host, cell).await;
                matches!(whose, Ok(Whose::Its(_)))
            }
            Err(error) => {
                tracing::warn!(instance = %name, %error, "cannot tell whether the disk of a guest that was moved here is here");
                false
            }
        }
    }

    /// The taps and the segments of a guest on its way here, under the rules it has.
    pub(super) async fn wire_for_arrival(
        &self,
        instance: &Instance,
        arrival: &Arrival<'_>,
    ) -> Result<Wires, NotReady> {
        let cell = arrival.cell;
        // Node-scoped lists still assign these ports to the source; the pass
        // has asked for them by name.
        let mut ports = cell.ports.clone();
        ports.extend(cell.arriving_ports.clone());
        let mut taps = arrival.taps.clone();
        for port in &instance.spec.ports {
            if taps.contains_key(port) {
                continue;
            }
            let Some(stored) = ports.get(port) else {
                self.may_wire(cell, &taps, port)?;
                let why = match cell.unread_ports.contains_key(port) {
                    true => format!("{port} cannot be read"),
                    false => format!("{port} is not in the store yet"),
                };
                return Err(why.into());
            };
            // The destination resolves the groups itself rather than being told
            // what the source had: membership is a property of the cell, not of
            // the node the guest is leaving.
            let network = cell.network_for(stored)?;
            // A port the guest arrives on as it left: rules nobody can read
            // are a reason to wait, not to begin without them.
            self.may_wire(cell, &taps, port)?;
            let rules = self.rules_to_program(cell, port, &stored.spec)?;
            let tap = self
                .datapath
                .prepare_incoming(port, &stored.spec, network, &rules)
                .await
                .map_err(|e| match e {
                    HostError::Unfiltered { why, .. } => NotReady::Unfiltered {
                        port: port.clone(),
                        why,
                    },
                    e => NotReady::Failed(e.to_string()),
                })?;
            taps.insert(port.clone(), tap);
        }
        // With the wires of whoever else was prepared for in this pass: a segment
        // whose tap is not named here is one nobody needs.
        let now = self.datapath.observe().await.map_err(|e| e.to_string())?;
        taps.extend(taps_of(&now));
        self.ensure_first_hop(cell, &taps).await;
        // Whoever asked for the move has looked, and knew nothing of another guest
        // that was asked for in the same moment. This node sees both.
        self.has_segments(&instance.spec.ports)?;
        self.all_filtered(cell, &instance.spec.ports, &taps)?;
        Ok(Wires { ports, taps })
    }
}
