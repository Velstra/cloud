//! A guest's network comes with the guest.
//!
//! A live migration ends in the hypervisors: at one moment the guest runs here.
//! That it moved is then written down in several steps, by both nodes and the
//! controllers, and takes seconds. The guest must not wait for that. It runs, it
//! has its address, and until its port is here everybody sends to the machine it
//! has left.
//!
//! So while a guest is on its way here, a task of its own asks the hypervisor
//! many times a second whether it runs, and moves its ports in that moment. It
//! decides nothing else: whose guest this is stays with the passes, and what is
//! done here is what they would have done last. If the guest never arrives,
//! nothing was touched and it goes on where it is, with its network.

use std::{collections::BTreeMap, sync::Mutex, time::Duration};

use tokio::{sync::Notify, task::JoinHandle};
use velstra_cloud_model::{
    migration::Migration,
    resources::{Instance, NetworkSpec, PortSpec},
};

use super::{Agent, reading::CellView};

/// How often a port that would not move is asked for again, and how long to
/// wait in between. After that the passes put it right.
const TRIES: u32 = 20;
const BETWEEN_TRIES: Duration = Duration::from_millis(250);

/// A port of a guest on its way here, as it was when the receiver was made.
struct Wire {
    port: String,
    spec: PortSpec,
    network: NetworkSpec,
}

#[derive(Default)]
pub(super) struct Arrivals {
    /// By migration uid: the same guest can come twice.
    watched: Mutex<BTreeMap<String, Watch>>,
    landed: std::sync::Arc<Notify>,
}

/// Ends with whoever holds it: an agent that is gone moves no ports.
struct Watch(JoinHandle<()>);

impl Drop for Watch {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Arrivals {
    /// Returns when a guest has just arrived, so that the pass which writes that
    /// down does not wait for its turn.
    pub async fn landed(&self) {
        self.landed.notified().await;
    }

    /// Watch for no other migrations than these.
    pub fn keep(&self, open: &[&Migration]) {
        self.watched
            .lock()
            .expect("the map is never poisoned")
            .retain(|uid, _| open.iter().any(|m| m.meta.uid == *uid));
    }

    pub fn forget(&self, migration: &Migration) {
        self.watched
            .lock()
            .expect("the map is never poisoned")
            .remove(&migration.meta.uid);
    }
}

impl Agent {
    /// Have the ports of this guest follow it the moment it runs here.
    pub(super) fn watch_for_arrival(
        &self,
        migration: &Migration,
        instance: &Instance,
        cell: &CellView,
    ) {
        let mut watched = self
            .arrivals
            .watched
            .lock()
            .expect("the map is never poisoned");
        if watched.contains_key(&migration.meta.uid) {
            return;
        }
        let mut wires = Vec::new();
        for port in &instance.spec.ports {
            let Some(stored) = cell.arriving_ports.get(port).or(cell.ports.get(port)) else {
                // Not read in this pass. The next one looks again.
                return;
            };
            let Some(network) = cell.networks.get(&stored.spec.network) else {
                return;
            };
            wires.push(Wire {
                port: port.clone(),
                spec: stored.spec.clone(),
                network: network.clone(),
            });
        }
        let (guest, from) = (
            migration.guest().to_string(),
            migration.source().to_string(),
        );
        let (vmm, datapath) = (self.vmm.clone(), self.datapath.clone());
        let (landed, poll) = (self.arrivals.landed.clone(), self.config.arrival_poll);
        let task = tokio::spawn(async move {
            vmm.arrival(&guest, poll).await;
            tracing::info!(instance = %guest, "it has arrived; its ports follow");
            landed.notify_one();
            for wire in &wires {
                bring(datapath.as_ref(), wire, &from).await;
            }
        });
        watched.insert(migration.meta.uid.clone(), Watch(task));
    }
}

async fn bring(datapath: &dyn crate::host::Datapath, wire: &Wire, from: &str) {
    for attempt in 1..=TRIES {
        let why = match datapath
            .take_over(&wire.port, &wire.spec, &wire.network, &[from])
            .await
        {
            Ok(true) => return,
            Ok(false) => format!("it is not on {from}"),
            Err(e) => e.to_string(),
        };
        tracing::warn!(port = %wire.port, error = %why, attempt, "the port of a guest that arrived did not follow it");
        tokio::time::sleep(BETWEEN_TRIES).await;
    }
}
