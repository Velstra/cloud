//! One pass's picture of the cell, and what may be concluded from it.
//!
//! Everything a pass reads is read here, once, and handed down. A second read
//! half-way through a pass is a second chance to fail and a second answer to
//! disagree with the first.
//!
//! Two kinds of collection, and they fail differently:
//!
//! * what is *assigned* to this node, and the wiring it hangs from — instances,
//!   ports, migrations, networks, subnets. Without one of these there is no
//!   plan to make, and the pass stops;
//! * what the plan *refers to* — security groups, images, balancers, public
//!   addresses. Without one of these the pass goes on with what it last knew,
//!   and leaves alone what it cannot work out.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
};

use velstra_cloud_model::{
    loadbalancer::LoadBalancer,
    migration::Migration,
    resources::{
        FloatingIp, Image, ImageSpec, Instance, Network, NetworkSpec, Port, PortSpec, Subnet,
    },
    security::{
        Remote, ResolvedRule, SecurityGroup, SecurityGroupSpec, effective_rules_with, members_in,
    },
};

use super::{
    Agent, Pass,
    known::{Answer, Kept, Named, Reading, Reads},
};
use crate::{host::Result as HostResult, listed::Listed, nftfilter::Guarded};

/// What the agent last knew, per collection.
pub(super) struct Known {
    instances: Kept<Instance>,
    ports: Kept<Port>,
    migrations: Kept<Migration>,
    networks: Kept<Network>,
    subnets: Kept<Subnet>,
    groups: Kept<SecurityGroup>,
    images: Kept<Image>,
    balancers: Kept<LoadBalancer>,
    floating: Kept<FloatingIp>,
    pub reads: Reads,
}

impl Known {
    pub fn new() -> Self {
        Self {
            instances: Kept::new("instances"),
            ports: Kept::new("ports"),
            migrations: Kept::new("migrations"),
            networks: Kept::new("networks"),
            subnets: Kept::new("subnets"),
            groups: Kept::new("security groups"),
            images: Kept::new("images"),
            balancers: Kept::new("load balancers"),
            floating: Kept::new("public addresses"),
            reads: Reads::default(),
        }
    }
}

/// What one pass has read about the cell, handed down whole.
pub(super) struct CellView {
    pub ports: BTreeMap<String, Port>,
    /// Ports that exist, may be this node's, and could not be read.
    pub unread_ports: BTreeSet<String>,
    /// The whole group object, not just its spec.
    ///
    /// `status.members` is the part that matters and it is easy to drop: the
    /// API computes, once and centrally, every address in a group, precisely so
    /// a node does not have to read every port in the cell to expand a rule
    /// that names another group. Working it out from the ports this node can
    /// see is *narrower* through the API, which hands a node only its own
    /// ports.
    pub groups: Reading<SecurityGroup>,
    /// A port's segment is a fact about the cell, and looking it up again per
    /// port would be the same answer fetched many times.
    pub networks: BTreeMap<String, NetworkSpec>,
    pub network_objects: BTreeMap<String, Network>,
    /// The segments those networks are cut into — where a port's address, mask
    /// and gateway come from.
    ///
    /// Here rather than only in the guest description because the far end of a
    /// wire has to exist before the guest on it starts, and the guest starts in
    /// the same pass that makes the wire. See [`crate::localnet`].
    pub subnets: BTreeMap<String, Subnet>,
    /// Networks and subnets that exist and could not be read.
    unread_segments: BTreeSet<String>,
    /// The registered images, by name — where an image's bytes come from.
    ///
    /// A node can verify an image from the digest in its name but cannot invent
    /// its source, so without this the agent could refuse a bad image and never
    /// obtain a good one.
    pub images: Reading<Image>,
    /// Every instance this node was told of.
    ///
    /// The start order needs it — whether a guest may start is a question about
    /// the machine, not about the guest, and it can only be answered with the
    /// whole list in hand.
    pub instances: Vec<Instance>,
    pub migrations: Vec<Migration>,
    /// The first hop needs their addresses on the bridge, the balancing needs
    /// the objects themselves, and the probes need their members.
    pub balancers: Reading<LoadBalancer>,
    /// The firewall guards the ones this node's guests hold, the first hop
    /// routes them, and a guest is told about its own.
    pub floating: Reading<FloatingIp>,
}

impl CellView {
    /// A registered image, or why there is nothing to say about it.
    pub fn image(&self, name: &str) -> Result<&ImageSpec, String> {
        if let Some(image) = self.images.get(name) {
            return Ok(&image.spec);
        }
        // "The cell does not have it" is a statement about the cell, and one
        // that nobody made while the images could not be read.
        Err(
            if self.images.is_known() && !self.images.unseen.contains(name) {
                format!(
                    "{name} is not a registered image in this cell, so this node has nowhere \
                     to fetch it from"
                )
            } else {
                format!("{name} could not be looked up: this cell's images cannot be read")
            },
        )
    }

    /// Whether everything the routing daemon announces from can be told.
    pub fn announces_whole(&self) -> bool {
        self.floating.is_known()
            && self.floating.unseen.is_empty()
            && self.unread_segments.is_empty()
            && self.unread_ports.is_empty()
    }

    pub fn balancers(&self) -> Vec<LoadBalancer> {
        self.balancers.values().cloned().collect()
    }

    pub fn floating(&self) -> Vec<FloatingIp> {
        self.floating.values().cloned().collect()
    }
}

impl Agent {
    /// Read the cell, or `None` when there is no plan to be made from what
    /// answered.
    ///
    /// `carried` are the ports with a wire on this machine and `held` the
    /// guests on it: objects that have to exist, whatever a list says.
    pub(super) async fn read_cell(
        &self,
        carried: &BTreeSet<String>,
        held: &BTreeSet<String>,
        pass: &mut Pass,
    ) -> Option<CellView> {
        let known = &self.known;
        let ports = self
            .assigned(
                &known.ports,
                self.cell.ports().await,
                carried,
                |name| async move { self.cell.port(&name).await },
                pass,
            )
            .await;
        let groups = self.shared(&known.groups, self.cell.security_groups().await, pass);
        let networks = self.shared(&known.networks, self.cell.networks().await, pass);
        let subnets = self.shared(&known.subnets, self.cell.subnets().await, pass);
        let images = self.shared(&known.images, self.cell.images().await, pass);
        let instances = self
            .assigned(
                &known.instances,
                self.cell.instances().await,
                held,
                |name| async move { self.cell.instance(&name).await },
                pass,
            )
            .await;
        let migrations = self
            .assigned(
                &known.migrations,
                self.cell.migrations().await,
                &BTreeSet::new(),
                |name| async move { self.cell.migration(&name).await },
                pass,
            )
            .await;
        let balancers = self.shared(&known.balancers, self.cell.load_balancers().await, pass);
        let floating = self.shared(&known.floating, self.cell.floating_ips().await, pass);

        // Not made from what was known before, unlike the rest: these say what
        // this node is to *do*, and doing yesterday's work again is how a guest
        // that has been moved away is started here once more. Nothing is taken
        // away and nothing is begun; the next pass looks again.
        for stopped in [
            (known.ports.what, ports.answer),
            (known.networks.what, networks.answer),
            (known.subnets.what, subnets.answer),
            (known.instances.what, instances.answer),
            (known.migrations.what, migrations.answer),
        ] {
            if stopped.1 != Answer::Now {
                tracing::error!(
                    "without the {} there is no plan to make; skipping the pass",
                    stopped.0
                );
                return None;
            }
        }

        let mut instances: Vec<Instance> = instances.objects.into_values().collect();
        let migrations: Vec<Migration> = migrations.objects.into_values().collect();
        self.add_arrivals(&migrations, &mut instances, pass).await?;

        Some(CellView {
            unread_ports: ports.unseen,
            ports: ports.objects,
            groups,
            networks: networks
                .objects
                .iter()
                .map(|(name, network)| (name.clone(), network.spec.clone()))
                .collect(),
            network_objects: networks.objects,
            unread_segments: networks.unseen.union(&subnets.unseen).cloned().collect(),
            subnets: subnets.objects,
            images,
            instances,
            migrations,
            balancers,
            floating,
        })
    }

    /// The guests on their way here, which are still somebody else's and so not
    /// in this node's list.
    async fn add_arrivals(
        &self,
        migrations: &[Migration],
        instances: &mut Vec<Instance>,
        pass: &mut Pass,
    ) -> Option<()> {
        for migration in migrations.iter().filter(|m| {
            !m.meta.is_deleting()
                && m.status.completed_at.is_none()
                && m.spec.to_node == self.config.node
        }) {
            let name = &migration.spec.instance;
            if instances.iter().any(|i| i.name() == *name) {
                continue;
            }
            match self.cell.instance(name).await {
                Ok(Some(instance)) => instances.push(instance),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "could not read incoming instance");
                    pass.failures += 1;
                    return None;
                }
            }
        }
        Some(())
    }

    /// A collection the cell declares and every node reads the same.
    fn shared<T: Clone + Named>(
        &self,
        kept: &Kept<T>,
        read: HostResult<Listed<T>>,
        pass: &mut Pass,
    ) -> Reading<T> {
        match &read {
            Ok(listed) => self
                .known
                .reads
                .answered(kept.what, listed.unreadable.iter().cloned().collect()),
            Err(e) => {
                self.known.reads.failed(kept.what, &e.to_string());
                pass.failures += 1;
            }
        }
        kept.settle(read)
    }

    /// A collection of which this node is handed its share.
    ///
    /// An object that was in it, or that this machine plainly has, and is not in
    /// it now is asked for by name before it is taken to be gone: the shares are
    /// answered from a copy that may be behind, and a single object never is.
    async fn assigned<T, F, Fut>(
        &self,
        kept: &Kept<T>,
        read: HostResult<Listed<T>>,
        expected: &BTreeSet<String>,
        by_name: F,
        pass: &mut Pass,
    ) -> Reading<T>
    where
        T: Clone + Named,
        F: Fn(String) -> Fut,
        Fut: Future<Output = HostResult<Option<T>>>,
    {
        let mut listed = match read {
            Ok(listed) => listed,
            Err(e) => {
                self.known.reads.failed(kept.what, &e.to_string());
                pass.failures += 1;
                return kept.settle(Err(e));
            }
        };
        for name in kept.doubtful(&listed, expected) {
            match by_name(name.clone()).await {
                Ok(Some(object)) => listed.items.push(object),
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "{name} is in none of the {} listed and could not be asked for", kept.what);
                    pass.failures += 1;
                    listed.unreadable.push(name);
                }
            }
        }
        // Which node an unreadable object belongs to is part of what cannot be
        // read. Only what this node had, or has, is its own to complain about.
        let mine = listed
            .unreadable
            .iter()
            .filter(|name| expected.contains(*name) || kept.has(name))
            .cloned()
            .collect();
        self.known.reads.answered(kept.what, mine);
        kept.settle(Ok(listed))
    }

    /// What this port's security groups currently come to, or why that cannot
    /// be said.
    ///
    /// Recomputed from the objects rather than remembered, because it depends on
    /// which ports hold which addresses right now: a guest joining a group
    /// changes what its neighbours are allowed without any of their objects
    /// being touched. Pure, so the same question asked twice in one pass gives
    /// the same answer, which is what makes comparing it with the datapath's
    /// observation meaningful.
    ///
    /// An error is not "no rules". No rules is what a port has that names no
    /// group or whose groups allow nothing, and it is programmed as that.
    pub(super) fn rules_for(
        &self,
        spec: &PortSpec,
        groups: &Reading<SecurityGroup>,
        ports: &BTreeMap<String, Port>,
    ) -> Result<Vec<ResolvedRule>, String> {
        if spec.security_groups.is_empty() {
            return Ok(Vec::new());
        }
        if !groups.is_known() {
            return Err("this cell's security groups cannot be read".to_string());
        }
        if let Some(group) = unread_group(spec, groups) {
            return Err(format!("the security group {group} cannot be read"));
        }
        let specs: BTreeMap<String, PortSpec> = ports
            .iter()
            .map(|(name, p)| (name.clone(), p.spec.clone()))
            .collect();
        let group_specs: BTreeMap<String, SecurityGroupSpec> = groups
            .objects
            .iter()
            .map(|(name, g)| (name.clone(), g.spec.clone()))
            .collect();
        // Membership comes from the group where the group has it, and is worked
        // out from the ports only where it does not.
        //
        // Which source answers is not a detail. Reading the store directly, a
        // node sees every port in the cell and can work it out; reading the
        // API, it sees only its own — so working it out there yields *fewer*
        // members, and a rule naming a group whose members live on other
        // machines quietly expands to nothing. The API computes this centrally
        // and puts it on the group for exactly that reason. An empty
        // `status.members` is not evidence of an empty group, so it falls
        // through to counting rather than being taken as an answer.
        let members = |group: &str| -> Vec<String> {
            match groups.get(group) {
                Some(g) if !g.status.members.is_empty() => g.status.members.clone(),
                _ => members_in(group, &specs),
            }
        };
        let effective = effective_rules_with(spec, &group_specs, &members);
        if !effective.unknown_groups.is_empty() {
            tracing::warn!(
                "port names security groups that do not exist: {}",
                effective.unknown_groups.join(", ")
            );
        }
        Ok(effective.rules)
    }

    /// Every port on this node, its wire, and what it is allowed — or why that
    /// cannot be said of all of them.
    ///
    /// All or nothing, because it is written that way: the firewall is one table
    /// that is replaced whole, and a port left out of it is a port nothing
    /// filters. So while one wire on this machine cannot be judged and never
    /// was by this agent, what is in the kernel is better than anything that
    /// could be written over it.
    ///
    /// One place, so the firewall and the datapath cannot disagree about which
    /// rules are in force. A port with no tap yet is left out rather than
    /// guarded on a name nothing carries.
    pub(super) fn guarded(
        &self,
        cell: &CellView,
        taps: &BTreeMap<String, String>,
    ) -> Result<Vec<Guarded>, String> {
        let mut guarded = Vec::with_capacity(taps.len());
        for (name, tap) in taps {
            if cell.unread_ports.contains(name) {
                return Err(format!("{name} is on this node and cannot be read"));
            }
            let Some(port) = cell.ports.get(name) else {
                continue;
            };
            if !cell.floating.is_known() {
                return Err("this cell's public addresses cannot be read".to_string());
            }
            if let Some(unread) = [&port.spec.network, &port.spec.subnet]
                .into_iter()
                .find(|segment| cell.unread_segments.contains(*segment))
            {
                return Err(format!("{name} is on {unread}, which cannot be read"));
            }
            let rules = match self.rules_for(&port.spec, &cell.groups, &cell.ports) {
                Ok(rules) => rules,
                Err(why) => self
                    .in_force
                    .lock()
                    .expect("the map is never poisoned")
                    .get(name)
                    .map(|before| before.rules.clone())
                    .ok_or(why)?,
            };
            guarded.push(Guarded {
                port: name.clone(),
                tap: tap.clone(),
                addresses: held_addresses(name, port, &cell.floating),
                mac: port.spec.mac.clone(),
                rules,
            });
        }
        Ok(guarded)
    }

    /// Whether a wire may be made for this port now, or what stands in the way.
    ///
    /// Only where this node is its guests' first hop: what a guest there is
    /// allowed is written in the same table as every other guest's, so a wire
    /// made while that table must not be touched is a wire with nothing in front
    /// of it.
    pub(super) fn may_wire(
        &self,
        cell: &CellView,
        taps: &BTreeMap<String, String>,
        port: &str,
    ) -> Result<(), String> {
        if self.localnet.is_none() {
            return Ok(());
        }
        let mut with = taps.clone();
        with.entry(port.to_string()).or_default();
        self.guarded(cell, &with).map(|_| ()).map_err(|why| {
            format!("{port} gets no wire yet, because nothing could be put in front of it: {why}")
        })
    }

    /// Note what was written, for a pass that cannot work it out again.
    pub(super) fn now_in_force(&self, guarded: &[Guarded]) {
        *self.in_force.lock().expect("the map is never poisoned") = guarded
            .iter()
            .map(|g| (g.port.clone(), g.clone()))
            .collect();
    }
}

/// The first group this port's rules depend on that exists and was never read:
/// one it is in, or one whose members a rule admits.
fn unread_group<'a>(spec: &'a PortSpec, groups: &'a Reading<SecurityGroup>) -> Option<&'a str> {
    let named = spec.security_groups.iter();
    let admitted = spec
        .security_groups
        .iter()
        .filter_map(|name| groups.get(name))
        .flat_map(|group| &group.spec.rules)
        .filter_map(|rule| match &rule.remote {
            Remote::Group(group) => Some(group),
            Remote::Cidr(_) => None,
        });
    named
        .chain(admitted)
        .find(|name| groups.unseen.contains(*name))
        .map(String::as_str)
}

/// What the guest actually holds. The firewall matches on the address rather
/// than the wire — see `crate::nftfilter` — because a tap enslaved to a bridge
/// is not what the forward hook sees. One tenant address per port, which is what
/// the model gives it (a dual-stack guest gets a second port), plus every routed
/// public address bound to it: the guest holds those too, so the anti-spoof
/// table has to let it claim them and the filter has to judge traffic to them.
fn held_addresses(name: &str, port: &Port, floating: &Reading<FloatingIp>) -> Vec<String> {
    let mut addresses: Vec<String> = port.spec.address.iter().cloned().collect();
    for fip in floating.values() {
        if fip.spec.delivery == velstra_cloud_model::public::Delivery::Routed
            && fip.spec.port == name
            && let Some(a) = fip.spec.address.as_deref().filter(|a| !a.is_empty())
            && !addresses.iter().any(|held| held == a)
        {
            addresses.push(a.to_string());
        }
    }
    addresses
}
