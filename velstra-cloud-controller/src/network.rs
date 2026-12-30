//! Telling the fabric about a tenant network.
//!
//! A network is the one thing in this system that a node cannot state. It is a
//! cell-wide fact — a VNI, the subnet its ports are allocated from, the default
//! the firewall applies to them — and every node in the cell would otherwise be
//! asserting it at once, which is both a disagreement waiting to happen and a
//! load that grows with the cell: a thousand nodes restating a hundred networks
//! is a hundred thousand calls a pass, to say something that has not changed.
//!
//! So a controller says it, and leader election means exactly one process does.
//!
//! **Why this exists at all.** Nothing mirrored networks. The node agent called
//! `create_port` with a VNI the fabric had never been told about, and fabric
//! answered `unknown network vni` — so in a real cell the *first* port was
//! refused and no guest ever reached the network. It passed in tests because
//! the test declared the network itself; the fixture said so out loud
//! ("here the test plays that part, which is exactly the gap it documents") and
//! the gap stayed open. Tenant isolation was designed, tested, and not in force.

use std::sync::Arc;

use tracing::{info, warn};
use velstra_cloud_fabric::pb;
use velstra_cloud_model::{
    access::Writer,
    meta::{Condition, ConditionStatus, ResourceName, condition, set_condition},
    reconcile::{FinalizerStep, finalizer_step},
    resources::{
        FABRIC_RELEASE_FINALIZER, Network, NetworkSpec, NetworkStatus, Subnet, SubnetSpec,
        SubnetStatus,
    },
    unread::Told,
};
use velstra_cloud_store::TypedStore;

use crate::{
    Error, Related, Result,
    numbers::{self, NOT_ITS_OWN},
    runner::Reconciler,
    status::StatusWriter,
};

const WHO: &str = "network";

/// The condition this controller owns: whether this network is as programmed as
/// this cell can make it.
///
/// With a fabric that means the fabric has been told — the VNI, the range, the
/// default. Without one it means there was nothing to tell, which is a real
/// answer and not a pending one: a cell may deliberately run with no data plane
/// and let each node carry its own segment.
///
/// Both are `True`, and the **reason** says which. The alternative — staying
/// silent when there is no fabric — left every network at
/// `observedGeneration: 0` for ever, and everything downstream renders that as
/// "waiting".
const MIRRORED: &str = "Mirrored";
const NO_SUBNET: &str = "no subnet yet, so there is no range to allocate ports from";
/// What the fabric says itself goes to the log: it names objects that need not
/// be of this network's project.
const SUBNET_LEFT: &str = "the fabric still has another subnet under this network's number and \
     did not let go of it; an address of it may be in use, and the controller's log names it";
const NETWORK_LEFT: &str = "the fabric still has this network and did not let go of it; \
     something may be using it, and the controller's log names it";
const NOT_REACHED: &str = "the fabric cannot be reached, so an old subnet may still be there \
     under this network's number";

/// Why a network cannot be put on the fabric.
#[derive(Debug)]
struct Unmirrorable {
    why: String,
    /// Its own subnets. What the fabric has of them stays there.
    subnets: Vec<String>,
}

pub struct NetworkController {
    networks: TypedStore<NetworkSpec, NetworkStatus>,
    /// A network has no agent and never will — no machine owns a cell-wide
    /// fact — so the condition below goes through the narrow path that lets a
    /// controller write `status` on an object nobody holds. See
    /// [`crate::status`].
    say: StatusWriter<NetworkSpec, NetworkStatus>,
    subnets: TypedStore<SubnetSpec, SubnetStatus>,
    /// Where the fabric's orchestrator answers. `None` disables mirroring
    /// entirely, which is what a deployment with no fabric — a test cell, a
    /// developer's laptop — wants: the rest of the control plane works, and
    /// nothing pretends a data plane is being programmed.
    fabric: Option<Arc<str>>,
}

/// Whether a subnet can be one of this network's: they are in one project, or
/// both are the cell's.
fn is_of(network: &str, subnet: &ResourceName) -> bool {
    ResourceName::parse(network).is_ok_and(|network| network.project() == subnet.project())
}

impl NetworkController {
    /// The networks themselves are not held here: the runner reads them and
    /// hands each one to `reconcile`, so a second handle would be a second way
    /// to read the same objects at a different moment.
    pub fn new(
        store: Arc<dyn velstra_cloud_store::Store>,
        cell: &str,
        subnets: TypedStore<SubnetSpec, SubnetStatus>,
        fabric: Option<String>,
    ) -> Self {
        Self {
            networks: TypedStore::new(store.clone(), cell, "networks"),
            say: StatusWriter::new(store, cell, "networks", WHO),
            subnets,
            fabric: fabric.map(Arc::from),
        }
    }

    /// The one subnet this network's addresses come from, or why there isn't one.
    ///
    /// **A real mismatch between the two models, stated rather than papered
    /// over.** Fabric's network holds a single CIDR and validates every port's
    /// address against it (`ip is outside network N's subnet`); a cloud network
    /// holds subnets as separate objects and may have several. There is no
    /// faithful mirror of two subnets into one field.
    ///
    /// Widening to a supernet that contains both would make fabric accept
    /// addresses from neither — it would stop validating, quietly, and the first
    /// sign would be a port programmed onto the wrong segment. Mirroring the
    /// first would work for one subnet's ports and refuse the other's, with an
    /// error naming a subnet the operator never asked about. So a network with
    /// more than one subnet is **not mirrored**, and says so on itself.
    async fn subnet_for(&self, network: &str) -> Result<std::result::Result<Subnet, Unmirrorable>> {
        let read = self.subnets.list_accounted().await?;
        // "No subnet" takes the network off the fabric, and one that cannot be
        // read may be this network's. An error, so that nothing is taken away
        // and it is tried again; the other networks have nothing to do with it.
        let unread = read
            .unreadable
            .iter()
            .find(|s| match s.text("spec/network") {
                Told::Is(of) => of == network && s.is_beside(network),
                Told::Nothing => false,
                Told::Unknown => s.is_beside(network),
            });
        if let Some(subnet) = unread {
            return Err(Error::Refused(format!(
                "{subnet} may be this network's subnet and cannot be read; the network stays on \
                 the fabric as it is"
            )));
        }
        let mut found: Vec<Subnet> = read
            .objects
            .into_iter()
            .filter(|s| s.spec.network == network && is_of(network, &s.meta.name))
            .collect();
        found.sort_by_key(|s| s.meta.name.to_string());
        Ok(match found.len() {
            0 => Err(Unmirrorable {
                why: NO_SUBNET.into(),
                subnets: vec![],
            }),
            1 => Ok(found.remove(0)),
            n => Err(Unmirrorable {
                why: format!(
                    "{n} subnets ({}), and the fabric's network holds one range against which it \
                     checks every port's address; mirroring one of them would refuse the others' \
                     ports and widening to cover both would stop the check meaning anything",
                    found
                        .iter()
                        .map(|s| s.spec.cidr.clone())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                subnets: found.iter().map(|s| s.meta.name.to_string()).collect(),
            }),
        })
    }

    /// Say why this network is not on the fabric, and take away what is there
    /// under its number and is not of it: a subnet of its own that is gone, or
    /// one of a network that had the number too.
    async fn not_mirrored(
        &self,
        network: &Network,
        endpoint: &str,
        Unmirrorable { why, subnets }: Unmirrorable,
    ) -> Result<()> {
        let left = match velstra_cloud_fabric::connect(endpoint).await {
            Ok(mut client) => self.take_away(&mut client, network, &subnets).await.err(),
            Err(error) => {
                warn!(network = %network.meta.name, %error, "cannot reach the fabric for subnet cleanup");
                if subnets.is_empty() {
                    return Ok(());
                }
                let why = format!("{why}; {NOT_REACHED}");
                return self
                    .say(network, ConditionStatus::False, "Unmirrorable", &why)
                    .await;
            }
        };
        let (reason, message) = match left {
            Some(left) => ("CleanupFailed", format!("{left}; {why}")),
            None => ("Unmirrorable", why),
        };
        self.say(network, ConditionStatus::False, reason, &message)
            .await
    }

    /// The network goes too when it has no subnet at all. An error is what to
    /// say about what stayed.
    async fn take_away(
        &self,
        client: &mut velstra_cloud_fabric::Connected,
        network: &Network,
        keep: &[String],
    ) -> std::result::Result<(), &'static str> {
        let (name, vni) = (&network.meta.name, network.spec.vni);
        if let Err(error) = self.retire_stale_subnets(client, vni, keep).await {
            warn!(network = %name, %error, "the fabric kept an old subnet");
            return Err(SUBNET_LEFT);
        }
        if !keep.is_empty() {
            return Ok(());
        }
        let gone = client.remove_network(pb::RemoveNetworkRequest { vni });
        if let Err(error) = gone.await {
            warn!(network = %name, %error, "the fabric kept a network without a subnet");
            return Err(NETWORK_LEFT);
        }
        Ok(())
    }

    /// Reconcile Fabric's IPAM reservations with the Cloud subnets this VNI
    /// currently owns. A deleted Cloud subnet has no object left to run a
    /// deletion controller, so the network's related watch must retire it.
    async fn retire_stale_subnets(
        &self,
        client: &mut velstra_cloud_fabric::Connected,
        vni: u32,
        wanted: &[String],
    ) -> std::result::Result<(), Box<velstra_cloud_fabric::Status>> {
        let listed = client
            .list_subnets(pb::ListSubnetsRequest {})
            .await?
            .into_inner();
        for subnet in listed.subnets {
            if subnet.vni == vni && !wanted.contains(&subnet.id) {
                client
                    .remove_subnet(pb::RemoveSubnetRequest { id: subnet.id })
                    .await?;
            }
        }
        Ok(())
    }
}

impl Reconciler for NetworkController {
    type Spec = NetworkSpec;
    type Status = NetworkStatus;

    fn name(&self) -> &'static str {
        "network"
    }

    fn related(&self) -> Vec<Related> {
        // A network can be declared before its subnet. Wake that network as
        // soon as the subnet arrives or changes; otherwise its first
        // Unmirrorable result survives until the five-minute resync, even
        // though the operator has already supplied the missing range.
        vec![Related::of::<SubnetSpec, SubnetStatus>(
            self.subnets.prefix(),
            |subnet| vec![subnet.spec.network.clone()],
        )]
    }

    async fn reconcile(&self, name: &str, object: Option<&Network>) -> Result<()> {
        let Some(network) = object else {
            // A mirrored network cannot disappear before its finalizer has
            // released the corresponding Fabric state.
            return Ok(());
        };
        let Some(endpoint) = self.fabric.clone() else {
            if network.meta.is_deleting() && network.meta.has_finalizer(FABRIC_RELEASE_FINALIZER) {
                return self
                    .say(
                        network,
                        ConditionStatus::False,
                        "CleanupUnavailable",
                        "Fabric is not configured, so the mirrored network cannot be released yet",
                    )
                    .await;
            }
            // A cell with no fabric is a supported configuration, not an
            // unfinished one — the node carries the segment itself, as a first
            // hop. Saying nothing here left every network in such a cell at
            // `observedGeneration: 0` for ever, which every reader downstream
            // renders as "waiting": on a real cell that put each of them on the
            // operator's attention list beside the things that were actually
            // wrong.
            //
            // So it is said. `True`, because nothing is outstanding and nothing
            // is broken — and the message carries what a green tick would
            // otherwise hide: what a node that is its own first hop does and
            // does not do for this network. It used to say that nothing
            // separated its traffic from any other network's, which read as a
            // missing overlay and was in fact a node routing between every
            // tenant on it; the node now drops that, and the sentence says
            // where the separation stops instead.
            return self
                .say(
                    network,
                    ConditionStatus::True,
                    "NoFabric",
                    "this cell has no fabric, so there is nothing to mirror this network to. \
                     A node that is its guests' first hop (--local-network) carries the \
                     segment itself and drops traffic between it and any other network on \
                     that node, except to a routed floating IP; nothing carries it from one \
                     node to another.",
                )
                .await;
        };

        match finalizer_step(&network.meta, FABRIC_RELEASE_FINALIZER) {
            FinalizerStep::Add => {
                let mut next = network.clone();
                next.meta.add_finalizer(FABRIC_RELEASE_FINALIZER);
                self.networks
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                return Ok(());
            }
            FinalizerStep::Delete => {
                self.networks
                    .delete(name, network.meta.revision, &Writer::controller(WHO))
                    .await?;
                return Ok(());
            }
            FinalizerStep::Wait if network.meta.is_deleting() => {
                if !network.meta.has_finalizer(FABRIC_RELEASE_FINALIZER) {
                    return Ok(());
                }
                // The fabric's network of that number is not this one, so
                // there is nothing of it to take away.
                if self.is_another_ones_number(network).await? {
                    return self.let_go(network).await;
                }
                let mut client = match velstra_cloud_fabric::connect(&endpoint).await {
                    Ok(client) => client,
                    Err(error) => {
                        warn!(network = %name, %error, "waiting to release Fabric network");
                        return Ok(());
                    }
                };
                if let Err(error) = self
                    .retire_stale_subnets(&mut client, network.spec.vni, &[])
                    .await
                {
                    warn!(network = %name, %error, "waiting to release Fabric subnets");
                    return Ok(());
                }
                if let Err(error) = client
                    .remove_network(pb::RemoveNetworkRequest {
                        vni: network.spec.vni,
                    })
                    .await
                {
                    // Fabric rejects removal while ports or routed VRFs still
                    // reference this VNI. Keep the object visibly deleting and
                    // retry after those owners let go.
                    warn!(network = %name, %error, "waiting to release Fabric network");
                    return Ok(());
                }
                return self.let_go(network).await;
            }
            FinalizerStep::Wait => {}
        }

        if self.is_another_ones_number(network).await? {
            return self
                .say(network, ConditionStatus::False, "NumberTaken", NOT_ITS_OWN)
                .await;
        }

        let subnet = match self.subnet_for(name).await? {
            Ok(subnet) => subnet,
            Err(why) => return self.not_mirrored(network, &endpoint, why).await,
        };

        // Restated on every pass rather than created once. Fabric replaces a
        // network of the same VNI, so this converges after a fabric restart, a
        // controller failover, or a subnet that arrived late — none of which
        // leave anything to repair by hand.
        // No `..` here either, and this one really does drop something.
        let NetworkSpec {
            vni,
            // Not on the fabric's network at all. It reaches the guest instead,
            // through DHCP and the metadata service, which is where an MTU has
            // to arrive to have any effect — the fabric's own overlay sizing
            // comes from the *underlay* MTU each node reads off its interface.
            mtu: _,
            // The fabric has no notion of an external network and does not need
            // one: what "external" means is that the prefix on this network's
            // subnets is real, which is a fact about the world above the
            // fabric. What the fabric is told is the same VNI, subnet and
            // default action as for any other network.
            external: _,
            // The same: who announces an address is decided here and acted on
            // by whichever agent holds the port.
            announce: _,
            // A network on a host bridge is not on the fabric at all — its
            // guests are on the machine's own wire, and there is no overlay to
            // program. The node's datapath is what acts on it.
            host_bridge: _,
        } = &network.spec;
        let spec = pb::NetworkSpec {
            vni: *vni,
            name: name.to_string(),
            subnet: subnet.spec.cidr.clone(),
            // Deny by default, matching what the cloud tells fabric for a port's
            // own group. A network whose default were `pass` would let anything
            // the per-port groups had not thought of straight through.
            default_action: pb::Action::Drop as i32,
            // Said as well, although it follows from the line above.
            inbound_default: pb::InboundDefault::Drop as i32,
            drop_icmp: false,
            // A guest may choose its link-local address itself, as many systems do.
            strict_link_local: false,
        };
        // The subnet as an object of its own, not only as the network's range.
        //
        // The network's `subnet` field is what fabric validates a port's address
        // against; a fabric *Subnet* is what its IPAM allocates out of, and a
        // floating IP is allocated by id from one. Without this a floating IP
        // has no subnet to name and the whole collection is inert.
        //
        // Fabric's own pool is never drawn from — every address this control
        // plane hands out is decided here, by counting, and passed explicitly.
        // Declaring the gateway is still worth doing: it is the one address
        // fabric reserves itself, and it agrees with what this side reserves.
        //
        // The pattern has **no `..`**: adding a field to a cloud subnet is a
        // compile error here until somebody says whether the fabric needs it.
        // Two of them already do not, and the reasons are written down rather
        // than left as a silent omission — which is the shape that put a send
        // ceiling on a port and never applied it.
        let SubnetSpec {
            network: _,
            cidr,
            gateway,
            // Given to the guest by DHCP and the metadata service; the fabric
            // does not resolve anything on anyone's behalf.
            dns: _,
            // Honoured by this side's IPAM, which is the *only* allocator over
            // this range — the fabric is always handed an explicit address and
            // never picks one, so a reservation it does not know about cannot
            // be handed out by it. If that ever stops being true, this is the
            // line that has to change.
            reserved: _,
        } = &subnet.spec;
        let fabric_subnet = pb::SubnetSpec {
            id: subnet.meta.name.to_string(),
            vni: *vni,
            cidr: cidr.clone(),
            gateway: gateway.clone(),
            // Left to the CIDR: a pool this side does not use is a pool that
            // could only ever disagree with it.
            pool_start: String::new(),
            pool_end: String::new(),
            // The node agent answers DHCP, not the fabric.
            enable_dhcp: false,
        };
        match velstra_cloud_fabric::connect(&endpoint).await {
            Ok(mut client) => {
                if let Err(status) = self
                    .retire_stale_subnets(
                        &mut client,
                        *vni,
                        std::slice::from_ref(&fabric_subnet.id),
                    )
                    .await
                {
                    warn!(network = %name, error = %status, "the fabric could not retire an old subnet");
                    return self
                        .say(
                            network,
                            ConditionStatus::False,
                            "CleanupFailed",
                            SUBNET_LEFT,
                        )
                        .await;
                }
                match client.add_network(spec).await {
                    Ok(_) => match client.add_subnet(fabric_subnet).await {
                        Ok(_) => {
                            self.say(network, ConditionStatus::True, "Mirrored", "")
                                .await
                        }
                        Err(status) => {
                            warn!(network = %name, error = %status, "the fabric refused the subnet");
                            self.say(network, ConditionStatus::False, "Refused", status.message())
                                .await
                        }
                    },
                    Err(status) => {
                        warn!(network = %name, error = %status, "the fabric refused the network");
                        self.say(network, ConditionStatus::False, "Refused", status.message())
                            .await
                    }
                }
            }
            Err(e) => {
                // Unreachable is a wait, not a verdict: saying "Refused" here
                // would blame the network for the network being down.
                warn!(network = %name, error = %e, "cannot reach the fabric");
                Ok(())
            }
        }
    }
}

impl NetworkController {
    /// See [`velstra_cloud_model::numbers`].
    async fn is_another_ones_number(&self, network: &Network) -> Result<bool> {
        let numbers = numbers::read(&self.networks).await?;
        let whose = numbers.belongs_to(network);
        if let Some(whose) = whose {
            let vni = network.spec.vni;
            warn!(network = %network.meta.name, vni, %whose, "the number is another network's");
        }
        Ok(whose.is_some())
    }

    /// Nothing of a network that is being deleted is on the fabric any more.
    async fn let_go(&self, network: &Network) -> Result<()> {
        let mut next = network.clone();
        next.meta.remove_finalizer(FABRIC_RELEASE_FINALIZER);
        self.networks
            .update(&next, &Writer::controller(WHO))
            .await?;
        Ok(())
    }

    /// Record what happened on the network itself, and write only when it
    /// changed — a settled object must cost nothing.
    async fn say(
        &self,
        network: &Network,
        status: ConditionStatus,
        reason: &str,
        message: &str,
    ) -> Result<()> {
        let generation = network.meta.generation;
        let mut next = network.clone();
        let want = Condition::new(MIRRORED, status, reason, message, generation);
        // Written only when it changed. A settled network must cost nothing —
        // otherwise every resync of every network is a write, and the resync is
        // only affordable because a settled object writes nothing.
        if condition(&network.status.conditions, MIRRORED).is_some_and(|c| {
            c.status == want.status
                && c.reason == want.reason
                && c.message == want.message
                && c.observed_generation == generation
        }) {
            return Ok(());
        }
        set_condition(&mut next.status.conditions, want);
        next.status.observed_generation = generation;
        self.say.write(network, &next).await?;
        if status == ConditionStatus::True {
            info!(network = %network.meta.name, vni = network.spec.vni, "mirrored to the fabric");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        meta::{Meta, Placement, ResourceName},
        resources::Resource,
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;
    use crate::runner::{Changed, Wake};

    const CELL: &str = "cell-1";

    #[test]
    fn subnet_creation_wakes_its_network_without_waiting_for_resync() {
        let (store, _, subnets) = stores();
        let controller = NetworkController::new(store, CELL, subnets, None);
        let subnet = Resource::new(
            meta("projects/p1/subnets/blue-v4"),
            SubnetSpec {
                network: "projects/p1/networks/blue".into(),
                cidr: "10.20.0.0/24".into(),
                gateway: "10.20.0.1".into(),
                ..Default::default()
            },
            SubnetStatus::default(),
        );
        let bytes = serde_json::to_vec(&subnet).unwrap();
        let relation = controller.related().remove(0);
        assert_eq!(relation.prefix, "/cell-1/subnets/");
        assert_eq!(
            (relation.wake)(Changed {
                name: "projects/p1/subnets/blue-v4",
                value: Some(&bytes),
            }),
            Wake::These(vec!["projects/p1/networks/blue".into()]),
        );
    }

    fn stores() -> (
        Arc<dyn Store>,
        TypedStore<NetworkSpec, NetworkStatus>,
        TypedStore<SubnetSpec, SubnetStatus>,
    ) {
        let raw: Arc<dyn Store> = Arc::new(MemoryStore::new());
        (
            raw.clone(),
            TypedStore::new(raw.clone(), CELL, "networks"),
            TypedStore::new(raw, CELL, "subnets"),
        )
    }

    fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", CELL),
        )
    }

    async fn add_subnet(
        subnets: &TypedStore<SubnetSpec, SubnetStatus>,
        id: &str,
        network: &str,
        cidr: &str,
    ) {
        subnets
            .create(
                &Resource::new(
                    meta(&format!("projects/p1/subnets/{id}")),
                    SubnetSpec {
                        network: network.to_string(),
                        cidr: cidr.to_string(),
                        gateway: "10.0.0.1".into(),
                        dns: vec![],
                        reserved: vec![],
                    },
                    SubnetStatus::default(),
                ),
                &velstra_cloud_model::access::Writer::controller("network"),
            )
            .await
            .unwrap();
    }

    /// One subnet is the ordinary case, and its CIDR is what the fabric is told.
    #[tokio::test]
    async fn a_network_with_one_subnet_is_mirrored_with_that_range() {
        let (raw, _networks, subnets) = stores();
        add_subnet(&subnets, "s1", "projects/p1/networks/n1", "10.20.0.0/24").await;
        let c = NetworkController::new(raw, CELL, subnets, None);

        let picked = c
            .subnet_for("projects/p1/networks/n1")
            .await
            .unwrap()
            .expect("a network with one subnet was not mirrorable");
        assert_eq!(picked.spec.cidr, "10.20.0.0/24");
    }

    /// A subnet of another project that names this network is none of its own, and
    /// neither takes its range nor stands in the way of the one it has.
    #[tokio::test]
    async fn a_subnet_of_another_project_does_not_count() {
        let (raw, _networks, subnets) = stores();
        let network = "projects/p1/networks/n1";
        let theirs = SubnetSpec {
            network: network.into(),
            cidr: "10.99.0.0/24".into(),
            ..Default::default()
        };
        let named = meta("projects/p2/subnets/s");
        subnets
            .create(
                &Resource::new(named, theirs, SubnetStatus::default()),
                &velstra_cloud_model::access::Writer::controller("network"),
            )
            .await
            .unwrap();
        let c = NetworkController::new(raw, CELL, subnets.clone(), None);
        assert!(c.subnet_for(network).await.unwrap().is_err());

        add_subnet(&subnets, "s1", network, "10.20.0.0/24").await;
        let picked = c.subnet_for(network).await.unwrap().expect("its own one");
        assert_eq!(picked.spec.cidr, "10.20.0.0/24");
    }

    /// A network nobody has given a subnet yet is not an error to shout about —
    /// it is a thing to wait for, and the reason says which.
    #[tokio::test]
    async fn a_network_with_no_subnet_says_what_it_is_waiting_for() {
        let (raw, _networks, subnets) = stores();
        let c = NetworkController::new(raw, CELL, subnets, None);

        let why = c
            .subnet_for("projects/p1/networks/n1")
            .await
            .unwrap()
            .expect_err("a network with no subnet was mirrored anyway")
            .why;
        assert!(why.contains("no subnet"), "{why}");
    }

    /// Two subnets cannot be mirrored, and the refusal explains the mismatch
    /// rather than picking one.
    ///
    /// The fabric's network holds a single range and checks every port's address
    /// against it. Mirroring one of two would refuse the other's ports with an
    /// error naming a subnet the operator never asked about; widening to cover
    /// both would stop the check meaning anything. Neither is better than saying
    /// so.
    #[tokio::test]
    async fn a_network_with_two_subnets_is_refused_with_the_reason() {
        let (raw, _networks, subnets) = stores();
        add_subnet(&subnets, "s1", "projects/p1/networks/n1", "10.20.0.0/24").await;
        add_subnet(&subnets, "s2", "projects/p1/networks/n1", "10.21.0.0/24").await;
        let c = NetworkController::new(raw, CELL, subnets, None);

        let why = c
            .subnet_for("projects/p1/networks/n1")
            .await
            .unwrap()
            .expect_err("two subnets were mirrored into one range")
            .why;
        assert!(
            why.contains("10.20.0.0/24") && why.contains("10.21.0.0/24"),
            "{why}"
        );
        assert!(
            why.contains("refuse") || why.contains("check"),
            "the refusal does not say what would go wrong: {why}"
        );
    }

    /// Only this network's subnets count. A subnet of another network in the
    /// same project must not decide this one's range.
    #[tokio::test]
    async fn another_networks_subnet_is_not_counted() {
        let (raw, _networks, subnets) = stores();
        add_subnet(&subnets, "s1", "projects/p1/networks/n1", "10.20.0.0/24").await;
        add_subnet(&subnets, "s2", "projects/p1/networks/OTHER", "10.99.0.0/24").await;
        let c = NetworkController::new(raw, CELL, subnets, None);

        let picked = c
            .subnet_for("projects/p1/networks/n1")
            .await
            .unwrap()
            .expect("a network with one subnet was not mirrorable");
        assert_eq!(picked.spec.cidr, "10.20.0.0/24");
    }

    /// With no fabric configured, a reconcile is a no-op rather than a failure.
    ///
    /// A cell with no data plane is a real arrangement — a test cell, a
    /// developer's laptop — and the control plane working there is the point.
    /// What must not happen is a network that claims to be mirrored.
    #[tokio::test]
    async fn with_no_fabric_nothing_is_mirrored_and_nothing_claims_to_be() {
        let (raw, networks, subnets) = stores();
        let network = Resource::new(
            meta("projects/p1/networks/n1"),
            NetworkSpec {
                host_bridge: String::new(),
                vni: 5001,
                mtu: 1500,
                external: false,
                announce: Default::default(),
            },
            NetworkStatus::default(),
        );
        networks
            .create(
                &network,
                &velstra_cloud_model::access::Writer::controller("network"),
            )
            .await
            .unwrap();
        let c = NetworkController::new(raw, CELL, subnets, None);

        // As the runner hands it over: read back, so the write below is against
        // what is actually stored.
        let stored = networks
            .get("projects/p1/networks/n1")
            .await
            .unwrap()
            .unwrap();
        c.reconcile("projects/p1/networks/n1", Some(&stored))
            .await
            .expect("a cell with no fabric must still reconcile");

        let after = networks
            .get("projects/p1/networks/n1")
            .await
            .unwrap()
            .unwrap();
        // It says so, rather than saying nothing. Silence here left every
        // network in a fabric-less cell reading as "waiting" for ever, on the
        // one screen an operator uses to find what is wrong.
        let said = condition(&after.status.conditions, MIRRORED)
            .expect("a network with no fabric still says where it stands");
        assert_eq!(said.status, ConditionStatus::True);
        assert_eq!(said.reason, "NoFabric");
        // And the sentence carries what a green tick would otherwise hide:
        // where the node's separation stops. Not "nothing separates": a node
        // that is its own first hop drops traffic between two networks, and
        // the old sentence read as an admission that it routed it.
        assert!(
            said.message
                .contains("drops traffic between it and any other network"),
            "the message has to say what the node separates: {}",
            said.message
        );
        assert!(
            said.message
                .contains("nothing carries it from one node to another"),
            "the message has to say where the separation stops: {}",
            said.message
        );
        assert!(
            !said.message.contains("nothing separates"),
            "{}",
            said.message
        );
    }

    /// Two networks with one number, whoever stored the second: the fabric is
    /// told about the first only, and keeps it when the second goes.
    ///
    /// Nothing answers at the fabric's address here, so what is said and what is
    /// let go of was decided before anybody asked there.
    #[tokio::test]
    async fn a_network_with_anothers_number_is_not_mirrored_and_takes_nothing_away() {
        const FIRST: &str = "projects/p1/networks/first";
        const SECOND: &str = "projects/p2/networks/second";
        let (raw, networks, subnets) = stores();
        let writer = Writer::controller("network");
        for (since, name) in [FIRST, SECOND].into_iter().enumerate() {
            let spec = NetworkSpec {
                vni: 5001,
                ..Default::default()
            };
            let mut network = Resource::new(meta(name), spec, NetworkStatus::default());
            network.meta.created_at = velstra_cloud_model::meta::Timestamp(since as u64);
            network.meta.add_finalizer(FABRIC_RELEASE_FINALIZER);
            networks.create(&network, &writer).await.unwrap();
        }
        let fabric = Some("http://127.0.0.1:1".to_string());
        let c = NetworkController::new(raw, CELL, subnets, fabric);
        let read = |name: &'static str| {
            let networks = &networks;
            async move { networks.get(name).await.unwrap() }
        };
        for name in [FIRST, SECOND] {
            c.reconcile(name, read(name).await.as_ref()).await.unwrap();
        }
        let first = read(FIRST).await.unwrap();
        assert!(condition(&first.status.conditions, MIRRORED).is_none());
        let mut second = read(SECOND).await.unwrap();
        let said = condition(&second.status.conditions, MIRRORED).unwrap();
        assert_eq!(said.status, ConditionStatus::False);
        assert_eq!(said.reason, "NumberTaken");
        assert!(!said.message.contains(FIRST), "{}", said.message);

        second.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
        networks.update(&second, &writer).await.unwrap();
        c.reconcile(SECOND, read(SECOND).await.as_ref())
            .await
            .unwrap();
        let second = read(SECOND).await.unwrap();
        assert!(!second.meta.has_finalizer(FABRIC_RELEASE_FINALIZER));
    }
}
