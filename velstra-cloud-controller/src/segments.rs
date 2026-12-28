//! The stores the ranges of a cell are read from, for whoever sends a guest to a node.
//!
//! What is made of them is the model's: see [`velstra_cloud_model::segments`].

use velstra_cloud_model::{
    migration::{MigrationSpec, MigrationStatus},
    reach::{self, Tied},
    reconcile::{Footprint, LOCAL_NETWORK_DATAPATH},
    resources::{
        AttachmentSpec, AttachmentStatus, Instance, InstanceSpec, InstanceStatus, NetworkSpec,
        NetworkStatus, Node, PoolSpec, PoolStatus, PortSpec, PortStatus, SubnetSpec, SubnetStatus,
        VolumeSpec, VolumeStatus,
    },
    segments::{Cell, Segments},
};
use velstra_cloud_store::{Accounted, TypedStore};

use crate::{Error, Result, scheduler::read};

/// Ports, subnets and networks, from the store the instances are in.
#[derive(Clone)]
pub(crate) struct Wires {
    ports: TypedStore<PortSpec, PortStatus>,
    subnets: TypedStore<SubnetSpec, SubnetStatus>,
    networks: TypedStore<NetworkSpec, NetworkStatus>,
}

/// What was read from them.
pub(crate) struct Found {
    ports: Accounted<PortSpec, PortStatus>,
    subnets: Accounted<SubnetSpec, SubnetStatus>,
    networks: Accounted<NetworkSpec, NetworkStatus>,
}

impl Wires {
    pub fn beside(instances: &TypedStore<InstanceSpec, InstanceStatus>) -> Self {
        Self {
            ports: instances.sibling("ports"),
            subnets: instances.sibling("subnets"),
            networks: instances.sibling("networks"),
        }
    }

    /// Read them, if one of these nodes is its guests' first hop. Everywhere else the
    /// answer cannot refuse anything, and a cell with a fabric pays nothing for it.
    ///
    /// A read that fails fails the pass, which is tried again: a guest that is sent
    /// somewhere blind may have no network there.
    pub async fn read_for<'n>(&self, nodes: impl IntoIterator<Item = &'n Node>) -> Result<Found> {
        let is_first_hop = |node: &Node| node.status.datapath == LOCAL_NETWORK_DATAPATH;
        if !nodes.into_iter().any(is_first_hop) {
            return Ok(Found {
                ports: nothing_read(),
                subnets: nothing_read(),
                networks: nothing_read(),
            });
        }
        Ok(Found {
            ports: self.ports.list_accounted().await?,
            subnets: self.subnets.list_accounted().await?,
            networks: self.networks.list_accounted().await?,
        })
    }
}

impl Found {
    /// The ranges of these guests. The migrations have to be read before them.
    pub fn segments<'a>(
        &'a self,
        migrations: &'a Accounted<MigrationSpec, MigrationStatus>,
        guests: &'a Accounted<InstanceSpec, InstanceStatus>,
        nodes: &'a [Node],
    ) -> Segments<'a> {
        Segments::of(&Cell {
            migrations: read(migrations),
            guests: read(guests),
            ports: read(&self.ports),
            subnets: read(&self.subnets),
            networks: read(&self.networks),
            nodes,
        })
    }
}

/// What this guest brings to a node. An error only when it is its own port, subnet or
/// network that cannot be read.
pub(crate) fn footprint_of(segments: &Segments<'_>, guest: &Instance) -> Result<Footprint> {
    segments.footprint_of(guest).map_err(|unread| {
        Error::Refused(format!(
            "{unread} cannot be read, so it is not known which range this guest brings"
        ))
    })
}

/// Attachments, volumes and pools, from the store the instances are in.
#[derive(Clone)]
pub(crate) struct Disks {
    attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
    volumes: TypedStore<VolumeSpec, VolumeStatus>,
    pools: TypedStore<PoolSpec, PoolStatus>,
}

/// What was read from them.
pub(crate) struct FoundDisks {
    attachments: Accounted<AttachmentSpec, AttachmentStatus>,
    volumes: Accounted<VolumeSpec, VolumeStatus>,
    pools: Accounted<PoolSpec, PoolStatus>,
}

impl Disks {
    pub fn beside(instances: &TypedStore<InstanceSpec, InstanceStatus>) -> Self {
        Self {
            attachments: instances.sibling("attachments"),
            volumes: instances.sibling("volumes"),
            pools: instances.sibling("pools"),
        }
    }

    pub async fn read(&self) -> Result<FoundDisks> {
        Ok(FoundDisks {
            attachments: self.attachments.list_accounted().await?,
            volumes: self.volumes.list_accounted().await?,
            pools: self.pools.list_accounted().await?,
        })
    }
}

impl FoundDisks {
    /// The volumes of this guest that only one node reaches, or the object that would
    /// say it and cannot be read.
    pub fn tied_or_unread(&self, guest: &Instance) -> std::result::Result<Vec<Tied>, String> {
        let attachments = read(&self.attachments);
        reach::tied(guest, attachments, read(&self.volumes), read(&self.pools))
    }

    /// The same where nothing is decided without it.
    pub fn tied(&self, guest: &Instance) -> Result<Vec<Tied>> {
        self.tied_or_unread(guest).map_err(|unread| {
            Error::Refused(format!(
                "{unread} cannot be read, so it is not known which nodes reach this guest's \
                 volumes"
            ))
        })
    }
}

fn nothing_read<S, T>() -> Accounted<S, T> {
    Accounted {
        objects: Vec::new(),
        unreadable: Vec::new(),
    }
}
