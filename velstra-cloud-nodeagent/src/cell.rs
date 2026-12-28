//! Where a node learns what it is supposed to be doing.
//!
//! Everything an agent reads about the cell goes through here, and there are two
//! ways to answer it.
//!
//! [`StoreCell`] reads the store directly. It is the simplest thing that works
//! and it is what this agent did from the beginning — but the store cannot
//! filter a range read by anything except a key prefix, and which node holds an
//! object is a *field*, not part of its key, because it changes when a guest
//! moves. So every agent reads every instance, port, attachment and migration in
//! the cell on every pass, and watches those collections unfiltered. A thousand
//! nodes are then a thousand watchers on one store, and every write is delivered
//! a thousand times. That, and not the store's own capacity, is what bounds a
//! cell.
//!
//! [`ApiCell`] asks the API for this node's share. The API holds one watch per
//! collection and serves every agent from it, so the store sees one watcher
//! however many nodes there are, and a node is handed its own objects rather
//! than the cell's.
//!
//! ## Reads here, writes in [`crate::sink`]
//!
//! This module is the *read* seam. The matching *write* seam is
//! [`crate::sink::StatusSink`]: a direct-store agent writes to the store and the
//! store judges a self-declared identity, while a `--api` agent reports through
//! [`ApiCell`] as its own token and the API authenticates it. The two were split
//! for a reason beyond scaling — reading through the API bounds a cell's watch
//! load, and writing through it is what makes `--api` a trust boundary rather
//! than a reader in front of a writer that still holds the operator's own store.
//!
//! ## Security groups
//!
//! A group's rules can name another group, and expanding that needs the
//! addresses of every port in it — which used to mean reading every port in the
//! cell. The API now computes that membership and puts it on the group
//! (`status.members`), so a node reads the groups, which are few, and its own
//! ports, which are its own. It never needs anybody else's port object, which is
//! also one fewer thing a compromised node can see.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use velstra_cloud_model::{
    migration::{Migration, MigrationSpec, MigrationStatus},
    resources::{
        Attachment, AttachmentSpec, AttachmentStatus, Image, ImageSpec, ImageStatus, Instance,
        InstanceSpec, InstanceStatus, Network, NetworkSpec, NetworkStatus, Observed, Port,
        PortSpec, PortStatus, Resource, Subnet, SubnetSpec, SubnetStatus,
    },
    security::{SecurityGroup, SecurityGroupSpec, SecurityGroupStatus},
    unread::Unread,
};
use velstra_cloud_store::{Store, TypedStore};

use crate::{
    host::{HostError, Result},
    listed::Listed,
};

/// One pass's worth of the cell, as a **pool** needs to see it.
///
/// The storage half of the same idea, and the same two implementations behind
/// it: read the store and get every volume and snapshot in the cell, or ask the
/// API and get the ones this pool holds or has been given.
#[async_trait]
pub trait PoolReader: Send + Sync + 'static {
    /// Changes are hints; the periodic reconciliation remains the fallback.
    async fn wake(&self) -> tokio::sync::mpsc::Receiver<()> {
        let (_, rx) = tokio::sync::mpsc::channel(1);
        rx
    }

    async fn volumes(&self) -> Result<Listed<velstra_cloud_model::resources::Volume>>;
    /// One volume as it is now, `None` if there is none of this name. Never answered
    /// from a list: it is asked because a list may be old. The same for the other two.
    async fn volume(&self, name: &str) -> Result<Option<velstra_cloud_model::resources::Volume>>;
    async fn snapshots(&self) -> Result<Listed<velstra_cloud_model::resources::Snapshot>>;
    async fn snapshot(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::Snapshot>>;
    /// The copies asked for, and the targets they go to.
    ///
    /// Two lists rather than one call per backup: a target is read once per
    /// pass however many copies point at it, and a pool with forty backups
    /// should not make forty reads to learn the same three paths.
    async fn backups(&self) -> Result<Listed<velstra_cloud_model::resources::Backup>>;
    async fn backup(&self, name: &str) -> Result<Option<velstra_cloud_model::resources::Backup>>;
    async fn backup_targets(&self) -> Result<Listed<velstra_cloud_model::resources::BackupTarget>>;

    /// The cell's images, for the one thing a storage backend cannot work out
    /// on its own: what an image is called on this machine's disk.
    ///
    /// A node files an image under its **digest** — the bytes have one
    /// identity and the names for them are many — and the digest lives on the
    /// object. Without this the backends guessed, each in a different
    /// spelling, and a volume from an image worked on one backend of three.
    ///
    /// The default is empty rather than an error: a pool that provisions
    /// blank volumes, restores and snapshots needs none of this, and a reader
    /// that has not been taught it should not stop those working.
    async fn images(&self) -> Result<Listed<velstra_cloud_model::resources::Image>> {
        Ok(Listed::default())
    }

    /// This pool's own object, or `None` if nobody registered it.
    ///
    /// Read through here rather than off a store handle for one reason, and it
    /// was found on a real machine: a pool agent talking to the API has no
    /// store at all. Reading its own object out of a placeholder answered "no
    /// such pool", the pass returned early — a pool nobody registered is not an
    /// agent's to invent — and the pool sat `unreported` on the board while its
    /// agent logged that it was running perfectly.
    async fn pool(&self, id: &str) -> Result<Option<velstra_cloud_model::resources::Pool>>;

    /// What this reads, for a log line at startup.
    fn describe(&self) -> String;
}

/// The store, read directly and unfiltered.
pub struct StorePool {
    volumes: TypedStore<
        velstra_cloud_model::resources::VolumeSpec,
        velstra_cloud_model::resources::VolumeStatus,
    >,
    snapshots: TypedStore<
        velstra_cloud_model::resources::SnapshotSpec,
        velstra_cloud_model::resources::SnapshotStatus,
    >,
    backups: TypedStore<
        velstra_cloud_model::backup::BackupSpec,
        velstra_cloud_model::backup::BackupStatus,
    >,
    pools: TypedStore<
        velstra_cloud_model::resources::PoolSpec,
        velstra_cloud_model::resources::PoolStatus,
    >,
    targets: TypedStore<
        velstra_cloud_model::backup::BackupTargetSpec,
        velstra_cloud_model::backup::BackupTargetStatus,
    >,
    images: TypedStore<
        velstra_cloud_model::resources::ImageSpec,
        velstra_cloud_model::resources::ImageStatus,
    >,
}

impl StorePool {
    pub fn new(store: std::sync::Arc<dyn Store>, cell: &str) -> Self {
        Self {
            volumes: TypedStore::new(store.clone(), cell, "volumes"),
            snapshots: TypedStore::new(store.clone(), cell, "snapshots"),
            backups: TypedStore::new(store.clone(), cell, "backups"),
            targets: TypedStore::new(store.clone(), cell, "backup-targets"),
            images: TypedStore::new(store.clone(), cell, "images"),
            pools: TypedStore::new(store, cell, "pools"),
        }
    }
}

#[async_trait]
impl PoolReader for StorePool {
    async fn wake(&self) -> tokio::sync::mpsc::Receiver<()> {
        let from = self.volumes.revision().await.ok();
        let mut streams = vec![
            self.volumes.watch(from),
            self.snapshots.watch(from),
            self.backups.watch(from),
        ];
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = tx.closed() => return,
                    event = futures_lite_select(&mut streams) => {
                        if event.is_none() { return; }
                        let _ = tx.try_send(());
                    }
                }
            }
        });
        rx
    }

    async fn volumes(&self) -> Result<Listed<velstra_cloud_model::resources::Volume>> {
        listed("volumes", &self.volumes).await
    }
    async fn volume(&self, name: &str) -> Result<Option<velstra_cloud_model::resources::Volume>> {
        self.volumes.get(name).await.map_err(|e| failed(name, e))
    }
    async fn snapshots(&self) -> Result<Listed<velstra_cloud_model::resources::Snapshot>> {
        listed("snapshots", &self.snapshots).await
    }
    async fn snapshot(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::Snapshot>> {
        self.snapshots.get(name).await.map_err(|e| failed(name, e))
    }
    async fn backups(&self) -> Result<Listed<velstra_cloud_model::resources::Backup>> {
        listed("backups", &self.backups).await
    }
    async fn backup(&self, name: &str) -> Result<Option<velstra_cloud_model::resources::Backup>> {
        self.backups.get(name).await.map_err(|e| failed(name, e))
    }
    async fn backup_targets(&self) -> Result<Listed<velstra_cloud_model::resources::BackupTarget>> {
        listed("backup targets", &self.targets).await
    }
    async fn images(&self) -> Result<Listed<velstra_cloud_model::resources::Image>> {
        listed("images", &self.images).await
    }
    async fn pool(&self, id: &str) -> Result<Option<velstra_cloud_model::resources::Pool>> {
        self.pools
            .get(&format!("pools/{id}"))
            .await
            .map_err(|e| failed("this pool's own object", e))
    }
    fn describe(&self) -> String {
        "the store, unfiltered: this pool reads every volume, snapshot and backup in the cell on \
         every pass"
            .to_string()
    }
}

/// One pass's worth of the cell, as this node needs to see it.
#[async_trait]
pub trait CellReader: Send + Sync + 'static {
    /// The instances this node holds or has been given.
    async fn instances(&self) -> Result<Listed<Instance>>;
    async fn attachments(&self) -> Result<Listed<Attachment>>;
    /// A migration receiver needs the source's boot attachment before ownership moves.
    async fn attachment(&self, name: &str) -> Result<Option<Attachment>> {
        one_of("attachments", self.attachments().await?, name)
    }
    /// Everything that is attached to a guest, also where the guest is another
    /// node's. An error if there may be more than could be read.
    async fn attachments_of(&self, instance: &str) -> Result<Vec<Attachment>> {
        of_guest(self.attachments().await?, instance)
    }

    async fn ports(&self) -> Result<Listed<Port>>;
    async fn port(&self, name: &str) -> Result<Option<Port>> {
        one_of("ports", self.ports().await?, name)
    }
    /// Migrations with this node at either end.
    async fn migrations(&self) -> Result<Listed<Migration>>;
    async fn migration(&self, name: &str) -> Result<Option<Migration>> {
        one_of("migrations", self.migrations().await?, name)
    }

    /// Every guest in the cell that has a name and an address, for the
    /// resolver this node runs.
    ///
    /// Separate from `instances`, which is deliberately only what this node
    /// holds: a name is only useful if the machine next door can use it, and
    /// widening `instances` to serve DNS would hand every node every tenant's
    /// specs. Three fields is what a resolver needs.
    ///
    /// A cell that cannot answer this is a cell whose guests resolve each
    /// other on one node and nothing else — so an empty answer is a real
    /// answer, and an error is a failure of the pass rather than of DNS.
    /// One of the cell's files, streamed to `dest`: what a node fetches when
    /// told what to run. A reader with no cell — the direct-store default —
    /// has nowhere to fetch from, and says so rather than guessing a URL.
    async fn download(&self, path: &str, dest: &std::path::Path) -> Result<()> {
        let _ = dest;
        Err(HostError::failed(format!(
            "this agent reads a store directly and has no cell to fetch {path} from"
        )))
    }

    async fn directory(&self) -> Result<Vec<crate::dns::Named>> {
        Ok(Vec::new())
    }

    /// Those its ports are in and those their rules admit, or all of the cell's:
    /// nobody owns one, and more of them than needed does no harm.
    async fn security_groups(&self) -> Result<Listed<SecurityGroup>>;

    /// The cell's load balancers, so a node knows which of its guests' ports
    /// something is sending traffic to — and therefore which are worth
    /// probing. A node that scanned its guests would be doing something nobody
    /// asked for, and slowly.
    ///
    /// Required, because a default could only answer "none".
    async fn load_balancers(
        &self,
    ) -> Result<Listed<velstra_cloud_model::loadbalancer::LoadBalancer>>;
    async fn subnets(&self) -> Result<Listed<Subnet>>;

    /// Consoles somebody has been granted into a guest on this node.
    ///
    /// A default rather than a required method: a cell whose reader is a test
    /// double, or an agent built before consoles existed, has none and needs
    /// none — an empty list means "nobody has asked for one", which refuses
    /// every attach, which is the safe answer.
    async fn console_sessions(
        &self,
    ) -> Result<Listed<velstra_cloud_model::resources::ConsoleSession>> {
        Ok(Listed::default())
    }
    /// One console session by name, or `None` if there is no such session.
    ///
    /// What an attach needs, and all it needs: the ticket names its session.
    /// Looking for it in a list is an answer that depends on how many other
    /// people have opened a console.
    async fn console_session(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::ConsoleSession>> {
        one_of("console-sessions", self.console_sessions().await?, name)
    }
    async fn networks(&self) -> Result<Listed<Network>>;
    /// One of the cell's PCI device classes by its id, or `None` if there is none.
    ///
    /// Asked for when a guest that names it starts, and by name: that a class is
    /// missing from a list may also mean that this node was not told of it.
    ///
    /// A default rather than a required method, so a reader need not grow a
    /// collection for it, and an error rather than `None`: "there is no such class"
    /// said by a reader that never looked sends somebody to define one that is there.
    async fn device_class(
        &self,
        _id: &str,
    ) -> Result<Option<velstra_cloud_model::resources::DeviceClass>> {
        Err(HostError::failed(
            "this agent has no way to read them from its cell",
        ))
    }

    /// The captures asked for on this node.
    ///
    /// A default method: a cell where nobody has ever made a template out of a
    /// guest needs no extra collection, and no reader has to grow one.
    async fn captures(&self) -> Result<Listed<velstra_cloud_model::resources::Capture>> {
        Ok(Listed::default())
    }

    /// The places copies are kept, so a capture knows where to write.
    async fn backup_targets(&self) -> Result<Listed<velstra_cloud_model::resources::BackupTarget>> {
        Ok(Listed::default())
    }

    /// The public addresses in this cell.
    ///
    /// Read because a routed one is an address the **guest** holds: the
    /// metadata this node serves has to contain it, or the guest comes up
    /// without the address the world is being told to send to. A default
    /// method, like the device classes, so a cell that hands out no public
    /// addresses needs no extra collection and no reader has to grow one.
    async fn floating_ips(&self) -> Result<Listed<velstra_cloud_model::resources::FloatingIp>> {
        Ok(Listed::default())
    }
    /// The BGP sessions the operator has written, cell-wide.
    ///
    /// A default method like the floating IPs: a cell that announces nothing
    /// needs no extra collection, and an empty list makes the whole pass a
    /// no-op on every machine.
    async fn bgp_peers(&self) -> Result<Listed<velstra_cloud_model::resources::BgpPeer>> {
        Ok(Listed::default())
    }
    /// The registered images, which is where an image's *source* lives.
    ///
    /// A node verifies an image against the sha256 in its own name, but the
    /// bytes have to come from somewhere, and that somewhere is a field on the
    /// Image object. Without this the node could check an image and never
    /// obtain one: `spec.source_url` was carried through the wire, shown in
    /// the console, and read by nothing.
    async fn images(&self) -> Result<Listed<Image>>;

    /// Every node in the cell, and the Ceph cluster if the cell has one.
    ///
    /// The host's guard reads where their consoles answer, and the Ceph pass what
    /// they report, because the decision a node makes about Ceph is a function of
    /// what *every* node reports. That is unusual here and it is the point: nothing
    /// hands a node its step, so a node works out whether the step is its own by
    /// computing the same answer everybody else computes, over the same facts.
    ///
    /// A cell with no Ceph cluster answers with an empty list on both, and the
    /// pass does nothing at all.
    async fn nodes(&self) -> Result<Listed<velstra_cloud_model::resources::Node>>;
    /// One node by id — this agent's own.
    ///
    /// Beside `nodes()` rather than derived from it, because they are different
    /// reads with different entitlements: the list says of the others no more than
    /// those two passes need; this is a machine asking for the object it reports on.
    async fn node(&self, id: &str) -> Result<Option<velstra_cloud_model::resources::Node>>;

    /// One instance by name, for the two questions a migration asks about a
    /// guest that is not in this node's own list: who owns it, and what is
    /// being brought here.
    ///
    /// Beside `instances()` for the same reason `node` is beside `nodes`, and
    /// with a sharper one behind it: those two reads were going to a store
    /// handle, which under `--api` is a placeholder that answers "no such
    /// object". On the source that reads as "this node has already let go" —
    /// the moment a migration exists, before the guest has moved anywhere.
    async fn instance(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::Instance>>;

    async fn ceph_clusters(&self) -> Result<Listed<velstra_cloud_model::ceph::CephCluster>>;

    /// Woken whenever something this node has business with changes.
    ///
    /// A plain "look again", never the change itself. Every pass is
    /// level-triggered and re-reads what it owns, so a missed wake-up costs
    /// latency until the next resync and nothing else — which is what lets this
    /// be an unreliable channel instead of a protocol.
    async fn wake(&self) -> tokio::sync::mpsc::Receiver<()>;

    /// What this reads, for a log line at startup. A node that is quietly
    /// reading the whole cell should say so.
    fn describe(&self) -> String;
}

/// How many wake-ups may queue before the loop is simply told "something
/// happened". Small on purpose: a pass answers all of them at once.
const WAKE_QUEUE: usize = 16;

/// The store, read directly and unfiltered.
pub struct StoreCell {
    node: String,
    instances: TypedStore<InstanceSpec, InstanceStatus>,
    attachments: TypedStore<AttachmentSpec, AttachmentStatus>,
    ports: TypedStore<PortSpec, PortStatus>,
    groups: TypedStore<SecurityGroupSpec, SecurityGroupStatus>,
    subnets: TypedStore<SubnetSpec, SubnetStatus>,
    networks: TypedStore<NetworkSpec, NetworkStatus>,
    console_sessions: TypedStore<
        velstra_cloud_model::console::ConsoleSessionSpec,
        velstra_cloud_model::console::ConsoleSessionStatus,
    >,
    images: TypedStore<ImageSpec, ImageStatus>,
    device_classes: TypedStore<
        velstra_cloud_model::pci::DeviceClassSpec,
        velstra_cloud_model::resources::DeviceClassStatus,
    >,
    floating_ips: TypedStore<
        velstra_cloud_model::resources::FloatingIpSpec,
        velstra_cloud_model::resources::FloatingIpStatus,
    >,
    load_balancers: TypedStore<
        velstra_cloud_model::loadbalancer::LoadBalancerSpec,
        velstra_cloud_model::loadbalancer::LoadBalancerStatus,
    >,
    bgp_peers: TypedStore<
        velstra_cloud_model::resources::BgpPeerSpec,
        velstra_cloud_model::resources::BgpPeerStatus,
    >,
    captures: TypedStore<
        velstra_cloud_model::capture::CaptureSpec,
        velstra_cloud_model::capture::CaptureStatus,
    >,
    backup_targets: TypedStore<
        velstra_cloud_model::backup::BackupTargetSpec,
        velstra_cloud_model::backup::BackupTargetStatus,
    >,
    migrations: TypedStore<MigrationSpec, MigrationStatus>,
    all_nodes: TypedStore<
        velstra_cloud_model::resources::NodeSpec,
        velstra_cloud_model::resources::NodeStatus,
    >,
    ceph_clusters: TypedStore<
        velstra_cloud_model::ceph::CephClusterSpec,
        velstra_cloud_model::ceph::CephClusterStatus,
    >,
}

impl StoreCell {
    pub fn new(store: std::sync::Arc<dyn Store>, cell: &str, node: &str) -> Self {
        Self {
            node: node.to_string(),
            instances: TypedStore::new(store.clone(), cell, "instances"),
            attachments: TypedStore::new(store.clone(), cell, "attachments"),
            ports: TypedStore::new(store.clone(), cell, "ports"),
            groups: TypedStore::new(store.clone(), cell, "security-groups"),
            all_nodes: TypedStore::new(store.clone(), cell, "nodes"),
            floating_ips: TypedStore::new(store.clone(), cell, "floatingips"),
            bgp_peers: TypedStore::new(store.clone(), cell, "bgp-peers"),
            load_balancers: TypedStore::new(store.clone(), cell, "load-balancers"),
            captures: TypedStore::new(store.clone(), cell, "captures"),
            backup_targets: TypedStore::new(store.clone(), cell, "backup-targets"),
            ceph_clusters: TypedStore::new(store.clone(), cell, "ceph-clusters"),
            subnets: TypedStore::new(store.clone(), cell, "subnets"),
            networks: TypedStore::new(store.clone(), cell, "networks"),
            console_sessions: TypedStore::new(store.clone(), cell, "console-sessions"),
            images: TypedStore::new(store.clone(), cell, "images"),
            device_classes: TypedStore::new(store.clone(), cell, "device-classes"),
            migrations: TypedStore::new(store, cell, "migrations"),
        }
    }
}

/// A whole collection out of the store, with what could not be read in it.
async fn listed<S, T>(what: &str, store: &TypedStore<S, T>) -> Result<Listed<Resource<S, T>>>
where
    S: Serialize + DeserializeOwned + PartialEq + Send + Sync,
    T: Serialize + DeserializeOwned + PartialEq + Observed + Send + Sync,
{
    let found = store.list_accounted().await.map_err(|e| failed(what, e))?;
    Ok(Listed::new(found.objects, found.unreadable))
}

/// The one object of that name in a list, for a reader that can only list.
///
/// An object that is there and could not be read is an error and not `None`:
/// `None` means there is no such object, and gets treated that way.
fn one_of<S, T>(
    what: &str,
    list: Listed<Resource<S, T>>,
    name: &str,
) -> Result<Option<Resource<S, T>>> {
    if list.leaves_out(name) {
        return Err(failed(
            what,
            format!("{name} is there and could not be read"),
        ));
    }
    Ok(list.into_iter().find(|r| r.meta.name.to_string() == name))
}

/// What is attached to one guest, out of a list.
pub(crate) fn of_guest(all: Listed<Attachment>, instance: &str) -> Result<Vec<Attachment>> {
    let may_be_its_own = |unread: &&Unread| unread.may_be("spec/instance", instance);
    if let Some(unread) = all.unreadable.iter().find(may_be_its_own) {
        return Err(failed(
            "attachments",
            format!("{unread} may be one of {instance} and could not be read"),
        ));
    }
    let is_its_own = |a: &Attachment| a.spec.instance == instance;
    Ok(all.items.into_iter().filter(is_its_own).collect())
}

fn failed(what: &str, e: impl std::fmt::Display) -> HostError {
    HostError::failed(format!("reading {what}: {e}"))
}

#[async_trait]
impl CellReader for StoreCell {
    /// The store has everything, so this reader can answer it directly.
    async fn directory(&self) -> Result<Vec<crate::dns::Named>> {
        let instances = self.instances().await?;
        let ports: std::collections::BTreeMap<String, velstra_cloud_model::resources::Port> = self
            .ports()
            .await?
            .into_iter()
            .map(|p| (p.meta.name.to_string(), p))
            .collect();
        Ok(crate::dns::names_in(&instances, &ports))
    }

    async fn instances(&self) -> Result<Listed<Instance>> {
        listed("instances", &self.instances).await
    }
    async fn attachments(&self) -> Result<Listed<Attachment>> {
        listed("attachments", &self.attachments).await
    }
    async fn ports(&self) -> Result<Listed<Port>> {
        listed("ports", &self.ports).await
    }
    async fn migrations(&self) -> Result<Listed<Migration>> {
        listed("migrations", &self.migrations).await
    }
    async fn attachment(&self, name: &str) -> Result<Option<Attachment>> {
        self.attachments
            .get(name)
            .await
            .map_err(|e| failed("attachments", e))
    }
    async fn port(&self, name: &str) -> Result<Option<Port>> {
        self.ports.get(name).await.map_err(|e| failed("ports", e))
    }
    async fn device_class(
        &self,
        id: &str,
    ) -> Result<Option<velstra_cloud_model::resources::DeviceClass>> {
        self.device_classes
            .get(&format!("device-classes/{id}"))
            .await
            .map_err(|e| failed("device classes", e))
    }
    async fn migration(&self, name: &str) -> Result<Option<Migration>> {
        self.migrations
            .get(name)
            .await
            .map_err(|e| failed("migrations", e))
    }
    async fn load_balancers(
        &self,
    ) -> Result<Listed<velstra_cloud_model::loadbalancer::LoadBalancer>> {
        listed("load balancers", &self.load_balancers).await
    }
    async fn security_groups(&self) -> Result<Listed<SecurityGroup>> {
        listed("security groups", &self.groups).await
    }
    async fn subnets(&self) -> Result<Listed<Subnet>> {
        listed("subnets", &self.subnets).await
    }
    async fn networks(&self) -> Result<Listed<Network>> {
        listed("networks", &self.networks).await
    }

    async fn console_sessions(
        &self,
    ) -> Result<Listed<velstra_cloud_model::resources::ConsoleSession>> {
        listed("console-sessions", &self.console_sessions).await
    }
    async fn console_session(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::ConsoleSession>> {
        self.console_sessions
            .get(name)
            .await
            .map_err(|e| failed("console-sessions", e))
    }
    async fn floating_ips(&self) -> Result<Listed<velstra_cloud_model::resources::FloatingIp>> {
        listed("floating ips", &self.floating_ips).await
    }

    async fn bgp_peers(&self) -> Result<Listed<velstra_cloud_model::resources::BgpPeer>> {
        listed("bgp peers", &self.bgp_peers).await
    }

    async fn captures(&self) -> Result<Listed<velstra_cloud_model::resources::Capture>> {
        listed("captures", &self.captures).await
    }

    async fn backup_targets(&self) -> Result<Listed<velstra_cloud_model::resources::BackupTarget>> {
        listed("backup targets", &self.backup_targets).await
    }

    async fn images(&self) -> Result<Listed<Image>> {
        listed("images", &self.images).await
    }
    async fn nodes(&self) -> Result<Listed<velstra_cloud_model::resources::Node>> {
        listed("nodes", &self.all_nodes).await
    }
    async fn node(&self, id: &str) -> Result<Option<velstra_cloud_model::resources::Node>> {
        self.all_nodes
            .get(&format!("nodes/{id}"))
            .await
            .map_err(|e| failed("nodes", e))
    }
    async fn instance(
        &self,
        name: &str,
    ) -> Result<Option<velstra_cloud_model::resources::Instance>> {
        self.instances
            .get(name)
            .await
            .map_err(|e| failed("instances", e))
    }
    async fn ceph_clusters(&self) -> Result<Listed<velstra_cloud_model::ceph::CephCluster>> {
        listed("ceph clusters", &self.ceph_clusters).await
    }

    async fn wake(&self) -> tokio::sync::mpsc::Receiver<()> {
        // Watch first, then let the caller list. The other order has a gap in it
        // exactly one change wide, and that change is invisible until the next
        // resync.
        let from = self.instances.revision().await.ok();
        let mut streams = vec![
            self.instances.watch(from),
            self.attachments.watch(from),
            self.ports.watch(from),
            self.migrations.watch(from),
        ];
        let (tx, rx) = tokio::sync::mpsc::channel(WAKE_QUEUE);
        let node = self.node.clone();
        tokio::spawn(async move {
            loop {
                let mut any = false;
                for stream in &mut streams {
                    while let Ok(event) = stream.try_recv() {
                        any |= concerns(&event, &node);
                    }
                }
                if any && tx.try_send(()).is_err() && tx.is_closed() {
                    return;
                }
                // Nothing queued: wait for whichever speaks first. Rebuilt each
                // time rather than held, because a `select!` over a Vec has to
                // borrow all of them and the loop above already drained what was
                // there.
                let next = futures_lite_select(&mut streams).await;
                match next {
                    Some(event) => {
                        if concerns(&event, &node) && tx.try_send(()).is_err() && tx.is_closed() {
                            return;
                        }
                    }
                    // Every stream ended. The store dropped this agent, and the
                    // resync timer is what carries it until a restart.
                    None => return,
                }
            }
        });
        rx
    }

    fn describe(&self) -> String {
        "the store, unfiltered: this node reads every instance, port, attachment \
         and migration in the cell on every pass"
            .to_string()
    }
}

/// Whichever stream speaks first, or `None` when all of them have ended.
async fn futures_lite_select(
    streams: &mut [tokio::sync::mpsc::Receiver<velstra_cloud_store::Event>],
) -> Option<velstra_cloud_store::Event> {
    // A hand-rolled select over a slice, because `tokio::select!` needs the
    // branches spelled out and the number of collections is a list, not a
    // literal.
    std::future::poll_fn(|cx| {
        let mut all_done = true;
        for stream in streams.iter_mut() {
            match stream.poll_recv(cx) {
                std::task::Poll::Ready(Some(event)) => {
                    return std::task::Poll::Ready(Some(event));
                }
                std::task::Poll::Ready(None) => {}
                std::task::Poll::Pending => all_done = false,
            }
        }
        if all_done {
            std::task::Poll::Ready(None)
        } else {
            std::task::Poll::Pending
        }
    })
    .await
}

/// Whether a stored change is about an object this node has anything to do with.
///
/// The same rule the API applies server-side, from the same function, so the two
/// cannot come to disagree — which they would exactly once, the moment an object
/// moved, and the symptom would be a guest running on a node that has stopped
/// being told about it.
fn concerns(event: &velstra_cloud_store::Event, node: &str) -> bool {
    let velstra_cloud_store::Event::Put(entry) = event else {
        // A delete carries no object to judge. It is also rare, and a needless
        // pass is cheap; guessing wrong the other way would strand an object.
        return true;
    };
    match serde_json::from_slice::<serde_json::Value>(&entry.value) {
        Ok(value) => velstra_cloud_model::assignment::concerns(&value, node),
        // Unreadable is not "not mine".
        Err(_) => true,
    }
}

/// Turn a list into a map by resource name, which is how every caller wants it.
pub fn by_name<T, F>(items: Vec<T>, name: F) -> BTreeMap<String, T>
where
    F: Fn(&T) -> String,
{
    items.into_iter().map(|item| (name(&item), item)).collect()
}
