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
    reach::{self, Tied},
    reconcile::{Footprint, LOCAL_NETWORK_DATAPATH},
    resources::{Attachment, Instance, Network, Node, Pool, Port, Subnet, Volume},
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

/// See [`velstra_cloud_model::reach`].
pub(super) struct Disks {
    attachments: Found<Attachment>,
    volumes: Found<Volume>,
    pools: Found<Pool>,
}

impl Disks {
    /// The volumes of this guest that only one node reaches, or the object that would
    /// say it and cannot be read.
    pub fn tied_or_unread(&self, guest: &Instance) -> Result<Vec<Tied>, String> {
        let attachments = read(&self.attachments);
        reach::tied(guest, attachments, read(&self.volumes), read(&self.pools))
    }

    /// The same where nothing is decided without it.
    pub fn tied(&self, guest: &Instance) -> ApiResult<Vec<Tied>> {
        self.tied_or_unread(guest).map_err(|unread| {
            let why = "cannot be read, so it is not known which nodes reach this guest's volumes";
            ApiError::new(Code::FailedPrecondition, format!("{unread} {why}"))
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

/// What a tenant reads on a port instead of the node's own sentence, which names its
/// networks, its interfaces and the machines it talks to.
pub(super) const ON_NODE: &str = "the range of this port's subnet overlaps a network this node \
    uses itself, so its guest has no network there, or only part of it. Another range is needed: \
    make another subnet, or move the guest to another node";
/// The same where somebody else's network has the range.
pub(super) const IN_USE: &str = "the range of this port's subnet is in use where its guest runs, \
    so the guest has no network there, or only part of it. Another range is needed: make another \
    subnet, or move the guest to another node";
/// The same while a node cannot tell.
pub(super) const UNKNOWN: &str = "it cannot be told yet whether the range of this port's subnet \
    is free where its guest runs, so the guest has no network until it can";
/// The same for a range the operator keeps.
pub(super) const RESERVED: &str = "the range of this port's subnet is one this cell gives to no \
    guest. Another range is needed: make another subnet";

impl Api {
    /// Give no subnet of this cell one of these ranges.
    pub fn with_reserved_networks(mut self, ranges: Vec<Cidr>) -> Self {
        let inner = Arc::get_mut(&mut self.inner)
            .expect("reserved ranges are named before the API is shared");
        inner.reserved_networks = ranges;
        self
    }

    fn is_reserved(&self, range: &Cidr) -> bool {
        let mut reserved = self.inner.reserved_networks.iter();
        reserved.any(|r| r.overlaps(range))
    }

    /// Refuse a new subnet in a reserved range, unless its network is a bridge of the
    /// machines: that one has the machines' own range.
    pub(super) async fn refuse_a_reserved_range(&self, spec: &Value) -> ApiResult<()> {
        let text = |key: &str| spec.get(key).and_then(Value::as_str).unwrap_or_default();
        let Ok(range) = Cidr::parse(text("cidr")) else {
            return Ok(());
        };
        if !self.is_reserved(&range) {
            return Ok(());
        }
        let network = self.the_network(text("network")).await?;
        if network.is_some_and(|network| !network.spec.host_bridge.is_empty()) {
            return Ok(());
        }
        Err(ApiError::invalid(format!(
            "{} overlaps a range that this cell gives to no guest. Choose another one",
            range.range()
        ))
        .at("spec.cidr"))
    }

    /// `None` for one that is not there.
    pub(super) async fn the_network(&self, name: &str) -> ApiResult<Option<Network>> {
        let Ok(name) = ResourceName::parse(name) else {
            return Ok(None);
        };
        match self.typed(&name).await {
            Ok(network) => Ok(Some(network)),
            Err(error) if error.code == Code::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Refuse another range for a subnet when the cell keeps it, or when a node that is
    /// its guests' first hop uses it itself and did not use the one before. The guests of
    /// the subnet are there already, so this is more than the hint a new one gets.
    ///
    /// It tells no more than that hint: what a node only keeps free is not refused, or a
    /// project could look for it with small ranges. The node lets no guest have it.
    ///
    /// One that has its range already may be changed in every other respect.
    pub(super) async fn refuse_a_range_of_the_cell(
        &self,
        name: &ResourceName,
        change: &Value,
    ) -> ApiResult<()> {
        let stored: Subnet = self.typed(name).await?;
        if change["cidr"].as_str() == Some(stored.spec.cidr.as_str()) {
            return Ok(());
        }
        let network = change.get("network").and_then(Value::as_str);
        let network = network.unwrap_or(&stored.spec.network);
        let after = json!({ "cidr": change["cidr"], "network": network });
        self.refuse_a_reserved_range(&after).await?;
        let Some(range) = change["cidr"].as_str().and_then(|c| Cidr::parse(c).ok()) else {
            return Ok(());
        };
        let before = Cidr::parse(&stored.spec.cidr).ok();
        let nodes = Scratch::default().first_hops(self).await?;
        let is_new_to = |node: &&Node| {
            let was_on_it = before
                .as_ref()
                .is_some_and(|before| node.status.has_an_interface_on(before));
            node.status.has_an_interface_on(&range) && !was_on_it
        };
        if !nodes.iter().any(|node| is_new_to(&node)) {
            return Ok(());
        }
        // Both have the machines' own range, and are meant to.
        let network = self.the_network(network).await?;
        if network.is_some_and(|n| n.spec.external || !n.spec.host_bridge.is_empty()) {
            return Ok(());
        }
        let why = format!(
            "{} overlaps a network that nodes of this cell use themselves, so the guests of this \
             subnet cannot get it. Choose a range beside it, or make another subnet",
            range.range()
        );
        Err(ApiError::new(Code::FailedPrecondition, why).at("spec.cidr"))
    }

    /// The range of a project's first subnet, which nobody chose: from the number of its
    /// network. Where that is reserved it is the next one that no subnet has.
    pub(super) async fn a_range_for(&self, vni: u64) -> ApiResult<String> {
        let range = |n: u64| format!("10.{}.{}.0/24", n / 256 % 256, n % 256);
        let is_free = |range: &String| Cidr::parse(range).is_ok_and(|r| !self.is_reserved(&r));
        let first = range(vni);
        if is_free(&first) {
            return Ok(first);
        }
        let (subnets, _): Found<Subnet> = self.every_readable("subnets").await?;
        let taken: Vec<Cidr> = subnets
            .iter()
            .filter_map(|subnet| Cidr::parse(&subnet.spec.cidr).ok())
            .collect();
        let is_taken =
            |range: &String| Cidr::parse(range).is_ok_and(|r| taken.iter().any(|t| t.overlaps(&r)));
        let mut others = (1..65_536).map(|n| range(vni + n)).filter(is_free);
        others.find(|range| !is_taken(range)).ok_or_else(|| {
            ApiError::new(
                Code::FailedPrecondition,
                "this cell has no range in 10.0.0.0/8 left for guests, so there is no first \
                 network to make by itself. Make a network, a subnet and a port, and name the \
                 port",
            )
        })
    }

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

    /// What it takes to know which nodes reach a guest's volumes.
    pub(super) async fn disks(&self) -> ApiResult<Disks> {
        Ok(Disks {
            attachments: self.every_readable("attachments").await?,
            volumes: self.every_readable("volumes").await?,
            pools: self.every_readable("pools").await?,
        })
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
        let on_it = first_hops
            .iter()
            .filter(|n| n.status.has_an_interface_on(&range))
            .count();
        let is_reserved = self.is_reserved(&range);
        if !is_reserved && on_it == 0 {
            return Ok(());
        }
        let network = &subnet.spec.network;
        if self.may_be_a_bridge_of_the_nodes(network).await? {
            return Ok(());
        }
        let (reason, message) = match is_reserved {
            true => ("Reserved", RESERVED_SINCE.to_string()),
            false => (
                "NodeNetwork",
                format!(
                    "{on_it} of the {} nodes that give guests their network use a network \
                     overlapping {} themselves. No new guest of this subnet is sent there. A \
                     subnet with a range of its own can use every node",
                    first_hops.len(),
                    range.range()
                ),
            ),
        };
        let generation = subnet.meta.generation;
        let said = ConditionStatus::False;
        let mut conditions: Vec<Condition> =
            serde_json::from_value(document["status"]["conditions"].clone()).unwrap_or_default();
        set_condition(
            &mut conditions,
            Condition::new(RANGE_IS_FREE, said, reason, &message, generation),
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

/// Of a subnet that was there before its range was reserved.
const RESERVED_SINCE: &str = "this cell gives this range to no guest any more. What runs goes on, \
    and no node sets up a new network for this subnet. Make another subnet";

/// The condition on the subnet. Only there when it is false.
const RANGE_IS_FREE: &str = "RangeIsFree";
