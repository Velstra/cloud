//! The ranges of the cell's guests, and the networks its nodes are on themselves.
//!
//! The same reading the scheduler and the evacuation make, so that the explain verbs,
//! the refusal of a move and the two of them cannot disagree.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_model::{
    Condition, ConditionStatus,
    holdings::Read,
    meta::{ResourceName, set_condition},
    migration::Migration,
    network::Cidr,
    reconcile::{Footprint, LOCAL_NETWORK_DATAPATH},
    resources::{Instance, Network, Node, Port, Subnet},
    segments::{Cell, Segments},
    unread::Unread,
};

use super::{Api, Scratch};
use crate::error::{ApiError, ApiResult, Code};

type Found<T> = (Vec<T>, Vec<Unread>);

/// What the ranges are read from.
#[derive(Default)]
pub(super) struct Ranges {
    migrations: Found<Migration>,
    guests: Found<Instance>,
    ports: Found<Port>,
    subnets: Found<Subnet>,
    networks: Found<Network>,
}

fn read<T>((objects, unread): &Found<T>) -> Read<'_, T> {
    Read { objects, unread }
}

impl Ranges {
    pub fn segments<'a>(&'a self, nodes: &'a [Node]) -> Segments<'a> {
        Segments::of(&Cell {
            migrations: read(&self.migrations),
            guests: read(&self.guests),
            ports: read(&self.ports),
            subnets: read(&self.subnets),
            networks: read(&self.networks),
            nodes,
        })
    }
}

/// What this guest brings to a node, or that it cannot be told.
pub(super) fn footprint_of(segments: &Segments<'_>, guest: &Instance) -> ApiResult<Footprint> {
    segments.footprint_of(guest).map_err(|unread| {
        let why = "cannot be read, so it is not known which range this guest brings";
        ApiError::new(Code::FailedPrecondition, format!("{unread} {why}"))
    })
}

fn is_first_hop(node: &Node) -> bool {
    node.status.datapath == LOCAL_NETWORK_DATAPATH
}

impl Api {
    /// Read only when some node is its guests' first hop; on a cell with a fabric the
    /// answer cannot refuse anything.
    pub(super) async fn ranges(&self, nodes: &[Node]) -> ApiResult<Ranges> {
        if !nodes.iter().any(is_first_hop) {
            return Ok(Ranges::default());
        }
        Ok(Ranges {
            // Before the guests: see [`Cell`].
            migrations: self.every_readable("migrations").await?,
            guests: self.every_readable("instances").await?,
            ports: self.every_readable("ports").await?,
            subnets: self.every_readable("subnets").await?,
            networks: self.every_readable("networks").await?,
        })
    }

    /// Which ranges this guest brings and which each node already holds.
    pub(super) async fn footprint(&self, guest: &Instance, nodes: &[Node]) -> ApiResult<Footprint> {
        footprint_of(&self.ranges(nodes).await?.segments(nodes), guest)
    }

    /// Say on a subnet that nodes of the cell are on its range themselves.
    ///
    /// Said and not refused: the other nodes can take its guests, a node can leave a
    /// network again, and on a cell with a fabric it is nobody's problem. How many they
    /// are and not which: a tenant reads this.
    ///
    /// It is a hint, and a subnet is read without it when something it is made of
    /// cannot be read. Placement and the node itself look for themselves.
    pub(super) async fn answer_nodes_on(
        &self,
        document: &mut Value,
        subnet: &Subnet,
        scratch: &mut Scratch,
    ) -> ApiResult<()> {
        let Ok(range) = Cidr::parse(&subnet.spec.cidr) else {
            return Ok(());
        };
        let first_hops = scratch.first_hops(self).await?;
        let on_it = first_hops.iter().filter(|n| n.status.is_on(&range)).count();
        if on_it == 0
            || self
                .may_be_a_bridge_of_the_nodes(&subnet.spec.network)
                .await?
        {
            return Ok(());
        }
        let mut conditions: Vec<Condition> =
            serde_json::from_value(document["status"]["conditions"].clone()).unwrap_or_default();
        set_condition(
            &mut conditions,
            Condition::new(
                RANGE_IS_FREE,
                ConditionStatus::False,
                "NodeNetwork",
                &format!(
                    "{on_it} of the {} nodes that give guests their network are on a \
                     network overlapping {} themselves. No new guest of this subnet is sent \
                     there. A subnet with a range of its own can use every node",
                    first_hops.len(),
                    range.range()
                ),
                subnet.meta.generation,
            ),
        );
        document["status"]["conditions"] = json!(conditions);
        Ok(())
    }

    /// Whether this network is a bridge of the machines themselves, or may be one
    /// because it cannot be read. A guest there has its address from the machine's own
    /// network, and is meant to.
    async fn may_be_a_bridge_of_the_nodes(&self, network: &str) -> ApiResult<bool> {
        let Ok(name) = ResourceName::parse(network) else {
            return Ok(false);
        };
        match self.typed::<_, _>(&name).await {
            Ok(network) => {
                let network: Network = network;
                Ok(!network.spec.host_bridge.is_empty())
            }
            Err(error) if error.code == Code::NotFound => Ok(false),
            // A store that is away is said by the whole answer.
            Err(error) if error.code == Code::Unavailable => Err(error),
            Err(error) => {
                tracing::warn!(%network, %error, "nothing is said about the ranges of its subnets, because it cannot be read");
                Ok(true)
            }
        }
    }
}

impl Scratch {
    /// The nodes that are their guests' first hop, as far as nodes can be read.
    async fn first_hops(&mut self, api: &Api) -> ApiResult<Arc<Vec<Node>>> {
        if let Some(first_hops) = &self.first_hops {
            return Ok(first_hops.clone());
        }
        let (nodes, unread): Found<Node> = api.every_readable("nodes").await?;
        if !unread.is_empty() {
            tracing::warn!(nodes = ?unread, "cannot be read, so they are not counted among those that are on the range of a subnet");
        }
        let first_hops = Arc::new(nodes.into_iter().filter(is_first_hop).collect());
        self.first_hops = Some(Arc::clone(&first_hops));
        Ok(first_hops)
    }
}

/// The condition on the subnet. Only there when it is false.
const RANGE_IS_FREE: &str = "RangeIsFree";
