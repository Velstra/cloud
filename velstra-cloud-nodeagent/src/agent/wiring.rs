//! What this node has seen of its own networks, and of the ports they are in the way of.

use std::{collections::BTreeMap, sync::Arc};

use velstra_cloud_model::resources::HostNetwork;

use super::Agent;
use crate::{
    hostguard::On,
    keeping::{Keeping, Kept},
    localnet::{InUse, LocalNet, as_reported},
};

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

    pub(super) fn kept(&self) -> Kept {
        self.keeping.now()
    }

    /// The networks this node is on, or `None` while it cannot tell. What it reports
    /// stays what it last saw.
    pub(super) async fn look_at_networks(&self, localnet: &LocalNet) -> Option<Vec<On>> {
        match localnet.networks_of_the_node().await {
            Ok(networks) => {
                *self.host_networks.lock().expect("never poisoned") =
                    as_reported(&networks, &self.kept());
                Some(networks)
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read which networks this node is on; no new segment is set up");
                None
            }
        }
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
