//! The guests behind a balancer, and how this node gets to each of them.
//!
//! A guest is asked and served by its address, and the same address may be another
//! machine on a network this node is on. So nothing here goes by the address alone:
//! there is an interface that leads to the guest, or there is no member.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    time::Duration,
};

use velstra_cloud_model::{
    network::{Cidr, host_address},
    resources::Port,
};

use super::{Agent, reading::CellView};
use crate::localnet::{LocalNet, Segment};

/// Long enough for a loaded guest to accept, short enough that a pass is not held up by a
/// pool of dead ones.
const ANSWERS_WITHIN: Duration = Duration::from_secs(2);

/// What leads to the guests of this node.
pub(super) struct Ways<'a> {
    node: &'a str,
    cell: &'a CellView,
    /// Where this node is their first hop, with the segments that are set up.
    first_hop: Option<(&'a LocalNet, Vec<Segment>)>,
    /// By port, for a node that is not.
    wires: &'a BTreeMap<String, String>,
}

impl Ways<'_> {
    /// The interface that leads to the guest on this port and to no other machine, or
    /// `None` when there is none here or the guest may not have the address.
    ///
    /// Judged like the address of any guest, and once more on every pass: the subnet, the
    /// port and this node itself all change after a balancer has named it.
    pub fn to(&self, name: &str, port: &Port) -> Option<String> {
        let address = port.spec.address.as_deref().and_then(host_address)?;
        if port.status.node.as_deref() != Some(self.node)
            || self.cell.place.is_needed(address).is_some()
            || self.cell.is_out_of_place(name, port).is_err()
            // What is on the segment there with this address is somebody else.
            || self.cell.no_wire(port).is_some()
        {
            return None;
        }
        // On a bridge of the machine's own the address is one of its own network.
        let network = self.cell.networks.get(&port.spec.network);
        if network.is_some_and(|n| !n.host_bridge.is_empty()) {
            return None;
        }
        let Some((localnet, segments)) = &self.first_hop else {
            return network.and_then(|_| self.wires.get(name).cloned());
        };
        let mut segments = segments.iter();
        let segment = segments.find(|s| s.subnet == port.spec.subnet)?;
        let is_in_it = Cidr::parse(&segment.network).is_ok_and(|range| range.contains(address));
        let is_the_nodes = segment.gateway == address || segment.vips.contains(&address);
        (is_in_it && !is_the_nodes).then(|| localnet.bridge_for(&segment.subnet))
    }

    /// Whether [`Self::to`] says no because something cannot be read.
    fn cannot_tell(&self, port: &Port) -> bool {
        let unread = &self.cell.unread_segments;
        unread.contains(&port.spec.network) || unread.contains(&port.spec.subnet)
    }
}

impl Agent {
    pub(super) fn ways_to_guests<'a>(
        &'a self,
        cell: &'a CellView,
        wires: &'a BTreeMap<String, String>,
    ) -> Ways<'a> {
        let first_hop = self.localnet.as_ref().map(|localnet| {
            let recorded = localnet.recorded().unwrap_or_default();
            (localnet, recorded.segments)
        });
        Ways {
            node: &self.config.node,
            cell,
            first_hop,
            wires,
        }
    }

    /// Which member ports of this node's guests actually answer.
    ///
    /// The control plane cannot reach a guest on a tenant overlay, but the node holding
    /// the tap can. One TCP connection per (member, listener port), with a short
    /// deadline: an open connection is the only evidence that costs nothing to
    /// interpret. Nothing is sent, and it is closed as soon as it is made.
    ///
    /// Only the ports a balancer names are probed. A node that scanned its guests would
    /// be doing something nobody asked for, and slowly.
    ///
    /// A guest that nothing leads to answers nothing. One that nobody can tell that of is
    /// left out, and its port keeps the last reading.
    pub(super) async fn probe_members(
        &self,
        cell: &CellView,
        wires: &BTreeMap<String, String>,
    ) -> BTreeMap<String, Vec<u32>> {
        let ways = self.ways_to_guests(cell, wires);
        let mut answering = BTreeMap::new();
        for (name, asked) in member_ports(cell) {
            let Some(port) = cell.ports.get(&name) else {
                continue;
            };
            // Another node probes its own.
            if port.status.node.as_deref() != Some(self.config.node.as_str()) {
                continue;
            }
            let address = port.spec.address.as_deref().and_then(host_address);
            let mut up = Vec::new();
            match (ways.to(&name, port), address) {
                (Some(way), Some(address)) => {
                    for at in asked {
                        if answers(SocketAddr::new(address, at), &way).await {
                            up.push(u32::from(at));
                        }
                    }
                }
                _ if ways.cannot_tell(port) => continue,
                _ => {}
            }
            answering.insert(name, up);
        }
        answering
    }
}

/// The ports each member of a balancer is sent something on.
fn member_ports(cell: &CellView) -> BTreeMap<String, BTreeSet<u16>> {
    let mut wanted: BTreeMap<String, BTreeSet<u16>> = BTreeMap::new();
    for balancer in cell.balancers() {
        for member in &balancer.spec.members {
            let listeners = balancer.spec.listeners.iter();
            // The port the member answers on is the listener's own when it says nothing
            // else.
            let at = listeners.map(|l| match l.member_port {
                0 => l.port,
                member_port => member_port,
            });
            wanted.entry(member.clone()).or_default().extend(at);
        }
    }
    wanted
}

/// Whether something accepts a connection there, within a moment. One that is refused and
/// one that times out are the same answer: nothing is serving.
async fn answers(at: SocketAddr, through: &str) -> bool {
    let connection = crate::balancer::connect(at, through);
    matches!(
        tokio::time::timeout(ANSWERS_WITHIN, connection).await,
        Ok(Ok(_))
    )
}
