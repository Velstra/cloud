//! What this node has seen of its own networks, and of the ports they are in the way of.

use std::{collections::BTreeMap, sync::Arc};

use velstra_cloud_model::{
    network::host_address,
    resources::{HostNetwork, Subnet},
};

use super::{Agent, asked::Place, reading::CellView};
use crate::{
    keeping::Keeping,
    localnet::{InUse, LocalNet, as_reported},
};

/// What the names of a first hop's bridges begin with where nobody said otherwise.
const BRIDGES: &str = "vbr";
/// The same for the wires, on a node without a table that says it.
const TAPS: &str = "vt";

impl Agent {
    /// Keep these addresses and ranges free of guests. A datapath that gives a guest a
    /// route by itself has to be given the same [`Keeping`].
    pub fn keeping_free(mut self, keeping: Arc<Keeping>) -> Self {
        self.keeping = keeping;
        self
    }

    /// Look again where that is. After the guard, which finds the machines of the cell.
    pub(super) async fn look_at_what_it_needs(&self) {
        let before = self.keeping.now();
        self.keeping.look(&self.machines_of_the_cell()).await;
        let now = self.keeping.now();
        if now != before {
            tracing::info!(needed = ?now.needed, reserved = ?now.reserved, "kept free of guests, beside the networks this node is on");
        }
    }

    /// What this machine is by itself, for everything that is asked of it in one pass.
    /// The networks it reports stay what it last saw while it cannot tell.
    pub(super) async fn look_at_itself(&self) -> Place {
        let kept = self.keeping.now();
        let other = LocalNet::new(BRIDGES);
        let guard = self.guarding.as_ref().map(|g| g.taps());
        let taps = guard.unwrap_or(TAPS);
        let localnet = self.localnet.as_ref();
        match localnet.unwrap_or(&other).itself(taps).await {
            Ok(itself) => {
                // On a fabric a guest's range may be the one the node is on.
                let networks = localnet.map_or(&[][..], |_| &itself.networks);
                *self.host_networks.lock().expect("never poisoned") = as_reported(networks, &kept);
                Place {
                    carried: itself.carried.clone(),
                    itself: Some(itself),
                    kept,
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read which networks this node is on; no new segment is set up, and no new address");
                let recorded = localnet.and_then(LocalNet::recorded).unwrap_or_default();
                let segments = recorded.segments.into_iter();
                Place {
                    itself: None,
                    kept,
                    carried: segments.flat_map(|s| [s.vips, s.public].concat()).collect(),
                }
            }
        }
    }

    /// The subnets as they are set up here. One that got a gateway this node needs
    /// itself keeps the one it had, and is not set up when nobody knows which that was.
    pub(super) fn with_gateways_of_their_own(
        &self,
        cell: &CellView,
        localnet: &LocalNet,
    ) -> BTreeMap<String, Subnet> {
        let mut subnets = cell.subnets.clone();
        let recorded = localnet.recorded().unwrap_or_default();
        subnets.retain(|name, subnet| {
            let gateway = host_address(&subnet.spec.gateway);
            if !gateway.is_some_and(|at| cell.place.is_needed(at).is_some()) {
                return true;
            }
            let before = recorded.segments.iter().find(|s| s.subnet == *name);
            if let Some(before) = before {
                subnet.spec.gateway = before.gateway.to_string();
            }
            before.is_some()
        });
        subnets
    }

    /// Keep whose address this node does not carry. The log says it once.
    pub(super) fn note_turned_away(&self, now: &BTreeMap<String, String>) {
        let mut before = self.turned_away.lock().expect("never poisoned");
        for (object, why) in now {
            if before.get(object) != Some(why) {
                tracing::warn!(%object, "this node does not carry its address. {why}");
            }
        }
        before.clone_from(now);
    }

    /// The networks this node was on when it could last tell.
    pub(super) fn networks_seen(&self) -> Vec<HostNetwork> {
        self.host_networks.lock().expect("never poisoned").clone()
    }

    /// Keep which ports have no segment, or one that is in the way of something. Each
    /// port says it itself on every pass, and the log says it once.
    pub(super) fn note_ranges_in_use(&self, now: BTreeMap<String, InUse>) {
        let mut before = self.range_in_use.lock().expect("never poisoned");
        for (port, in_use) in &now {
            if before.get(port) != Some(in_use) {
                tracing::warn!(%port, "{}", in_use.message());
            }
        }
        *before = now;
    }

    /// Whether every one of these ports has a segment here, or why not.
    pub(super) fn has_segments(&self, ports: &[String]) -> Result<(), String> {
        let in_use = self.range_in_use.lock().expect("never poisoned");
        let refused = |port: &String| in_use.get(port).filter(|in_use| !in_use.standing);
        match ports.iter().find_map(refused) {
            Some(in_use) => Err(in_use.message()),
            None => Ok(()),
        }
    }
}
