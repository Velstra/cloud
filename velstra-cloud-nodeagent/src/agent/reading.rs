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
//!
//! A single object nobody can read is a third thing. It stops nothing but what
//! depends on it, by the rule in [`velstra_cloud_model::unread`]; which that is
//! is answered by [`CellView`], one question at a time.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
};

use velstra_cloud_model::{
    loadbalancer::{LoadBalancer, LoadBalancerSpec},
    meta::{Meta, Placement, ResourceName},
    migration::Migration,
    numbers::Numbers,
    public::Delivery,
    references::{NOT_OF_THIS_PROJECT, stranger_in, stranger_in_unread},
    resources::{
        FloatingIp, Image, ImageSpec, Instance, Network, NetworkSpec, Port, Resource, Subnet,
    },
    security::SecurityGroup,
    share::is_short,
    unread::{Told, Unread},
};

use super::{
    Agent, Pass,
    asked::{Asked, Place},
    firewall::{Rulebook, doubted_address, made_out},
    known::{Answer, Kept, Named, Reading, Reads},
    open_disks::Misplaced,
};
use crate::{host::Result as HostResult, listed::Listed, localnet::Unsure};

/// What the agent last knew, per collection.
pub(super) struct Known {
    pub instances: Kept<Instance>,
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
    /// The ports of the guests on their way here, which are still the other
    /// node's. Their wires are made before the guest is, and are guarded from
    /// then on.
    pub arriving_ports: BTreeMap<String, Port>,
    /// Ports that exist, may be this node's, and could not be read.
    pub unread_ports: BTreeMap<String, Unread>,
    /// The security groups and who is in them. From the whole group object:
    /// `status.members` is the part that matters and it is easy to drop.
    pub rules: Rulebook,
    /// A port's segment is a fact about the cell, and looking it up again per
    /// port would be the same answer fetched many times.
    pub networks: BTreeMap<String, NetworkSpec>,
    pub network_objects: BTreeMap<String, Network>,
    /// The ones whose number belongs to another network, where this node goes by
    /// numbers. See [`velstra_cloud_model::numbers`].
    pub without_a_number: BTreeSet<String>,
    /// The ones whose number may be another's that cannot be read.
    in_doubt: BTreeSet<String>,
    /// The ports that had a wire here when this was read.
    wired: BTreeSet<String>,
    /// What guests here have open that is not their volume's own.
    pub misplaced: Misplaced,
    /// The segments those networks are cut into — where a port's address, mask
    /// and gateway come from.
    ///
    /// Here rather than only in the guest description because the far end of a
    /// wire has to exist before the guest on it starts, and the guest starts in
    /// the same pass that makes the wire. See [`crate::localnet`].
    pub subnets: BTreeMap<String, Subnet>,
    /// Networks and subnets that exist and could not be read.
    pub unread_segments: BTreeSet<String>,
    /// The registered images, by name — where an image's bytes come from.
    ///
    /// A node can verify an image from the digest in its name but cannot invent
    /// its source, so without this the agent could refuse a bad image and never
    /// obtain a good one.
    pub images: Reading<Image>,
    /// What this node had said it holds before `images` was read. One of these that
    /// is not in `images` is one the cell does not have.
    pub reported_images: BTreeSet<String>,
    /// Every instance this node was told of.
    ///
    /// The start order needs it — whether a guest may start is a question about
    /// the machine, not about the guest, and it can only be answered with the
    /// whole list in hand.
    ///
    /// With the ones that cannot be read any more, as they last were: their
    /// wires and what they are told stay. Nothing is *done* from such a copy;
    /// see [`CellView::untouchable`].
    pub instances: Vec<Instance>,
    stale_instances: BTreeSet<String>,
    /// Guests that exist, may be this node's, and could not be read.
    unread_instances: BTreeMap<String, Unread>,
    pub migrations: Vec<Migration>,
    stale_migrations: BTreeSet<String>,
    unread_migrations: BTreeMap<String, Unread>,
    /// The first hop needs their addresses on the bridge, the balancing needs
    /// the objects themselves, and the probes need their members.
    balancers: Reading<LoadBalancer>,
    /// The firewall guards the ones this node's guests hold, the first hop
    /// routes them, and a guest is told about its own.
    floating: Reading<FloatingIp>,
    /// See [`super::asked`].
    pub place: Place,
    /// The objects whose address this node does not carry, and why.
    pub turned_away: BTreeMap<String, String>,
    /// Whether that could not be told of one of them.
    pub doubts_addresses: bool,
}

/// Why a port gets no wire here.
pub(super) struct NoWire {
    pub reason: &'static str,
    /// For the owner of the port, who is told nothing about other projects.
    pub why: String,
}

/// What [`Agent::add_arrivals`] adds to.
struct Arrivals {
    ports: BTreeMap<String, Port>,
    unread_ports: BTreeMap<String, Unread>,
    instances: Vec<Instance>,
    unread_instances: BTreeMap<String, Unread>,
}

impl CellView {
    /// The network a port is on, or why the port gets no wire.
    pub fn network_for(&self, port: &Port) -> Result<&NetworkSpec, String> {
        let (name, network) = (&port.meta.name, &port.spec.network);
        if let Some(NoWire { why, .. }) = self.no_wire(port) {
            return Err(format!("{name} gets no wire: {why}"));
        }
        self.networks
            .get(network)
            .ok_or_else(|| format!("{name} is on {network}, which is not in the store yet"))
    }

    /// Why this port has none on this node whatever its guest is, if so.
    pub fn no_wire(&self, port: &Port) -> Option<NoWire> {
        if let Some(stranger) = stranger_in(port) {
            return Some(NoWire {
                reason: NOT_OF_THIS_PROJECT,
                why: stranger.to_string(),
            });
        }
        let network = &port.spec.network;
        let is_in_doubt =
            self.in_doubt.contains(network) && !self.wired.contains(&port.meta.name.to_string());
        let has_none = is_in_doubt || self.without_a_number.contains(network);
        has_none.then(|| NoWire {
            reason: "NumberTaken",
            why: number_taken(network),
        })
    }

    /// The same for one that is known by name only.
    pub fn is_wireless(&self, port: &str) -> bool {
        let port = self.ports.get(port).or(self.arriving_ports.get(port));
        port.is_some_and(|port| self.no_wire(port).is_some())
    }

    /// A registered image, or why there is nothing to say about it.
    pub fn image(&self, name: &str) -> Result<&ImageSpec, String> {
        if let Some(image) = self.images.get(name) {
            return Ok(&image.spec);
        }
        // "The cell does not have it" is a statement about the cell, and one
        // that nobody made while the images could not be read.
        Err(
            if self.images.is_known() && !self.images.unseen.contains_key(name) {
                format!(
                    "{name} is not a registered image in this cell, so this node has nowhere \
                     to fetch it from"
                )
            } else {
                format!("{name} could not be looked up: this cell's images cannot be read")
            },
        )
    }

    /// The same to make something from: only as the controller has verified it. A
    /// guest can name an image before there is one, and waits for it here.
    pub fn verified_image(&self, name: &str) -> Result<&ImageSpec, String> {
        let spec = self.image(name)?;
        match self.images.get(name) {
            Some(image) if !image.status.is_verified_for(&image.spec) => {
                Err(crate::image_fetch::not_verified(image))
            }
            _ => Ok(spec),
        }
    }

    /// Whether everything the routing daemon announces from can be told.
    pub fn announces_whole(&self) -> bool {
        self.floating.is_known()
            && self.floating.unseen.is_empty()
            && !self.doubts_addresses
            && self.unread_segments.is_empty()
            && self.unread_ports.is_empty()
    }

    /// The ports whose rules can be worked out. A member behind a rule nobody
    /// can read is not one to send anybody to.
    pub fn judged_ports(&self) -> std::borrow::Cow<'_, BTreeMap<String, Port>> {
        let unjudged = |port: &Port| self.rules.rules_for(&port.spec).is_err();
        if !self.ports.values().any(unjudged) {
            return std::borrow::Cow::Borrowed(&self.ports);
        }
        std::borrow::Cow::Owned(
            self.ports
                .iter()
                .filter(|(_, port)| !unjudged(port))
                .map(|(name, port)| (name.clone(), port.clone()))
                .collect(),
        )
    }

    /// Every address a project asks for in this view that would be carried by this
    /// machine.
    ///
    /// No `..`: a new collection does not compile until somebody says here whether
    /// it brings any. The two that do are private to this file, and are given out
    /// without what was turned away.
    pub fn asked_for(&self) -> Vec<Asked> {
        let Self {
            balancers,
            floating,
            // On the bridge of its subnet, or on a fabric judged by the datapath that
            // makes the route: see [`Self::is_out_of_place`].
            ports: _,
            arriving_ports: _,
            unread_ports: _,
            // Judged as a range, where a segment is laid out.
            subnets: _,
            networks: _,
            network_objects: _,
            unread_segments: _,
            rules: _,
            images: _,
            instances: _,
            stale_instances: _,
            unread_instances: _,
            migrations: _,
            stale_migrations: _,
            unread_migrations: _,
            place: _,
            turned_away: _,
            doubts_addresses: _,
            without_a_number: _,
            in_doubt: _,
            wired: _,
            misplaced: _,
            reported_images: _,
        } = self;
        let mut asked = Vec::new();
        for lb in balancers.values() {
            let subnet = Told::Is(lb.spec.subnet.as_str());
            asked.extend(Asked::of(&lb.name(), lb.spec.vip.as_deref(), subnet));
        }
        for fip in floating.values() {
            let subnet = Told::Is(fip.spec.subnet.as_str());
            let address = Asked::of(&fip.name(), fip.spec.address.as_deref(), subnet);
            let is_routed = fip.spec.delivery == Delivery::Routed;
            asked.extend(match is_routed {
                true => address.map(Asked::announced),
                false => address,
            });
        }
        let made_out = |unread: &Unread, field| match unread.text(field) {
            Told::Is(address) => Asked::of(&unread.name, Some(address), unread.text("spec/subnet")),
            _ => None,
        };
        let unread = balancers.unseen.values();
        asked.extend(unread.filter_map(|unread| made_out(unread, "spec/vip")));
        // Only routed ones are used while they cannot be read.
        let unread = floating.unseen.values();
        let unread = unread.filter_map(|unread| made_out(unread, "spec/address"));
        asked.extend(unread.map(Asked::announced));
        asked
    }

    fn is_carried(&self, name: &str) -> bool {
        !self.turned_away.contains_key(name)
    }

    pub fn knows_balancers(&self) -> bool {
        self.balancers.is_known()
    }

    pub fn knows_floating(&self) -> bool {
        self.floating.is_known()
    }

    pub fn balancers(&self) -> Vec<LoadBalancer> {
        let carried = self.balancers.values();
        let carried = carried.filter(|lb| self.is_carried(&lb.name()));
        carried.cloned().collect()
    }

    /// The balancers, with those nobody could read as far as they say which
    /// address they are on — and the subnets where one of them may be on an
    /// address it does not say.
    pub fn balancers_for_addresses(&self) -> (Vec<LoadBalancer>, Unsure) {
        if !self.balancers.is_known() {
            return (self.balancers(), Unsure::Everywhere);
        }
        let mut found = self.balancers();
        let mut unsure = BTreeSet::new();
        for unread in self.balancers.unseen.values() {
            match (unread.text("spec/subnet"), unread.text("spec/vip")) {
                (_, Told::Nothing) => {}
                _ if !self.is_carried(&unread.name) => {}
                (Told::Is(subnet), Told::Is(vip)) => {
                    found.extend(balancer_at(&unread.name, subnet, vip));
                }
                (Told::Is(subnet), _) => {
                    unsure.insert(subnet.to_string());
                }
                // Any of its project's.
                _ => unsure.extend(self.subnets.keys().filter(|s| unread.is_beside(s)).cloned()),
            }
        }
        let unsure = match unsure.is_empty() {
            true => Unsure::None,
            false => Unsure::On(unsure),
        };
        (found, unsure)
    }

    pub fn floating(&self) -> Vec<FloatingIp> {
        let carried = self.floating.values();
        let carried = carried.filter(|fip| self.is_carried(&fip.name()));
        carried.cloned().collect()
    }

    /// The public addresses as far as they say which port holds them: enough
    /// to guard and to route them, and for a guest to be told of them.
    pub fn floating_for_ports(&self) -> Vec<FloatingIp> {
        let unread = self.floating.unseen.values();
        let unread = unread.filter(|unread| self.is_carried(&unread.name));
        let mut found = self.floating();
        found.extend(unread.filter_map(made_out));
        found
    }

    /// A public address one of these ports may hold and nobody can tell.
    pub fn doubted_address(&self, ports: &[String]) -> Option<&str> {
        ports.iter().find_map(|port| self.doubted_address_of(port))
    }

    pub fn doubted_address_of(&self, port: &str) -> Option<&str> {
        doubted_address(self.floating.unseen.values(), port)
    }

    /// Why this node may do nothing to this guest: not start it, not stop it,
    /// not claim it.
    ///
    /// Two objects have a say in where a guest runs, itself and a migration of
    /// it. While one of them exists and cannot be read, it may say that the
    /// guest is another node's by now, and a guest that is started from what
    /// was once true is a second writer on one disk. What runs goes on running;
    /// only the deadline by which a node that is not heard from stops its
    /// guests is above this.
    pub fn untouchable(&self, guest: &str) -> Option<String> {
        if self.stale_instances.contains(guest) {
            return Some(format!("{guest} cannot be read"));
        }
        let moving = self
            .migrations
            .iter()
            .filter(|m| self.is_stale(m))
            .find(|m| m.guest() == guest)
            .map(|m| m.meta.name.to_string());
        moving
            .or_else(|| self.unread_move_of(guest).map(|m| m.name.clone()))
            .map(|migration| format!("{migration} may be moving it and cannot be read"))
    }

    /// A move nobody could read that is of this guest, or may be.
    fn unread_move_of(&self, guest: &str) -> Option<&Unread> {
        let mut unread = self.unread_migrations.values();
        unread.find(|m| match m.text("spec/instance") {
            Told::Is(instance) => instance == guest,
            Told::Nothing => false,
            Told::Unknown => m.is_beside(guest),
        })
    }

    /// Whether this guest is being moved, as far as was last read.
    pub fn is_being_moved(&self, guest: &str) -> bool {
        let mut moves = self.migrations.iter();
        moves.any(|m| m.guest() == guest && velstra_cloud_model::handover::is_open(m))
    }

    /// The same, or nobody can read whether it is.
    pub fn may_be_moved(&self, guest: &str) -> bool {
        self.is_being_moved(guest) || self.unread_move_of(guest).is_some()
    }

    /// Whether there is a record of a move that was to bring this guest to this node. For
    /// one that is this node's by now, that move has brought it.
    ///
    /// The record names the guest and nothing else of it. A move is only asked for of a
    /// guest that is there, so one that was created later is another with the same name.
    pub fn has_moved_here(&self, guest: &Instance, node: &str) -> bool {
        let name = guest.meta.name.to_string();
        let mut moves = self.migrations.iter();
        moves.any(|m| {
            m.guest() == name
                && m.destination() == node
                && guest.meta.created_at <= m.meta.created_at
        })
    }

    /// The moves nobody could read that may be from or to this node.
    pub fn unread_moves(&self) -> impl Iterator<Item = &Unread> {
        self.unread_migrations.values()
    }

    /// Whether this migration is only what it once was. It still stands for a
    /// transfer that may be under way — nothing of it is taken down — and
    /// nothing is done for it.
    pub fn is_stale(&self, migration: &Migration) -> bool {
        self.stale_migrations
            .contains(&migration.meta.name.to_string())
    }

    /// Whether a guest nobody can read may be using this port, or bringing it.
    pub fn may_be_in_use(&self, port: &str) -> bool {
        if self.unread_ports.contains_key(port) {
            return true;
        }
        let used = self
            .unread_instances
            .values()
            .any(|guest| match guest.texts("spec/ports") {
                Told::Is(ports) => ports.contains(&port),
                Told::Nothing => false,
                Told::Unknown => guest.is_beside(port),
            });
        used || self
            .unread_migrations
            .values()
            .any(|migration| migration.is_beside(port))
    }

    /// Whether a guest this node was told of, one on its way here included, is
    /// plugged into this port.
    pub fn is_named_by_a_guest(&self, port: &str) -> bool {
        self.instances
            .iter()
            .any(|guest| guest.spec.ports.iter().any(|named| named == port))
    }

    /// The guests nobody could read that may be this node's.
    pub fn unread_guests(&self) -> impl Iterator<Item = &Unread> {
        self.unread_instances.values()
    }

    /// Whether what is known of this guest is what it once was.
    pub fn is_stale_guest(&self, name: &str) -> bool {
        self.stale_instances.contains(name)
    }

    pub fn is_unread_guest(&self, name: &str) -> bool {
        self.unread_instances.contains_key(name)
    }

    pub fn has_unread_guests(&self) -> bool {
        !self.unread_instances.is_empty()
    }

    /// The images guests nobody could read are made from, or `None` when that
    /// cannot be told of all of them.
    pub fn images_of_unread_guests(&self) -> Option<Vec<&str>> {
        self.unread_instances
            .values()
            .map(|guest| match guest.text("spec/image") {
                Told::Is(image) => Some(image),
                Told::Nothing => Some(""),
                Told::Unknown => None,
            })
            .collect()
    }
}

/// What is left of a collection without the objects that name something of
/// another project. Nothing is done for those, as if they were not there.
fn of_one_project<S: serde::Serialize, T>(
    mut read: Reading<Resource<S, T>>,
) -> Reading<Resource<S, T>> {
    read.objects.retain(|name, object| {
        let stranger = stranger_in(object);
        if let Some(stranger) = &stranger {
            tracing::debug!(object = %name, %stranger, "left alone");
        }
        stranger.is_none()
    });
    read.unseen
        .retain(|_, unread| stranger_in_unread(unread).is_none());
    read
}

fn names(unread: &[Unread]) -> BTreeSet<String> {
    unread.iter().map(|u| u.name.clone()).collect()
}

fn balancer_at(name: &str, subnet: &str, vip: &str) -> Option<LoadBalancer> {
    Some(LoadBalancer::new(
        Meta::new(ResourceName::parse(name).ok()?, Placement::new("", "")),
        LoadBalancerSpec {
            subnet: subnet.to_string(),
            vip: Some(vip.to_string()),
            ..Default::default()
        },
        Default::default(),
    ))
}

/// Whose the number is, is not said: it may be another project's.
pub(super) fn number_taken(network: &str) -> String {
    format!(
        "the number of {network} belongs to another network that was there first, and with one \
         number the two would be one segment. Make another network and put the port there"
    )
}

impl Agent {
    /// The networks this node gives no port a wire on, and those on which it only
    /// keeps the wires it has.
    fn without_a_number(
        &self,
        networks: &Reading<Network>,
    ) -> (BTreeSet<String>, BTreeSet<String>) {
        let (mut without, mut in_doubt) = (BTreeSet::new(), BTreeSet::new());
        if !self.datapath.goes_by_number() {
            return (without, in_doubt);
        }
        let numbers = Numbers::of(networks.objects.values(), networks.unseen.values());
        for (name, network) in &networks.objects {
            let Some(whose) = numbers.belongs_to(network) else {
                continue;
            };
            tracing::warn!(network = %name, vni = network.spec.vni, %whose,
                "the number is another network's, so no port on this one gets a wire");
            match numbers.is_an_older_ones(network) {
                Some(_) => without.insert(name.clone()),
                None => in_doubt.insert(name.clone()),
            };
        }
        (without, in_doubt)
    }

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
        crate::progress::step("reading the cell");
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
        let mut networks = self.shared(&known.networks, self.cell.networks().await, pass);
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
        let mut migrations = self
            .assigned(
                &known.migrations,
                self.cell.migrations().await,
                &BTreeSet::new(),
                |name| async move { self.cell.migration(&name).await },
                pass,
            )
            .await;
        // The move of a guest of another project is none. One that was begun is still
        // known: nothing starts the guest a second time beside it.
        migrations
            .objects
            .retain(|_, m| stranger_in(m).is_none() || m.status.node.is_some());
        let balancers =
            of_one_project(self.shared(&known.balancers, self.cell.load_balancers().await, pass));
        let floating =
            of_one_project(self.shared(&known.floating, self.cell.floating_ips().await, pass));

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
                crate::progress::gave_up(format!("reading the cell, without the {}", stopped.0));
                return None;
            }
        }

        let mut found = Arrivals {
            ports: BTreeMap::new(),
            unread_ports: ports.unseen,
            instances: instances.objects.into_values().collect(),
            unread_instances: instances.unseen,
        };
        self.add_arrivals(migrations.fresh(), &ports.objects, &mut found, pass)
            .await;

        let (without_a_number, in_doubt) = self.without_a_number(&networks);
        // Others that have the number of one of its own. They are told for the
        // question above, and say nothing a wire could be made from.
        networks
            .objects
            .retain(|_, network| !is_short(&network.meta));
        let rules = Rulebook::new(&groups, &ports.objects, &found.unread_ports);
        let view = CellView {
            place: self.look_at_itself().await,
            turned_away: BTreeMap::new(),
            doubts_addresses: false,
            arriving_ports: found.ports,
            unread_ports: found.unread_ports,
            rules,
            ports: ports.objects,
            networks: networks
                .objects
                .iter()
                .map(|(name, network)| (name.clone(), network.spec.clone()))
                .collect(),
            without_a_number,
            in_doubt,
            wired: carried.clone(),
            network_objects: networks.objects,
            misplaced: Misplaced::default(),
            reported_images: BTreeSet::new(),
            unread_segments: networks
                .unseen
                .keys()
                .chain(subnets.unseen.keys())
                .cloned()
                .collect(),
            subnets: subnets.objects,
            images,
            instances: found.instances,
            stale_instances: instances.stale,
            unread_instances: found.unread_instances,
            migrations: migrations.objects.into_values().collect(),
            stale_migrations: migrations.stale,
            unread_migrations: migrations.unseen,
            balancers,
            floating,
        };
        let view = view.judged();
        self.note_turned_away(&view.turned_away);
        Some(view)
    }

    /// The guests on their way here, which are still somebody else's and so not
    /// in this node's list, and their ports.
    ///
    /// One that cannot be read stops nothing but its own arrival.
    async fn add_arrivals(
        &self,
        migrations: impl Iterator<Item = &Migration>,
        ports: &BTreeMap<String, Port>,
        found: &mut Arrivals,
        pass: &mut Pass,
    ) {
        for migration in migrations.filter(|m| {
            !m.meta.is_deleting()
                && m.status.completed_at.is_none()
                && m.destination() == self.config.node
        }) {
            let name = migration.guest();
            if !found.instances.iter().any(|i| i.name() == name) {
                match self.cell.instance(name).await {
                    Ok(Some(instance)) => found.instances.push(instance),
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "could not read incoming instance");
                        pass.failures += 1;
                        found
                            .unread_instances
                            .insert(name.to_string(), Unread::named(name));
                    }
                }
            }
            let wires: Vec<String> = found
                .instances
                .iter()
                .filter(|i| i.name() == name)
                .flat_map(|i| i.spec.ports.clone())
                .filter(|port| !ports.contains_key(port))
                .collect();
            for wire in wires {
                match self.cell.port(&wire).await {
                    Ok(Some(port)) => {
                        found.ports.insert(wire, port);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        tracing::warn!(error = %e, "could not read a port of an incoming instance");
                        pass.failures += 1;
                        found.unread_ports.insert(wire.clone(), Unread::named(wire));
                    }
                }
            }
        }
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
                .answered(kept.what, names(&listed.unreadable)),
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
        // Told apart here, once: what says it is another node's is none of this
        // node's business, whoever handed it over.
        let node = self.config.node.as_str();
        listed
            .unreadable
            .retain(|u| u.may_concern_node(node) || expected.contains(&u.name));
        for name in kept.doubtful(&listed, expected) {
            match by_name(name.clone()).await {
                Ok(Some(object)) => {
                    kept.answered(&object, node);
                    listed.items.push(object);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "{name} is in none of the {} listed and could not be asked for", kept.what);
                    pass.failures += 1;
                    listed.unreadable.push(Unread::named(name));
                }
            }
        }
        self.known
            .reads
            .answered(kept.what, names(&listed.unreadable));
        kept.settle(Ok(listed))
    }
}
