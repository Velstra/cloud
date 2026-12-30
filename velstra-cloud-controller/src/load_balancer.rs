//! Load balancers: a VIP, and the fabric services that answer on it.
//!
//! Three facts have to line up, and each is stated by exactly one thing:
//!
//! 1. **Which address.** Decided here, by the same counting the ports and the
//!    floating IPs use — [`velstra_cloud_model::ipam::assign_vip`] — because
//!    one range must have one allocator. Written into `spec`, so a person can
//!    pin it.
//! 2. **What the fabric holds.** One load-balanced service per listener, under
//!    an id derived from the resource name ([`service_id`]), so a failover
//!    re-derives rather than remembers and a teardown can find its services
//!    with nothing but the name.
//! 3. **Who is in the pool.** `spec.members` names ports; the fabric wants its
//!    own port ids. The mapping is resolved on every pass and **refused rather
//!    than thinned**: a pool programmed with three of its four members looks
//!    balanced and quietly drops a quarter of nothing — it sends every fourth
//!    connection's worth of load to machines that were never told, and nothing
//!    anywhere says so. Waiting costs a reconcile; guessing costs a debugging
//!    session. (The router learned this exact lesson with its networks.)
//!
//! **Why there is a finalizer.** A floating IP holds one because the fabric id
//! it needs to release lives on the record; here the ids are derived, so the
//! release *could* run after the record is gone — but only if this process
//! sees the delete event. A controller that was down for the window would
//! leave a VIP answering forever, with no object left to say it exists. The
//! guard makes the teardown a fact on the object instead of a race with the
//! watch.

use std::sync::Arc;

use tracing::{info, warn};
use velstra_cloud_fabric::pb;
use velstra_cloud_model::{
    access::Writer,
    ipam::{assign_vip, unaddressable_condition},
    loadbalancer::{
        FabricMember, FabricService, LoadBalancer, LoadBalancerSpec, LoadBalancerStatus,
        MirrorAction, ObservedListener, Protocol, desired_services, mirror_actions,
        observed_listeners, owns_service, validate_listeners,
    },
    meta::{Condition, ConditionStatus, condition, set_condition},
    reconcile::{FinalizerStep, finalizer_step},
    references::{NOT_OF_THIS_PROJECT, Stranger},
    resources::{
        FABRIC_RELEASE_FINALIZER, NetworkSpec, NetworkStatus, Node, Port, PortSpec, PortStatus,
        SubnetSpec, SubnetStatus,
    },
    unread::Told,
};
use velstra_cloud_store::{Accounted, TypedStore};

use crate::{
    Result,
    address::{NOT_ALLOWED, beside_unread, not_for_a_project},
    numbers::{self, NOT_ITS_OWN},
    runner::Reconciler,
    status::StatusWriter,
};

const WHO: &str = "load-balancer";

/// The reason a balancer carries when none of its members has an address of a guest.
const NO_MEMBER_ALLOWED: &str = "MembersNotAllowed";

/// The members of a balancer, as far as the fabric gets them.
#[derive(Debug, Default)]
struct Pool {
    /// Each one's fabric port id, and what the node holding it saw answer.
    ids: Vec<(String, Vec<u32>)>,
    /// The ports whose address is not one a guest may have.
    left_out: Vec<String>,
}

impl Pool {
    /// Which they are, for the balancer. Why is for the log: it may be an address of a
    /// machine.
    fn said(&self) -> Option<String> {
        (!self.left_out.is_empty()).then(|| {
            format!(
                "left out of the pool, because its address is not one a guest may have: {}. \
                 Give it another address",
                self.left_out.join(", ")
            )
        })
    }
}

/// The condition this controller owns: whether the fabric answers on the VIP
/// as asked.
const READY: &str = "Ready";

pub struct LoadBalancerController {
    /// Written, for the VIP and the finalizer — a controller writing `spec`
    /// and metadata is the ordinary half of the split.
    balancers: TypedStore<LoadBalancerSpec, LoadBalancerStatus>,
    /// Written, for everything this controller observed. A load balancer has
    /// no agent: balancing happens on whichever host the packet arrives at.
    say: StatusWriter<LoadBalancerSpec, LoadBalancerStatus>,
    networks: TypedStore<NetworkSpec, NetworkStatus>,
    subnets: TypedStore<SubnetSpec, SubnetStatus>,
    ports: TypedStore<PortSpec, PortStatus>,
    /// Read for one question: which nodes are answering for a balancer on a
    /// cell that has no fabric. Each node says so on its own status, and this
    /// is where those reports are added up — an aggregate is not a fact
    /// anybody owns.
    nodes: TypedStore<
        velstra_cloud_model::resources::NodeSpec,
        velstra_cloud_model::resources::NodeStatus,
    >,
    floating: TypedStore<
        velstra_cloud_model::resources::FloatingIpSpec,
        velstra_cloud_model::resources::FloatingIpStatus,
    >,
    fabric: Option<Arc<str>>,
}

impl LoadBalancerController {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<dyn velstra_cloud_store::Store>,
        cell: &str,
        balancers: TypedStore<LoadBalancerSpec, LoadBalancerStatus>,
        networks: TypedStore<NetworkSpec, NetworkStatus>,
        subnets: TypedStore<SubnetSpec, SubnetStatus>,
        ports: TypedStore<PortSpec, PortStatus>,
        nodes: TypedStore<
            velstra_cloud_model::resources::NodeSpec,
            velstra_cloud_model::resources::NodeStatus,
        >,
        floating: TypedStore<
            velstra_cloud_model::resources::FloatingIpSpec,
            velstra_cloud_model::resources::FloatingIpStatus,
        >,
        fabric: Option<String>,
    ) -> Self {
        Self {
            balancers,
            say: StatusWriter::new(store, cell, "load-balancers", WHO),
            networks,
            subnets,
            ports,
            nodes,
            floating,
            fabric: fabric.map(Arc::from),
        }
    }

    /// Give this load balancer its VIP if it has none.
    ///
    /// Returns whether the pass is over — a write bumps the generation and the
    /// queue hands the object back, and a refusal was said on the object.
    async fn address(&self, lb: &LoadBalancer) -> Result<bool> {
        if lb.spec.vip.is_some() {
            return Ok(false);
        }
        // Read before counting, committed against below: see
        // [`crate::address`] for the race this closes.
        let range = self.balancers.ipam_admission(&lb.spec.subnet).await?;
        let subnet = self.subnets.get(&lb.spec.subnet).await?;
        let ports = self.ports.list_accounted().await?;
        let floating = self.floating.list_accounted().await?;
        let others = self.balancers.list_accounted().await?;
        let subnet = subnet
            .map(|subnet| beside_unread(&subnet, &ports, &floating, &others))
            .transpose()?;
        match assign_vip(
            lb,
            subnet.as_ref(),
            &ports.objects,
            &floating.objects,
            &others.objects,
        ) {
            Ok(None) => Ok(false),
            Ok(Some(vip)) => {
                let mut next = lb.clone();
                next.spec.vip = Some(vip.clone());
                // The spec moved, so the generation moves with it — the store
                // refuses a spec change that forgot.
                next.meta.generation += 1;
                self.balancers
                    .clone()
                    .with_admission(Some(range))
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                info!(load_balancer = %lb.meta.name, %vip, "gave a load balancer its address");
                Ok(true)
            }
            Err(why) => {
                // The same words a port and a floating IP get for the same
                // three situations, so an operator reads one vocabulary.
                let want = unaddressable_condition(&why, lb.meta.generation);
                let mut next = lb.clone();
                set_condition(&mut next.status.conditions, want);
                next.status.observed_generation = lb.meta.generation;
                if next.status != lb.status {
                    self.say.write(lb, &next).await?;
                }
                Ok(true)
            }
        }
    }

    /// The pool, resolved to the fabric's own port ids — or why it cannot be
    /// yet. One fabric id per member, order preserved; a member that resolves
    /// to nothing stops the whole pool, loudly, for the reason in the module
    /// doc.
    /// Each member's fabric port id, and what the node holding it saw answer.
    ///
    /// The health comes along because the same read already has the Port: the
    /// node that owns it writes there which of the listener ports accepted a
    /// connection, and the balancer leaves the rest out. See
    /// [`velstra_cloud_model::loadbalancer::serving`] — it fails open.
    async fn resolve_members(
        &self,
        fabric_ports: &[pb::PortInfo],
        nodes: &[Node],
        members: &[String],
    ) -> Result<std::result::Result<Pool, String>> {
        let mut pool = Pool::default();
        let mut waiting = Vec::new();
        for name in members {
            let Some(port) = self.ports.get(name).await? else {
                waiting.push(format!("{name} does not exist"));
                continue;
            };
            // It is not waited for: the others go on without it.
            if !self.is_a_guests(name, &port, nodes).await? {
                pool.left_out.push(name.clone());
                continue;
            }
            // Matched on `(tap, host)`, like every other lookup into the
            // fabric's ports: a tap name is deliberately identical on every
            // node, so the name alone would find a different guest's port.
            let (Some(tap), Some(node)) = (
                port.status.tap_device.as_deref(),
                port.status.node.as_deref(),
            ) else {
                waiting.push(format!("{name} is not on a node yet"));
                continue;
            };
            let host = node.strip_prefix("nodes/").unwrap_or(node);
            match fabric_ports.iter().find(|p| p.tap == tap && p.host == host) {
                Some(p) => pool.ids.push((p.id.clone(), port.status.answering.clone())),
                None => waiting.push(format!(
                    "{name} is placed on {host} but the fabric has no port for it yet"
                )),
            }
        }
        if !waiting.is_empty() {
            return Ok(Err(format!(
                "waiting for the whole pool: {}. A pool programmed without some of its members \
                 would look balanced and silently leave them out",
                waiting.join("; ")
            )));
        }
        Ok(Ok(pool))
    }

    /// Whether a member has an address a guest may have. Judged again, because its subnet
    /// and the machines of the cell change after it was named.
    async fn is_a_guests(&self, name: &str, port: &Port, nodes: &[Node]) -> Result<bool> {
        let Some(address) = port.spec.address.as_deref() else {
            return Ok(true);
        };
        let subnet = self.subnets.get(&port.spec.subnet).await?;
        let subnet = (port.spec.subnet.as_str(), subnet.as_ref());
        let why = not_for_a_project(address, subnet, nodes);
        if let Some(why) = &why {
            warn!(member = %name, %why, "left out of the pool");
        }
        Ok(why.is_none())
    }

    /// The members no node leads to, on a cell where the nodes balance themselves.
    async fn left_out(&self, members: &[String], nodes: &[Node]) -> Result<Pool> {
        let mut pool = Pool::default();
        for name in members {
            if let Some(port) = self.ports.get(name).await?
                && !self.is_a_guests(name, &port, nodes).await?
            {
                pool.left_out.push(name.clone());
            }
        }
        Ok(pool)
    }

    /// The services the fabric holds, read back as the model speaks them.
    ///
    /// Only this load balancer's own, and split honestly: a held service whose
    /// protocol this model cannot name (nothing here ever writes one) comes
    /// back in the second list, to be removed rather than compared wrongly.
    async fn held(
        &self,
        client: &mut velstra_cloud_fabric::Connected,
        name: &str,
    ) -> std::result::Result<(Vec<FabricService>, Vec<String>), Box<velstra_cloud_fabric::Status>>
    {
        let mut held = Vec::new();
        let mut alien = Vec::new();
        for s in client
            .list_load_balancers(pb::ListLoadBalancersRequest {})
            .await
            .map_err(Box::new)?
            .into_inner()
            .load_balancers
        {
            if !owns_service(name, &s.id) {
                continue;
            }
            let protocol = match pb::Proto::try_from(s.proto) {
                Ok(pb::Proto::Tcp) => Protocol::Tcp,
                Ok(pb::Proto::Udp) => Protocol::Udp,
                _ => {
                    alien.push(s.id);
                    continue;
                }
            };
            held.push(FabricService {
                id: s.id,
                vni: s.vni,
                vip: s.vip,
                protocol,
                port: s.port as u16,
                members: s
                    .members
                    .into_iter()
                    .map(|m| FabricMember {
                        port_id: m.port_id,
                        port: m.port as u16,
                        // Exactly what the fabric said, absence included: a
                        // fabric older than the field says nothing, and
                        // `same_service` leaves it out of the comparison rather
                        // than reading it as "not draining" and rebuilding this
                        // service on every pass.
                        draining: m.draining,
                    })
                    .collect(),
                client_affinity: s.client_affinity,
            });
        }
        Ok((held, alien))
    }

    /// Hand every service back to the fabric — the teardown half.
    async fn release(&self, name: &str) -> std::result::Result<(), String> {
        let Some(endpoint) = self.fabric.clone() else {
            // A cell with no fabric never programmed anything either. Refusing
            // to let the object go would pin every load balancer in such a
            // cell forever.
            return Ok(());
        };
        let mut client = velstra_cloud_fabric::connect_up_to_date(&endpoint)
            .await
            .map_err(|e| e.to_string())?;
        let (held, alien) = self
            .held(&mut client, name)
            .await
            .map_err(|e| e.to_string())?;
        for id in held.into_iter().map(|s| s.id).chain(alien) {
            client
                .remove_load_balancer(pb::RemoveLoadBalancerRequest { id })
                .await
                .map_err(|e| e.message().to_string())?;
        }
        Ok(())
    }

    /// One fabric service, in the fabric's spelling.
    fn to_fabric(service: &FabricService) -> pb::LoadBalancerSpec {
        pb::LoadBalancerSpec {
            id: service.id.clone(),
            vni: service.vni,
            vip: service.vip.clone(),
            port: service.port as u32,
            proto: match service.protocol {
                Protocol::Tcp => pb::Proto::Tcp,
                Protocol::Udp => pb::Proto::Udp,
            } as i32,
            members: service
                .members
                .iter()
                .map(|m| pb::LbMember {
                    port_id: m.port_id.clone(),
                    port: m.port as u32,
                    draining: Some(m.draining.unwrap_or(false)),
                })
                .collect(),
            client_affinity: Some(service.client_affinity.unwrap_or(false)),
        }
    }
}

/// The nodes that say they answer for this balancer, and the ones that may and
/// cannot be read well enough to say.
fn serving_on(
    name: &str,
    nodes: &Accounted<
        velstra_cloud_model::resources::NodeSpec,
        velstra_cloud_model::resources::NodeStatus,
    >,
) -> (Vec<String>, Vec<String>) {
    let mut serving = velstra_cloud_model::resources::nodes_serving(name, &nodes.objects);
    let mut silent = Vec::new();
    for node in &nodes.unreadable {
        match node.texts("status/balancers") {
            Told::Is(held) if held.contains(&name) => {
                let id = node.name.rsplit('/').next().unwrap_or(&node.name);
                serving.push(id.to_string());
            }
            Told::Is(_) | Told::Nothing => {}
            Told::Unknown => silent.push(node.name.clone()),
        }
    }
    (serving, silent)
}

impl Reconciler for LoadBalancerController {
    type Spec = LoadBalancerSpec;
    type Status = LoadBalancerStatus;

    async fn take_off(&self, lb: &LoadBalancer, stranger: &Stranger) -> Result<()> {
        if let Err(error) = self.release(&lb.meta.name.to_string()).await {
            warn!(load_balancer = %lb.meta.name, %error, "cannot take back the services yet");
            return Ok(());
        }
        let nothing = Some((String::new(), Vec::new()));
        let (no, why) = (ConditionStatus::False, stranger.to_string());
        self.settle(lb, no, NOT_OF_THIS_PROJECT, &why, nothing)
            .await
    }

    fn name(&self) -> &'static str {
        "load-balancer"
    }

    async fn reconcile(&self, name: &str, object: Option<&LoadBalancer>) -> Result<()> {
        let Some(lb) = object else {
            // Gone, and gone properly: the finalizer below means the fabric
            // had already let every service go before the record could
            // disappear.
            return Ok(());
        };

        // The guard goes on before anything is programmed, and comes off only
        // after the fabric has let go. See the module doc for why a derived id
        // is not enough on its own.
        match finalizer_step(&lb.meta, FABRIC_RELEASE_FINALIZER) {
            FinalizerStep::Add => {
                let mut next = lb.clone();
                next.meta.add_finalizer(FABRIC_RELEASE_FINALIZER);
                self.balancers
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                return Ok(());
            }
            // The last guard is off; the removal is this controller's to make.
            // Returning here left every deleted balancer on the board for good.
            FinalizerStep::Delete => {
                self.balancers
                    .delete(name, lb.meta.revision, &Writer::controller(WHO))
                    .await?;
                info!(load_balancer = %name, "gone");
                return Ok(());
            }
            FinalizerStep::Wait if lb.meta.is_deleting() => {
                if !lb.meta.has_finalizer(FABRIC_RELEASE_FINALIZER) {
                    // Somebody else's guard; this one is already released.
                    return Ok(());
                }
                if let Err(why) = self.release(name).await {
                    warn!(load_balancer = %name, error = %why, "cannot release the services yet");
                    return Ok(());
                }
                let mut next = lb.clone();
                next.meta.remove_finalizer(FABRIC_RELEASE_FINALIZER);
                self.balancers
                    .update(&next, &Writer::controller(WHO))
                    .await?;
                info!(load_balancer = %name, "the fabric let the services go; the guard is off");
                return Ok(());
            }
            FinalizerStep::Wait => {}
        }

        // No `..`: every field of a load balancer is acted on below, and a new
        // one is a compile error here until somebody says how.
        let LoadBalancerSpec {
            network: _,   // resolved to a VNI below
            subnet: _,    // where the VIP comes from — used by `address`
            vip: _,       // the address itself — decided by `address`
            listeners: _, // one fabric service each, below
            members: _,   // resolved to fabric port ids below
            // Resolved to fabric port ids alongside the members, and handed to
            // `desired_services`, which marks those members rather than
            // dropping them — a draining member the fabric stopped knowing
            // about is one whose connections have nothing holding them.
            draining: _,
            // Carried onto each fabric service; the data plane hashes the
            // client's address alone when it is set.
            session_affinity: _,
        } = &lb.spec;

        // The address first, and always: a cell with no fabric still decides
        // it, so an operator sees what they will get before any data plane
        // exists.
        if self.address(lb).await? {
            return Ok(());
        }
        let Some(vip) = lb.spec.vip.clone() else {
            return Ok(());
        };

        // An address nobody may have is answered for nowhere, and one that was
        // programmed before is taken back.
        let subnet = self.subnets.get(&lb.spec.subnet).await?;
        let nodes = self.nodes.list_accounted().await?.objects;
        if let Some(why) = not_for_a_project(&vip, (&lb.spec.subnet, subnet.as_ref()), &nodes) {
            if let Err(why) = self.release(name).await {
                warn!(load_balancer = %name, error = %why, "cannot take back the services yet");
                return Ok(());
            }
            let nothing = Some((String::new(), Vec::new()));
            return self
                .settle(lb, ConditionStatus::False, NOT_ALLOWED, &why, nothing)
                .await;
        }

        // Refused at the API too; checked again here for an object written by
        // an older version of this software. Belt to that brace.
        if let Err(why) = validate_listeners(&lb.spec.listeners) {
            return self
                .settle(
                    lb,
                    ConditionStatus::False,
                    "Invalid",
                    &why.to_string(),
                    None,
                )
                .await;
        }
        if lb.spec.listeners.is_empty() {
            return self
                .settle(
                    lb,
                    ConditionStatus::False,
                    "Incomplete",
                    "no listeners, so there is no port to answer on; add at least one",
                    None,
                )
                .await;
        }

        let Some(endpoint) = self.fabric.clone() else {
            // No fabric — but that is no longer the end of it. On the local
            // datapath each node answers for the balancers whose members it
            // carries, in userspace, and says so on its own status. Nobody owns
            // a balancer's status, so this is where those reports are added up.
            let (serving, silent) = match self.nodes.list_accounted().await {
                Ok(nodes) => serving_on(name, &nodes),
                Err(e) => {
                    warn!(load_balancer = %name, error = %e, "cannot read the nodes");
                    return Ok(());
                }
            };
            if serving.is_empty() && !silent.is_empty() {
                // One of these may be the one that answers. What was last said
                // of this balancer stands until it can be read.
                warn!(
                    load_balancer = %name,
                    nodes = %silent.join(", "),
                    "nobody says it answers for this address, and these nodes cannot be read"
                );
                return Ok(());
            }
            let left_out = self.left_out(&lb.spec.members, &nodes).await?;
            let why_not_all = left_out.said();
            if left_out.left_out.len() == lb.spec.members.len()
                && let Some(why) = &why_not_all
            {
                return self
                    .settle(lb, ConditionStatus::False, NO_MEMBER_ALLOWED, why, None)
                    .await;
            }
            if serving.is_empty() {
                return self
                    .settle(
                        lb,
                        ConditionStatus::False,
                        "NoDataPlane",
                        "nothing is answering on this address. A cell with a fabric programs its \
                         balancers there; a cell without one has each node answer for the \
                         members it carries, and no node here is doing either.",
                        None,
                    )
                    .await;
            }
            return self
                .settle(
                    lb,
                    ConditionStatus::True,
                    "Served",
                    &[
                        Some(format!("answered on {}", serving.join(", "))),
                        why_not_all,
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(". "),
                    None,
                )
                .await;
        };

        let Some(network) = self.networks.get(&lb.spec.network).await? else {
            return self
                .settle(
                    lb,
                    ConditionStatus::False,
                    "Incomplete",
                    &format!("waiting for {}, which does not exist yet", lb.spec.network),
                    None,
                )
                .await;
        };
        let numbers = numbers::read(&self.networks).await?;
        if numbers.belongs_to(&network).is_some() {
            let why = format!("{} cannot be served: {NOT_ITS_OWN}", lb.spec.network);
            return self
                .settle(lb, ConditionStatus::False, "NumberTaken", &why, None)
                .await;
        }

        let mut client = match velstra_cloud_fabric::connect(&endpoint).await {
            Ok(client) => client,
            Err(e) => {
                // Unreachable is a wait, not a verdict.
                warn!(load_balancer = %name, error = %e, "cannot reach the fabric");
                return Ok(());
            }
        };

        let fabric_ports = match client.list_ports(pb::ListPortsRequest {}).await {
            Ok(answer) => answer.into_inner().ports,
            Err(status) => {
                warn!(load_balancer = %name, error = %status, "asking the fabric for the ports");
                return Ok(());
            }
        };
        let pool = match self
            .resolve_members(&fabric_ports, &nodes, &lb.spec.members)
            .await?
        {
            Ok(pool) => pool,
            Err(why) => {
                return self
                    .settle(lb, ConditionStatus::False, "MembersNotReady", &why, None)
                    .await;
            }
        };

        // The same resolution the members get: a name here is a *member*, so
        // it resolves through the same ports and the same fabric lookup, and a
        // member not ready yet has already stopped the pass above.
        let draining_ids = match self
            .resolve_members(&fabric_ports, &nodes, &lb.spec.draining)
            .await?
        {
            Ok(pool) => pool.ids.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
            Err(why) => {
                return self
                    .settle(lb, ConditionStatus::False, "MembersNotReady", &why, None)
                    .await;
            }
        };

        let desired = desired_services(
            name,
            &lb.spec,
            network.spec.vni,
            &vip,
            &pool.ids,
            &draining_ids,
        );
        let (held, alien) = match self.held(&mut client, name).await {
            Ok(answer) => answer,
            Err(status) => {
                warn!(load_balancer = %name, error = %status, "asking the fabric for the services");
                return Ok(());
            }
        };
        // A held service whose protocol this model cannot read is one nothing
        // here wrote; it is retired rather than compared wrongly.
        for id in alien {
            if let Err(status) = client
                .remove_load_balancer(pb::RemoveLoadBalancerRequest { id: id.clone() })
                .await
            {
                warn!(load_balancer = %name, service = %id, error = %status,
                      "the fabric kept a service this model cannot read");
            }
        }

        for action in mirror_actions(name, &desired, &held) {
            match action {
                MirrorAction::Remove { id } => {
                    if let Err(status) = client
                        .remove_load_balancer(pb::RemoveLoadBalancerRequest { id: id.clone() })
                        .await
                    {
                        warn!(load_balancer = %name, service = %id, error = %status,
                              "the fabric kept the service");
                        return self
                            .settle(
                                lb,
                                ConditionStatus::False,
                                "Refused",
                                status.message(),
                                None,
                            )
                            .await;
                    }
                }
                MirrorAction::Add(service) => {
                    if let Err(status) = client.add_load_balancer(Self::to_fabric(&service)).await {
                        warn!(load_balancer = %name, service = %service.id, error = %status,
                              "the fabric refused the service");
                        return self
                            .settle(
                                lb,
                                ConditionStatus::False,
                                "Refused",
                                status.message(),
                                None,
                            )
                            .await;
                    }
                }
            }
        }

        // What this fabric can actually do. A fabric older than these fields
        // accepts the service and ignores them, and it says so by answering a
        // list with nothing where they belong. Saying `Programmed` over that
        // would be the platform claiming a binding no packet obeys.
        let asked_for_more = lb.spec.session_affinity || !lb.spec.draining.is_empty();
        let fabric_is_silent = held
            .iter()
            .any(|s| s.client_affinity.is_none() || s.members.iter().any(|m| m.draining.is_none()));
        let vip_and_listeners = Some((vip, observed_listeners(&desired)));
        let left_out = pool.said();
        if pool.ids.is_empty()
            && let Some(why) = &left_out
        {
            return self
                .settle(
                    lb,
                    ConditionStatus::False,
                    NO_MEMBER_ALLOWED,
                    why,
                    vip_and_listeners,
                )
                .await;
        }
        let message = if let Some(left_out) = &left_out {
            left_out
        } else if pool.ids.is_empty() {
            "the pool is empty; the address answers and forwards to nothing"
        } else if asked_for_more && fabric_is_silent {
            "the fabric on this cell is older than sessionAffinity and draining and does not \
             answer for them: every listener is programmed, and connections are spread over the \
             whole pool as if neither had been asked for. Upgrade the fabric to have them apply"
        } else {
            ""
        };
        self.settle(
            lb,
            ConditionStatus::True,
            "Programmed",
            message,
            vip_and_listeners,
        )
        .await
    }
}

impl LoadBalancerController {
    /// Record what happened, and write only when it changed — a settled object
    /// must cost nothing.
    async fn settle(
        &self,
        lb: &LoadBalancer,
        status: ConditionStatus,
        reason: &str,
        message: &str,
        observed: Option<(String, Vec<ObservedListener>)>,
    ) -> Result<()> {
        let generation = lb.meta.generation;
        let mut next = lb.clone();
        if let Some((vip, listeners)) = observed {
            next.status.vip = vip;
            next.status.listeners = listeners;
        }
        let want = Condition::new(READY, status, reason, message, generation);
        let settled = condition(&lb.status.conditions, READY).is_some_and(|c| {
            c.status == want.status
                && c.reason == want.reason
                && c.message == want.message
                && c.observed_generation == generation
        });
        // The observed halves count as part of "settled": a pool that changed
        // while the condition stayed `Programmed` would otherwise never be
        // written down.
        if settled
            && next.status.vip == lb.status.vip
            && next.status.listeners == lb.status.listeners
        {
            return Ok(());
        }
        set_condition(&mut next.status.conditions, want);
        next.status.observed_generation = generation;
        self.say.write(lb, &next).await?;
        if status == ConditionStatus::True {
            info!(load_balancer = %lb.meta.name, vip = %next.status.vip, "programmed by the fabric");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use velstra_cloud_model::{
        loadbalancer::Listener,
        meta::{Meta, Placement, ResourceName},
        resources::Resource,
    };
    use velstra_cloud_store::{MemoryStore, Store};

    use super::*;

    const CELL: &str = "cell-1";
    const SUBNET: &str = "projects/p1/subnets/s1";
    const LB: &str = "projects/p1/load-balancers/web";

    struct Fixture {
        raw: Arc<dyn Store>,
        balancers: TypedStore<LoadBalancerSpec, LoadBalancerStatus>,
        subnets: TypedStore<SubnetSpec, SubnetStatus>,
        ports: TypedStore<PortSpec, PortStatus>,
    }

    fn meta(name: &str) -> Meta {
        Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu-central", CELL),
        )
    }

    impl Fixture {
        fn new() -> Self {
            Self::over(Arc::new(MemoryStore::new()))
        }

        fn over(raw: Arc<dyn Store>) -> Self {
            Self {
                balancers: TypedStore::new(raw.clone(), CELL, "load-balancers"),
                subnets: TypedStore::new(raw.clone(), CELL, "subnets"),
                ports: TypedStore::new(raw.clone(), CELL, "ports"),
                raw,
            }
        }

        fn controller(&self) -> LoadBalancerController {
            LoadBalancerController::new(
                self.raw.clone(),
                CELL,
                self.balancers.clone(),
                TypedStore::new(self.raw.clone(), CELL, "networks"),
                self.subnets.clone(),
                self.ports.clone(),
                TypedStore::new(self.raw.clone(), CELL, "nodes"),
                TypedStore::new(self.raw.clone(), CELL, "floatingips"),
                None,
            )
        }

        async fn subnet(&self, cidr: &str) {
            self.subnets
                .create(
                    &Resource::new(
                        meta(SUBNET),
                        SubnetSpec {
                            network: "projects/p1/networks/n1".into(),
                            cidr: cidr.into(),
                            gateway: "10.20.0.1".into(),
                            dns: vec![],
                            reserved: vec![],
                        },
                        SubnetStatus::default(),
                    ),
                    &Writer::controller(WHO),
                )
                .await
                .unwrap();
        }

        async fn port(&self, id: &str, address: &str) {
            self.ports
                .create(
                    &Resource::new(
                        meta(&format!("projects/p1/ports/{id}")),
                        PortSpec {
                            network: "projects/p1/networks/n1".into(),
                            subnet: SUBNET.into(),
                            address: Some(address.into()),
                            ..Default::default()
                        },
                        PortStatus::default(),
                    ),
                    &Writer::controller(WHO),
                )
                .await
                .unwrap();
        }

        async fn balancer(&self, vip: Option<&str>) -> LoadBalancer {
            let lb = Resource::new(
                meta(LB),
                LoadBalancerSpec {
                    network: "projects/p1/networks/n1".into(),
                    subnet: SUBNET.into(),
                    vip: vip.map(str::to_string),
                    listeners: vec![Listener {
                        protocol: Protocol::Tcp,
                        port: 443,
                        member_port: 0,
                    }],
                    members: vec![],
                    session_affinity: false,
                    draining: Default::default(),
                },
                LoadBalancerStatus::default(),
            );
            self.balancers
                .create(&lb, &Writer::controller(WHO))
                .await
                .unwrap();
            self.balancers.get(LB).await.unwrap().unwrap()
        }

        async fn current(&self) -> LoadBalancer {
            self.balancers.get(LB).await.unwrap().unwrap()
        }
    }

    /// The ordinary case: a load balancer with no VIP is given the lowest
    /// address nothing else holds, where a person can see and pin it.
    #[tokio::test]
    async fn a_load_balancer_is_given_its_vip() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        let lb = f.balancer(None).await;

        assert!(f.controller().address(&lb).await.unwrap());
        assert_eq!(f.current().await.spec.vip.as_deref(), Some("10.20.0.2"));
    }

    /// And never an address a port already holds — the one-allocator property,
    /// tested through the controller because the controller is what reads the
    /// ports.
    #[tokio::test]
    async fn the_vip_is_not_an_address_a_port_holds() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        f.port("web", "10.20.0.2").await;
        let lb = f.balancer(None).await;

        f.controller().address(&lb).await.unwrap();
        assert_eq!(f.current().await.spec.vip.as_deref(), Some("10.20.0.3"));
    }

    /// A second pass over an addressed load balancer writes nothing — a
    /// settled object must cost nothing.
    #[tokio::test]
    async fn an_addressed_load_balancer_is_left_alone() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        let lb = f.balancer(Some("10.20.0.99")).await;

        assert!(!f.controller().address(&lb).await.unwrap());
        let after = f.current().await;
        assert_eq!(after.spec.vip.as_deref(), Some("10.20.0.99"));
        assert_eq!(
            after.meta.revision, lb.meta.revision,
            "a settled object was written"
        );
    }

    /// A subnet that does not exist yet is a wait, said on the object in the
    /// same words a port and a floating IP get.
    #[tokio::test]
    async fn a_missing_subnet_is_said_in_the_shared_vocabulary() {
        let f = Fixture::new();
        let lb = f.balancer(None).await;

        f.controller().address(&lb).await.unwrap();

        let after = f.current().await;
        let said = condition(&after.status.conditions, READY)
            .expect("nothing was said about a load balancer that could not be addressed");
        assert_eq!(said.reason, "NoSuchSubnet");
    }

    /// With no fabric configured the address is still decided, and nothing
    /// claims a data plane is being programmed.
    #[tokio::test]
    async fn with_no_fabric_the_vip_is_decided_and_nothing_claims_more() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        f.balancer(None).await;
        let c = f.controller();

        // Three passes: the guard, the address, and the discovery that there
        // is nothing more to do without a fabric.
        for _ in 0..3 {
            let now = f.current().await;
            c.reconcile(LB, Some(&now)).await.unwrap();
        }

        let after = f.current().await;
        assert!(
            after.meta.has_finalizer(FABRIC_RELEASE_FINALIZER),
            "nothing guards the fabric's half of a deletion"
        );
        assert_eq!(after.spec.vip.as_deref(), Some("10.20.0.2"));
        let said = condition(&after.status.conditions, READY)
            .expect("a fabricless cell said nothing about a load balancer holding an address");
        assert_eq!(
            said.reason, "NoDataPlane",
            "a load balancer claimed to be programmed with no fabric to program"
        );
        assert!(
            said.message.contains("nothing is answering"),
            "{}",
            said.message
        );
        assert!(after.status.vip.is_empty());
    }

    /// And when a node *is* answering, the balancer says so — with which
    /// nodes. On the local datapath each node holds the address for the members
    /// it carries and reports what it serves; nobody owns a balancer's status,
    /// so this is where those reports are added up.
    #[tokio::test]
    async fn a_fabricless_cell_says_which_nodes_are_answering() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        f.balancer(Some("10.20.0.50")).await;
        let nodes: velstra_cloud_store::TypedStore<
            velstra_cloud_model::resources::NodeSpec,
            velstra_cloud_model::resources::NodeStatus,
        > = velstra_cloud_store::TypedStore::new(f.raw.clone(), CELL, "nodes");
        let mut node = velstra_cloud_model::resources::Resource::new(
            velstra_cloud_model::meta::Meta::new(
                "nodes/hv-1".parse().unwrap(),
                velstra_cloud_model::meta::Placement::new("eu", CELL),
            ),
            velstra_cloud_model::resources::NodeSpec::default(),
            velstra_cloud_model::resources::NodeStatus::default(),
        );
        node.status.balancers = vec![LB.to_string()];
        nodes
            .create(&node, &Writer::controller("test"))
            .await
            .unwrap();

        let c = f.controller();
        for _ in 0..3 {
            let now = f.current().await;
            c.reconcile(LB, Some(&now)).await.unwrap();
        }

        let after = f.current().await;
        let said = condition(&after.status.conditions, READY)
            .expect("nothing was said about a balancer a node is answering for");
        assert_eq!(said.reason, "Served");
        assert!(said.message.contains("hv-1"), "{}", said.message);
    }

    /// A load balancer with no listeners waits and says what for, rather than
    /// programming an answerless VIP or failing the create.
    #[tokio::test]
    async fn no_listeners_is_incomplete_not_an_error() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        let lb = f.balancer(Some("10.20.0.50")).await;
        let mut empty = lb.clone();
        empty.spec.listeners = vec![];
        empty.meta.generation += 1;
        f.balancers
            .update(&empty, &Writer::controller(WHO))
            .await
            .unwrap();
        let c = f.controller();

        for _ in 0..2 {
            let now = f.current().await;
            c.reconcile(LB, Some(&now)).await.unwrap();
        }

        let after = f.current().await;
        let said = condition(&after.status.conditions, READY)
            .expect("an empty load balancer said nothing");
        assert_eq!(said.reason, "Incomplete");
        assert!(said.message.contains("listener"), "{}", said.message);
    }

    /// The number would put the address on the other network. Nothing answers at
    /// the fabric's address here: this is said before anybody asks there.
    #[tokio::test]
    async fn a_network_with_anothers_number_is_not_served() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        for (since, id) in ["n0", "n1"].into_iter().enumerate() {
            let spec = NetworkSpec {
                vni: 5001,
                ..Default::default()
            };
            let name = meta(&format!("projects/p1/networks/{id}"));
            let mut network = Resource::new(name, spec, NetworkStatus::default());
            network.meta.created_at = velstra_cloud_model::meta::Timestamp(since as u64);
            TypedStore::new(f.raw.clone(), CELL, "networks")
                .create(&network, &Writer::controller(WHO))
                .await
                .unwrap();
        }
        f.balancer(Some("10.20.0.50")).await;
        let mut c = f.controller();
        c.fabric = Some(Arc::from("http://127.0.0.1:1"));
        for _ in 0..3 {
            c.reconcile(LB, Some(&f.current().await)).await.unwrap();
        }
        let after = f.current().await;
        let said = condition(&after.status.conditions, READY).unwrap();
        assert_eq!(said.reason, "NumberTaken", "{}", said.message);
    }

    /// A member has a guest's address when the pool is made, whatever it had when it was
    /// named. The others do not wait for it, and why it is left out is not said.
    #[tokio::test]
    async fn a_member_without_an_address_of_a_guest_is_left_out() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        let names: Vec<String> = ["fine", "outside", "machine"]
            .map(|id| format!("projects/p1/ports/{id}"))
            .into();
        let spec = |address: &str| PortSpec {
            network: "projects/p1/networks/n1".into(),
            subnet: SUBNET.into(),
            address: Some(address.into()),
            ..Default::default()
        };
        // The others are on no node, as one that no node takes stays.
        let on_a = PortStatus {
            node: Some("a".into()),
            tap_device: Some("vt-fine".into()),
            ..Default::default()
        };
        for (name, address, status) in [
            (&names[0], "10.20.0.5", on_a),
            (&names[1], "10.20.1.5", PortStatus::default()),
            (&names[2], "10.20.0.7", PortStatus::default()),
        ] {
            let port = Resource::new(meta(name), spec(address), status);
            let writer = Writer::controller(WHO);
            f.ports.create(&port, &writer).await.unwrap();
        }
        let held = [pb::PortInfo {
            id: "fabric-fine".into(),
            tap: "vt-fine".into(),
            host: "a".into(),
            ..Default::default()
        }];
        let mut node = Node::new(
            meta("nodes/a"),
            Default::default(),
            velstra_cloud_model::resources::NodeStatus::default(),
        );
        node.status.reached_at = vec!["10.20.0.7".into()];
        let c = f.controller();
        let pool = c.resolve_members(&held, &[node], &names).await.unwrap();
        let pool = pool.unwrap();
        assert_eq!(pool.ids, [("fabric-fine".to_string(), Vec::new())]);
        assert_eq!(pool.left_out, names[1..]);
        let said = pool.said().unwrap();
        assert!(
            said.contains(&names[1]) && said.contains(&names[2]),
            "{said}"
        );
        assert!(!said.contains("10.20."), "{said}");

        // The same where the nodes balance, as far as a controller can tell.
        let mut lb = f.balancer(Some("10.20.0.50")).await;
        for (members, reason) in [
            (&names[..], "NoDataPlane"),
            (&names[1..2], NO_MEMBER_ALLOWED),
        ] {
            lb.spec.members = members.to_vec();
            lb.meta.generation += 1;
            let writer = Writer::controller(WHO);
            f.balancers.update(&lb, &writer).await.unwrap();
            for _ in 0..2 {
                c.reconcile(LB, Some(&f.current().await)).await.unwrap();
            }
            lb = f.current().await;
            let said = condition(&lb.status.conditions, READY).unwrap();
            assert_eq!(said.reason, reason, "{}", said.message);
        }
    }

    /// Deleting with no fabric releases the guard rather than pinning the
    /// object forever.
    #[tokio::test]
    async fn a_deletion_in_a_fabricless_cell_lets_go() {
        let f = Fixture::new();
        f.subnet("10.20.0.0/24").await;
        f.balancer(Some("10.20.0.50")).await;
        let c = f.controller();

        // Take the guard first, as an ordinary pass would.
        let now = f.current().await;
        c.reconcile(LB, Some(&now)).await.unwrap();

        let mut deleting = f.current().await;
        deleting.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
        f.balancers
            .update(&deleting, &Writer::controller(WHO))
            .await
            .unwrap();

        let now = f.current().await;
        c.reconcile(LB, Some(&now)).await.unwrap();
        assert!(
            !f.current()
                .await
                .meta
                .has_finalizer(FABRIC_RELEASE_FINALIZER),
            "a cell with no fabric held a guard nothing will ever release"
        );
    }

    /// A port given an address while this balancer was counting the same range
    /// for its VIP: without the range's watermark both were handed `.2`.
    #[tokio::test]
    async fn a_vip_is_not_an_address_given_to_a_port_meanwhile() {
        let (held, reached, release) = crate::testing::Held::over(
            Arc::new(MemoryStore::new()),
            velstra_cloud_store::prefix_for(CELL, "load-balancers"),
        );
        let f = Fixture::over(held);
        f.subnet("10.20.0.0/24").await;
        let lb = f.balancer(None).await;

        // This one counts the range and is held after its last read, before
        // it writes; meanwhile the address controller gives a new port the
        // lowest free address. Then this one writes what it counted.
        let first = f.controller();
        let (outcome, port) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(first.address(&lb), async {
                reached.await.unwrap();
                let port = crate::testing::addressed_port(
                    f.raw.clone(),
                    CELL,
                    SUBNET,
                    "projects/p1/ports/web",
                )
                .await;
                release.send(()).unwrap();
                port
            })
        })
        .await
        .expect("the allocator never reached its write");
        assert_eq!(port.spec.address.as_deref(), Some("10.20.0.2"));

        if let Err(error) = &outcome {
            assert!(error.is_conflict(), "lost for the wrong reason: {error}");
            f.controller().address(&f.current().await).await.unwrap();
        }

        let after = f.current().await;
        assert_ne!(
            after.spec.vip, port.spec.address,
            "a load balancer was handed a port's address"
        );
        assert_eq!(after.spec.vip.as_deref(), Some("10.20.0.3"));
        assert!(
            outcome.is_err(),
            "a write counted against a range that had moved was let through"
        );
    }
}
