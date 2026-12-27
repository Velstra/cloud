//! What this node has seen of its own networks, and of the ports they are in the way of.

use std::{collections::BTreeMap, sync::Arc};

use velstra_cloud_model::{
    network::{Cidr, host_address},
    resources::{HostNetwork, Subnet},
};

use super::{
    Agent,
    asked::{Carried, Place},
    reading::CellView,
};
use crate::{
    keeping::Keeping,
    localnet::{InUse, LocalNet, Segment, With, as_reported, overlapped},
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
        let recorded = localnet.and_then(LocalNet::recorded).map(|r| r.segments);
        let itself = match &self.pretended {
            Some(itself) => Ok(itself.clone()),
            None => localnet.unwrap_or(&other).itself(taps).await,
        };
        match itself {
            Ok(itself) => {
                // On a fabric a guest's range may be the one the node is on.
                let networks = localnet.map_or(&[][..], |_| &itself.networks);
                *self.host_networks.lock().expect("never poisoned") = as_reported(networks, &kept);
                Place {
                    carried: Carried {
                        here: Some(itself.carried.clone()),
                        recorded,
                    },
                    itself: Some(itself),
                    kept,
                }
            }
            Err(error) => {
                tracing::warn!(%error, "cannot read which networks this node is on; no new segment is set up, and no new address");
                Place {
                    itself: None,
                    kept,
                    carried: Carried {
                        here: None,
                        recorded,
                    },
                }
            }
        }
    }

    /// The subnets as they are set up here, and the new ranges that are not. One that got
    /// a gateway this node needs itself keeps the one it had, and is not set up when nobody
    /// knows which that was. One that got a range that is in the way of this node keeps the
    /// range its segment has.
    pub(super) fn as_set_up_here(
        &self,
        cell: &CellView,
        localnet: &LocalNet,
    ) -> (BTreeMap<String, Subnet>, BTreeMap<String, InUse>) {
        let mut subnets = cell.subnets.clone();
        let mut kept = BTreeMap::new();
        let recorded = localnet.recorded().unwrap_or_default();
        for segment in &recorded.segments {
            if let Some(subnet) = subnets.get_mut(&segment.subnet)
                && let Some(in_use) = keep_its_range(subnet, segment, &cell.place)
            {
                kept.insert(segment.subnet.clone(), in_use);
            }
        }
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
        (subnets, kept)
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

/// Leave a segment on the range it has when the new one of its subnet is in the way of
/// this node and the old one is not. What the new one is in the way of comes back, once
/// this node can tell.
fn keep_its_range(subnet: &mut Subnet, segment: &Segment, place: &Place) -> Option<InUse> {
    let wanted = Cidr::parse(&subnet.spec.cidr).ok()?;
    let has = Cidr::parse(&segment.network).ok()?;
    if wanted.range() == has.range() {
        return None;
    }
    let with = in_the_way_of(&wanted, place)?;
    if place.itself.is_some() && in_the_way_of(&has, place).is_some() {
        return None;
    }
    subnet.spec.cidr = segment.network.clone();
    if !host_address(&subnet.spec.gateway).is_some_and(|at| has.contains(at)) {
        subnet.spec.gateway = segment.gateway.to_string();
    }
    (with != With::Unknown).then(|| InUse {
        subnet: segment.subnet.clone(),
        range: wanted.range(),
        standing: true,
        with,
    })
}

fn in_the_way_of(range: &Cidr, place: &Place) -> Option<With> {
    let Some(itself) = &place.itself else {
        return Some(With::Unknown);
    };
    let on = overlapped(range, &itself.networks).cloned().map(With::Node);
    on.or_else(|| place.kept.in_the_way_of(range))
}
