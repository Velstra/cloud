//! The ranges of the cell's guests, and the networks its nodes are on themselves.
//!
//! The same reading the scheduler and the evacuation make, so that the explain verbs,
//! the refusal of a move and the two of them cannot disagree.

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
    pub(super) async fn answer_nodes_on(
        &self,
        document: &mut Value,
        subnet: &Subnet,
        scratch: &mut Scratch,
    ) -> ApiResult<()> {
        let Ok(range) = Cidr::parse(&subnet.spec.cidr) else {
            return Ok(());
        };
        let nodes = scratch.nodes(self).await?;
        let first_hops = nodes.iter().filter(|node| is_first_hop(node)).count();
        let on_it = nodes
            .iter()
            .filter(|node| is_first_hop(node) && node.status.is_on(&range))
            .count();
        if on_it == 0 || self.is_bridge_of_the_nodes(&subnet.spec.network).await? {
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
                    "{} of the {first_hops} nodes that give guests their network are on a \
                     network overlapping {} themselves. No new guest of this subnet is sent \
                     there. A subnet with a range of its own can use every node",
                    on_it,
                    range.range()
                ),
                subnet.meta.generation,
            ),
        );
        document["status"]["conditions"] = json!(conditions);
        Ok(())
    }

    /// Whether this network is a bridge of the machines themselves. A guest there has
    /// its address from the machine's own network, and is meant to.
    async fn is_bridge_of_the_nodes(&self, network: &str) -> ApiResult<bool> {
        let Ok(name) = ResourceName::parse(network) else {
            return Ok(false);
        };
        match self.typed::<_, _>(&name).await {
            Ok(network) => {
                let network: Network = network;
                Ok(!network.spec.host_bridge.is_empty())
            }
            Err(error) if error.code == Code::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// The condition on the subnet. Only there when it is false.
const RANGE_IS_FREE: &str = "RangeIsFree";
