//! What an agent is told of the cell: itself, what is assigned to it, and what
//! that needs.
//!
//! [`crate::assignment`] says which objects are an agent's. This says what else
//! it cannot do its work without: the ports of a guest on its way here, the
//! segments and security groups of its ports, the balancers in front of them, the
//! images its disks are made from.
//!
//! ## Three answers
//!
//! An object is told **whole**, **short** or **not at all**. Short is for what an
//! agent has to tell apart from "gone" although it is another's: a node that
//! misses a guest in its list asks for it by name, and does nothing to it when it
//! is another node's by now. Or for what it has to compare its own with: two
//! networks with one number, of which the older one has it ([`crate::numbers`]).
//! Short is a whole document of its kind, with everything that is not said left at
//! its default, and [`is_short`] tells it from a whole one.
//!
//! ## When it cannot be told
//!
//! An agent takes down what is no longer in its list. So an object that may be
//! needed is told, and [`Share::doubts`] names the object that did not say.

use std::{collections::BTreeSet, sync::Arc};

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::{
    assignment::{Assignee, concerns, concerns_assignee, is_assigned_to, may_concern_assignee},
    images::stored_name,
    meta::{Meta, Placement, ResourceName, Revision, Timestamp},
    migration::{Migration, MigrationSpec},
    numbers::Contested,
    resources::{
        Attachment, Image, Instance, Network, Node, Pool, Port, Resource, Snapshot, Volume,
    },
    unread::{Told, Unread},
};

/// The label that says from which nodes a guest was taken. A node ends what still
/// runs there because of it, so it is said of a guest that is another's.
const FENCED_FROM: &str = "velstra.io/fenced-from";

/// How long after its end a move still counts, in milliseconds. The move and the
/// guest are read one after the other, and the end of the one may be seen before
/// the guest is seen where it went.
const ENDED_JUST_NOW: u64 = 60_000;

/// How much of an object an agent is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extent {
    Whole,
    Short,
    Nothing,
}

/// One collection as it was read: what is in it, and what is there and could not
/// be read.
#[derive(Clone, Copy, Default)]
pub struct Page<'a> {
    pub objects: &'a [Arc<Value>],
    pub unread: &'a [Unread],
}

/// What one agent is told.
///
/// [`Share::of_node`] and [`Share::of_pool`] work out the first half from what the
/// agent holds. The rest depends on objects only some questions need, and is
/// filled in by whoever has them.
#[derive(Clone, Debug)]
pub struct Share {
    who: Assignee,
    guests: BTreeSet<String>,
    ports: BTreeSet<String>,
    networks: BTreeSet<String>,
    subnets: BTreeSet<String>,
    groups: BTreeSet<String>,
    images: BTreeSet<String>,
    classes: BTreeSet<String>,
    backups: BTreeSet<String>,
    doubts: BTreeSet<String>,
    until: Option<Timestamp>,
    /// The backup targets its captures and backups name.
    pub targets: BTreeSet<String>,
    /// Where the images it needs come from.
    pub sources: BTreeSet<String>,
    /// What it has of images, by the name the bytes are filed under, or `None`
    /// when it cannot be told.
    pub on_disk: Option<BTreeSet<String>>,
    /// The networks a gateway announces, or `None` on a node that is none.
    pub announces: Option<BTreeSet<String>>,
    /// The numbers of the networks it is told whole.
    numbers: Contested,
    /// Whether it takes part in the cell's Ceph cluster.
    pub is_in_ceph: bool,
    /// Whether a list has what is attached to a guest that moves.
    lists_moves: bool,
}

impl Share {
    /// What an agent is told that holds nothing.
    pub fn empty(who: Assignee) -> Self {
        Self {
            who,
            guests: BTreeSet::new(),
            ports: BTreeSet::new(),
            networks: BTreeSet::new(),
            subnets: BTreeSet::new(),
            groups: BTreeSet::new(),
            images: BTreeSet::new(),
            classes: BTreeSet::new(),
            backups: BTreeSet::new(),
            doubts: BTreeSet::new(),
            until: None,
            targets: BTreeSet::new(),
            sources: BTreeSet::new(),
            on_disk: Some(BTreeSet::new()),
            announces: None,
            numbers: Contested::default(),
            is_in_ceph: false,
            lists_moves: false,
        }
    }

    /// The same, where a list also has what is attached to a guest that moves from
    /// or to this node, and not only what is this node's own.
    pub fn listing_moves(self) -> Self {
        Self {
            lists_moves: true,
            ..self
        }
    }

    /// From the moves, guests and ports of the cell, read in this order: what a
    /// guest needs is then never older than what says that it comes.
    pub fn of_node(
        node: &str,
        migrations: Page,
        instances: Page,
        ports: Page,
        now: Timestamp,
    ) -> Self {
        let mut share = Self::empty(Assignee::Node(node.to_string()));
        share.add_moves(node, migrations, now);
        share.add_guests(node, instances);
        share.add_ports(node, ports);
        share
    }

    /// From the volumes of the cell.
    pub fn of_pool(pool: &str, volumes: Page) -> Self {
        let mut share = Self::empty(Assignee::Pool(pool.to_string()));
        let who = share.who.clone();
        for volume in volumes.objects {
            if concerns_assignee(volume, &who) {
                share.images.extend(text(volume, "source_image"));
                share.backups.extend(text(volume, "source_backup"));
            }
        }
        for volume in volumes.unread {
            if may_concern_assignee(volume, &who) {
                let images = named(volume, "spec/source_image");
                let backups = named(volume, "spec/source_backup");
                share.take(volume, images, |s| &mut s.images);
                share.take(volume, backups, |s| &mut s.backups);
            }
        }
        share
    }

    /// The guests of moves with this node at either end that are not over.
    fn add_moves(&mut self, node: &str, migrations: Page, now: Timestamp) {
        for migration in migrations.objects {
            if !concerns(migration, node) {
                continue;
            }
            let ended = migration["status"]["completed_at"].as_u64();
            let until = ended.map(|at| Timestamp(at.saturating_add(ENDED_JUST_NOW)));
            if until.is_some_and(|until| until <= now) {
                continue;
            }
            self.guests.extend(text(migration, "instance"));
            self.until = self.until.into_iter().chain(until).min();
        }
        for migration in migrations.unread {
            if migration.may_concern_node(node) {
                self.take(migration, named(migration, "spec/instance"), |s| {
                    &mut s.guests
                });
            }
        }
    }

    fn add_guests(&mut self, node: &str, instances: Page) {
        for instance in instances.objects {
            let Some(name) = name_of(instance) else {
                continue;
            };
            if !concerns(instance, node) && !self.guests.contains(&name) {
                continue;
            }
            self.guests.insert(name);
            self.ports.extend(texts(instance, "ports"));
            self.networks.extend(texts(instance, "networks"));
            self.images.extend(text(instance, "image"));
            // A class is asked for when a guest starts. So of a guest that only comes
            // here none is needed yet, and one that cannot be read does not start.
            if concerns(instance, node) {
                self.classes.extend(texts(instance, "devices"));
            }
        }
        for instance in instances.unread {
            if !instance.may_concern_node(node) && !self.guests.contains(&instance.name) {
                continue;
            }
            self.take(instance, all_named(instance, "spec/ports"), |s| {
                &mut s.ports
            });
            self.take(instance, named(instance, "spec/image"), |s| &mut s.images);
        }
    }

    fn add_ports(&mut self, node: &str, ports: Page) {
        for port in ports.objects {
            let Some(name) = name_of(port) else {
                continue;
            };
            if !concerns(port, node) && !self.ports.contains(&name) {
                continue;
            }
            self.ports.insert(name);
            self.networks.extend(text(port, "network"));
            self.subnets.extend(text(port, "subnet"));
            self.groups.extend(texts(port, "security_groups"));
        }
        for port in ports.unread {
            if !port.may_concern_node(node) && !self.ports.contains(&port.name) {
                continue;
            }
            self.ports.insert(port.name.clone());
            self.take(port, named(port, "spec/network"), |s| &mut s.networks);
            self.take(port, named(port, "spec/subnet"), |s| &mut s.subnets);
            self.take(port, all_named(port, "spec/security_groups"), |s| {
                &mut s.groups
            });
        }
    }

    /// What an unreadable object names, or that it does not say.
    fn take(
        &mut self,
        from: &Unread,
        found: Option<Vec<String>>,
        into: impl Fn(&mut Self) -> &mut BTreeSet<String>,
    ) {
        match found {
            Some(names) => into(self).extend(names),
            None => {
                self.doubts.insert(from.name.clone());
            }
        }
    }

    pub fn who(&self) -> &Assignee {
        &self.who
    }

    /// When this has to be worked out again, though nothing changed.
    pub fn until(&self) -> Option<Timestamp> {
        self.until
    }

    /// The guests that are told whole.
    pub fn guests(&self) -> &BTreeSet<String> {
        &self.guests
    }

    /// The security groups its ports are in.
    pub fn groups(&self) -> &BTreeSet<String> {
        &self.groups
    }

    /// The images its guests or volumes are made from.
    pub fn images(&self) -> &BTreeSet<String> {
        &self.images
    }

    /// The objects that may be this agent's and do not say what they need. All
    /// they may need is told.
    pub fn doubts(&self) -> &BTreeSet<String> {
        &self.doubts
    }

    /// A security group a rule of one of its own admits. One level, like
    /// membership itself.
    pub fn add_group(&mut self, name: &str) {
        self.groups.insert(name.to_string());
    }

    /// A security group of its own that nobody could read, and that may admit any.
    pub fn doubt(&mut self, name: &str) {
        self.doubts.insert(name.to_string());
    }

    /// The subnets of what is in front of its ports, balancers or floating IPs. A
    /// node carries an address only when it can see that its subnet holds it.
    pub fn add_subnets_of(&mut self, kind: &str, fronts: Page) {
        let told: Vec<String> = fronts
            .objects
            .iter()
            .filter(|front| self.extent(kind, front) == Extent::Whole)
            .filter_map(|front| text(front, "subnet"))
            .chain(
                fronts
                    .unread
                    .iter()
                    .filter(|front| self.may_be_told(kind, front))
                    .filter_map(|front| named(front, "spec/subnet"))
                    .flatten(),
            )
            .collect();
        self.subnets.extend(told);
    }

    /// The network of a subnet it needs.
    pub fn add_network(&mut self, name: &str) {
        self.networks.insert(name.to_string());
    }

    /// The networks its guests and their ports are on.
    pub fn networks(&self) -> &BTreeSet<String> {
        &self.networks
    }

    /// A network, for its number if it is one this agent is told whole. A node goes
    /// by the number, so it has to hear of every other that may have the same.
    pub fn add_number(&mut self, network: &Value) {
        let Some(name) = name_of(network) else {
            return;
        };
        if self.needs("networks", &name, network) && !self.numbers.add(network) {
            self.doubts.insert(name);
        }
    }

    /// The subnets its ports are on.
    pub fn subnets(&self) -> &BTreeSet<String> {
        &self.subnets
    }

    /// The backups and their targets, for a pool.
    pub fn add_backups(&mut self, backups: Page) {
        for backup in backups.objects {
            if self.is_my_backup(backup) {
                self.targets.extend(text(backup, "target"));
            }
        }
        for backup in backups.unread {
            if self.may_be_my_backup(backup) {
                self.take(backup, named(backup, "spec/target"), |s| &mut s.targets);
            }
        }
    }

    /// The targets of the captures on this node.
    pub fn add_captures(&mut self, captures: Page) {
        let who = self.who.clone();
        for capture in captures.objects {
            if concerns_assignee(capture, &who) {
                self.targets.extend(text(capture, "target"));
            }
        }
        for capture in captures.unread {
            if may_concern_assignee(capture, &who) {
                self.take(capture, named(capture, "spec/target"), |s| &mut s.targets);
            }
        }
    }

    /// Ports of a guest that is told whole, read by name.
    pub fn add_guest(&mut self, guest: &Value) {
        self.guests.extend(name_of(guest));
        self.ports.extend(texts(guest, "ports"));
    }

    fn is_my_backup(&self, backup: &Value) -> bool {
        concerns_assignee(backup, &self.who)
            || backup["status"]["agent"].as_str() == Some(self.who.id())
            || name_of(backup).is_some_and(|name| self.backups.contains(&name))
    }

    fn may_be_my_backup(&self, backup: &Unread) -> bool {
        may_concern_assignee(backup, &self.who)
            || backup.may_be("status/agent", self.who.id())
            || self.backups.contains(&backup.name)
    }

    /// Whether something that did not say what it needs may need `name`: it is in
    /// the same project, or in none.
    fn may_be_needed(&self, name: &str) -> bool {
        self.doubts
            .iter()
            .any(|doubt| match (project_of(doubt), project_of(name)) {
                (Some(of), Some(project)) => of == project,
                _ => true,
            })
    }

    /// How much this agent is told when it asks for an object by name.
    pub fn extent(&self, kind: &str, object: &Value) -> Extent {
        let Some(name) = name_of(object) else {
            return Extent::Nothing;
        };
        if is_assigned_to(kind, &self.who) {
            return match self.is_told_assigned(kind, &name, object) {
                true => Extent::Whole,
                false => Extent::Short,
            };
        }
        match (kind, &self.who) {
            ("nodes", Assignee::Node(me)) | ("pools", Assignee::Pool(me)) => {
                match name.rsplit('/').next() == Some(me.as_str()) {
                    true => Extent::Whole,
                    false => Extent::Short,
                }
            }
            ("images", _) => self.of_image(&name, object),
            ("networks", _) if !self.needs(kind, &name, object) => {
                match self.numbers.may_be_of(object) {
                    true => Extent::Short,
                    false => Extent::Nothing,
                }
            }
            _ => match self.needs(kind, &name, object) {
                true => Extent::Whole,
                false => Extent::Nothing,
            },
        }
    }

    /// The same in a list, where what is assigned to another is not in at all.
    pub fn extent_in_list(&self, kind: &str, object: &Value) -> Extent {
        match is_assigned_to(kind, &self.who) {
            true if concerns_assignee(object, &self.who) => Extent::Whole,
            true if self.lists_moves => match self.extent(kind, object) {
                Extent::Whole => Extent::Whole,
                _ => Extent::Nothing,
            },
            true => Extent::Nothing,
            // Another pool is asked for by name, by who restores a backup of it.
            false if kind == "pools" && self.extent(kind, object) == Extent::Short => {
                Extent::Nothing
            }
            false => self.extent(kind, object),
        }
    }

    fn is_told_assigned(&self, kind: &str, name: &str, object: &Value) -> bool {
        concerns_assignee(object, &self.who)
            || match kind {
                "instances" => self.guests.contains(name),
                "ports" => self.ports.contains(name),
                "attachments" => {
                    text(object, "instance").is_some_and(|guest| self.guests.contains(&guest))
                }
                _ => false,
            }
            || self.may_be_needed(name)
    }

    /// An image is told short where only its bytes are: the agent clears away the
    /// bytes of images the cell no longer has.
    fn of_image(&self, name: &str, image: &Value) -> Extent {
        if self.images.contains(name) || self.may_be_needed(name) {
            return Extent::Whole;
        }
        let stored = image["spec"]["digest"].as_str().and_then(stored_name);
        match &self.who {
            // What a pool has on its disk is said nowhere.
            Assignee::Pool(_) => Extent::Short,
            Assignee::Node(_) => match (&self.on_disk, stored) {
                (Some(on_disk), Some(stored)) if !on_disk.contains(&stored) => Extent::Nothing,
                _ => Extent::Short,
            },
        }
    }

    fn needs(&self, kind: &str, name: &str, object: &Value) -> bool {
        match (kind, &self.who) {
            ("ceph-clusters", Assignee::Node(_)) => true,
            ("device-classes", Assignee::Node(_)) => self.names_class(name),
            ("captures" | "bgp-peers" | "console-sessions", Assignee::Node(me)) => {
                concerns(object, me)
            }
            ("backups", Assignee::Pool(_)) => self.is_my_backup(object) || self.may_be_needed(name),
            ("backup-targets", _) => self.needs_target(name, object),
            ("networks", _) => {
                self.networks.contains(name)
                    || self.may_be_needed(name)
                    || self.announces.is_some() && object["spec"]["external"] == json!(true)
            }
            ("subnets", _) => {
                let network = text(object, "network").unwrap_or_default();
                let announced = self.announces.as_ref();
                self.subnets.contains(name)
                    || self.may_be_needed(name)
                    || announced.is_some_and(|networks| networks.contains(&network))
            }
            ("security-groups", _) => self.groups.contains(name) || self.may_be_needed(name),
            ("load-balancers", _) => {
                texts(object, "members").any(|port| self.ports.contains(&port))
                    || text(object, "subnet").is_some_and(|subnet| self.subnets.contains(&subnet))
                    || self.may_be_needed(name)
            }
            ("floatingips", _) => {
                let port = text(object, "port");
                self.may_be_needed(name)
                    || port
                        .is_some_and(|port| self.announces.is_some() || self.ports.contains(&port))
            }
            _ => false,
        }
    }

    /// Whether one of its guests asks for this device class. A guest names it by its id.
    fn names_class(&self, name: &str) -> bool {
        let id = name.strip_prefix("device-classes/");
        id.is_some_and(|id| self.classes.contains(id))
    }

    /// The ones it reports on, writes to or reads from, and the ones an image it
    /// needs lies on.
    fn needs_target(&self, name: &str, target: &Value) -> bool {
        let agent = |half: &str| target[half]["agent"].as_str();
        let is_agent = matches!(self.who, Assignee::Pool(_))
            && [agent("spec"), agent("status")].contains(&Some(self.who.id()));
        let path = target["spec"]["path"].as_str().unwrap_or_default();
        is_agent
            || self.targets.contains(name)
            || !self.doubts.is_empty()
            || self.sources.iter().any(|source| lies_under(source, path))
    }

    fn may_be_of_a_move(&self, unread: &Unread) -> bool {
        self.guests
            .iter()
            .any(|guest| unread.may_be("spec/instance", guest))
    }

    /// Whether this agent is told that an object is there which nobody could read.
    ///
    /// It is, unless the object still says that it is none of this agent's.
    pub fn may_be_told(&self, kind: &str, unread: &Unread) -> bool {
        if is_assigned_to(kind, &self.who) {
            return may_concern_assignee(unread, &self.who)
                || self.lists_moves && self.may_be_of_a_move(unread);
        }
        let name = unread.name.as_str();
        match (kind, &self.who) {
            ("nodes" | "ceph-clusters", Assignee::Node(_)) => true,
            ("device-classes", Assignee::Node(_)) => self.names_class(name),
            ("pools", Assignee::Pool(me)) => name.rsplit('/').next() == Some(me.as_str()),
            ("captures" | "bgp-peers" | "console-sessions", Assignee::Node(me)) => {
                unread.may_concern_node(me)
            }
            ("backups", Assignee::Pool(_)) => self.may_be_my_backup(unread),
            ("backup-targets" | "images", _) => true,
            ("networks", _) => {
                self.networks.contains(name)
                    || self.announces.is_some()
                    || self.may_be_needed(name)
                    || self.numbers.may_be_of_unread(unread)
            }
            ("subnets", _) => {
                self.subnets.contains(name) || self.announces.is_some() || self.may_be_needed(name)
            }
            ("security-groups", _) => self.groups.contains(name) || self.may_be_needed(name),
            ("load-balancers" | "floatingips", _) => {
                self.announces.is_some()
                    || self.may_be_needed(name)
                    || self.ports.iter().any(|port| unread.is_beside(port))
            }
            _ => false,
        }
    }

    /// Whether names on this subnet are asked for here.
    pub fn has_subnet(&self, name: &str) -> bool {
        self.subnets.contains(name) || self.may_be_needed(name)
    }

    /// Another's object, as far as this agent has to know of it.
    pub fn shorten(&self, kind: &str, object: &Value) -> Option<Value> {
        let mut short = blank(kind, object)?;
        let mut kept: Vec<&str> = match kind {
            "instances" | "ports" | "attachments" => vec!["spec/node", "status/node"],
            "migrations" => vec!["status/node"],
            "volumes" | "snapshots" => vec!["spec/pool", "status/pool"],
            "nodes" => vec![
                "spec/roles",
                "spec/gateway",
                "status/console_endpoint",
                "status/reached_at",
            ],
            "pools" => vec!["spec/backend", "status/backend"],
            "images" => vec!["spec/digest", "spec/format"],
            "networks" => vec!["spec/vni"],
            _ => return None,
        };
        // Whose the number is, follows from when they were made. Nothing else of it is
        // said, and so not that it is being deleted.
        if kind == "networks" {
            short["meta"]["created_at"] = object["meta"]["created_at"].clone();
            short["meta"]["deleted_at"] = Value::Null;
        }
        if self.is_in_ceph && kind == "nodes" {
            kept.extend(["status/ceph", "status/devices", "status/last_heartbeat"]);
        }
        for path in kept {
            let (half, field) = path.split_once('/')?;
            if let Some(value) = object[half].get(field) {
                short[half][field] = value.clone();
            }
        }
        // The client files come from the cluster, not from its nodes.
        if let Some(ceph) = short["status"]["ceph"].as_object_mut() {
            ceph.remove("client_conf");
            ceph.remove("client_keyring");
        }
        Some(short)
    }
}

/// Whether an object was told in short. A stored one has a generation from the start.
pub fn is_short(meta: &Meta) -> bool {
    meta.generation == 0
}

/// An object of this kind with the name, identity and revision of `object`, and
/// nothing else in it.
fn blank(kind: &str, object: &Value) -> Option<Value> {
    let name = ResourceName::parse(&name_of(object)?).ok()?;
    let of = &object["meta"];
    let mut meta = Meta::new(name, Placement::new("", ""));
    meta.uid = of["uid"].as_str().unwrap_or_default().to_string();
    meta.placement = serde_json::from_value(of["placement"].clone()).unwrap_or(meta.placement);
    meta.revision = Revision(of["revision"].as_u64().unwrap_or_default());
    meta.generation = 0;
    meta.created_at = Default::default();
    meta.deleted_at = serde_json::from_value(of["deleted_at"].clone()).unwrap_or_default();
    if let Some(from) = of["labels"][FENCED_FROM].as_str() {
        meta.labels
            .insert(FENCED_FROM.to_string(), from.to_string());
    }
    match kind {
        "instances" => empty(Instance::new(meta, Default::default(), Default::default())),
        "ports" => empty(Port::new(meta, Default::default(), Default::default())),
        "attachments" => empty(Attachment::new(
            meta,
            Default::default(),
            Default::default(),
        )),
        "migrations" => empty(Migration::new(
            meta,
            MigrationSpec::default(),
            Default::default(),
        )),
        "volumes" => empty(Volume::new(meta, Default::default(), Default::default())),
        "snapshots" => empty(Snapshot::new(meta, Default::default(), Default::default())),
        "nodes" => empty(Node::new(meta, Default::default(), Default::default())),
        "pools" => empty(Pool::new(meta, Default::default(), Default::default())),
        "images" => empty(Image::new(meta, Default::default(), Default::default())),
        "networks" => empty(Network::new(meta, Default::default(), Default::default())),
        _ => None,
    }
}

fn empty<S: Serialize, T: Serialize>(resource: Resource<S, T>) -> Option<Value> {
    let mut document = serde_json::to_value(resource).ok()?;
    for half in ["spec", "status"] {
        if !document[half].is_object() {
            document[half] = Value::Object(Map::new());
        }
    }
    Some(document)
}

/// Whether the file an image comes from is below this path.
fn lies_under(source: &str, path: &str) -> bool {
    let path = path.trim_end_matches('/');
    !path.is_empty()
        && source
            .strip_prefix("file://")
            .and_then(|file| file.strip_prefix(path))
            .is_some_and(|rest| rest.starts_with('/'))
}

fn project_of(name: &str) -> Option<&str> {
    let rest = name.strip_prefix("projects/")?;
    let end = rest.find('/')?;
    Some(&rest[..end])
}

/// The name in either spelling: as text, or as it is stored.
fn name_of(object: &Value) -> Option<String> {
    let name = &object["meta"]["name"];
    if let Some(text) = name.as_str() {
        return Some(text.to_string());
    }
    let segments = name["segments"].as_array()?.iter();
    let segments: Option<Vec<&str>> = segments.map(Value::as_str).collect();
    Some(segments?.join("/"))
}

/// A field of the spec that names another object.
fn text(object: &Value, field: &str) -> Option<String> {
    let name = object["spec"][field].as_str()?;
    (!name.is_empty()).then(|| name.to_string())
}

fn texts<'a>(object: &'a Value, field: &str) -> impl Iterator<Item = String> + 'a {
    let listed = object["spec"][field].as_array().into_iter().flatten();
    listed.filter_map(Value::as_str).map(String::from)
}

/// What a field of an unreadable object names, or `None` when it does not say.
fn named(object: &Unread, path: &str) -> Option<Vec<String>> {
    match object.text(path) {
        Told::Is(name) => Some(vec![name.to_string()]),
        Told::Nothing => Some(Vec::new()),
        Told::Unknown => None,
    }
}

fn all_named(object: &Unread, path: &str) -> Option<Vec<String>> {
    match object.texts(path) {
        Told::Is(names) => Some(names.into_iter().map(String::from).collect()),
        Told::Nothing => Some(Vec::new()),
        Told::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Timestamp = Timestamp(1_000_000);

    fn named(name: &str, spec: Value, status: Value) -> Arc<Value> {
        Arc::new(json!({ "meta": { "name": name }, "spec": spec, "status": status }))
    }

    /// `node-a`, with these moves, guests and ports, and none unreadable.
    fn of_node(moves: &[Arc<Value>], guests: &[Arc<Value>], ports: &[Arc<Value>]) -> Share {
        let page = |objects| Page {
            objects,
            unread: &[],
        };
        Share::of_node("node-a", page(moves), page(guests), page(ports), NOW)
    }

    fn arrival(completed_at: Value) -> Arc<Value> {
        let spec = json!({ "instance": "projects/p/instances/i", "from_node": "node-b",
                           "to_node": "node-a" });
        let status = json!({ "completed_at": completed_at });
        named("projects/p/migrations/m", spec, status)
    }

    #[test]
    fn a_move_counts_until_a_minute_after_its_end() {
        let guest = named("projects/p/instances/i", json!({}), json!({}));
        for (ended, counts, until) in [
            (Value::Null, true, None),
            (json!(NOW.0 - 1), true, Some(Timestamp(NOW.0 + 59_999))),
            (json!(NOW.0 - 60_000), false, None),
        ] {
            let share = of_node(&[arrival(ended.clone())], &[], &[]);
            assert_eq!(share.until(), until, "{ended}");
            let extent = share.extent("instances", &guest);
            assert_eq!(extent == Extent::Whole, counts, "{ended}");
            assert_eq!(share.extent_in_list("instances", &guest), Extent::Nothing);
        }
    }

    /// A port of a guest here is told even when it says nothing of a node.
    #[test]
    fn what_a_guest_names_is_needed() {
        let guest = named(
            "projects/p/instances/i",
            json!({ "node": "node-a", "ports": ["projects/p/ports/x"],
                    "networks": ["projects/p/networks/of-the-guest"] }),
            json!({}),
        );
        let port = named(
            "projects/p/ports/x",
            json!({ "network": "projects/p/networks/of-the-port" }),
            json!({}),
        );
        let share = of_node(&[], &[guest], std::slice::from_ref(&port));
        assert_eq!(share.extent("ports", &port), Extent::Whole);
        for (id, extent) in [
            ("of-the-guest", Extent::Whole),
            ("of-the-port", Extent::Whole),
            ("other", Extent::Nothing),
        ] {
            let network = named(&format!("projects/p/networks/{id}"), json!({}), json!({}));
            assert_eq!(share.extent("networks", &network), extent, "{id}");
        }
    }

    #[test]
    fn what_does_not_say_what_it_needs_needs_all_of_its_project() {
        let group = |of: &str| {
            let name = format!("projects/{of}/security-groups/g");
            named(&name, json!({}), json!({}))
        };
        for (port, needs) in [
            (
                json!({ "spec": { "node": "node-b" }, "status": { "node": null } }),
                false,
            ),
            (
                json!({ "spec": { "node": "node-a", "network": "", "subnet": "",
                                  "security_groups": [] } }),
                false,
            ),
            (
                json!({ "spec": { "node": "node-a", "security_groups": 7 } }),
                true,
            ),
            (json!({}), true),
        ] {
            let unread = [Unread::document("projects/p/ports/x", port.clone())];
            let ports = Page {
                objects: &[],
                unread: &unread,
            };
            let none = Page::default();
            let share = Share::of_node("node-a", none, none, ports, NOW);
            let is_told = share.extent("security-groups", &group("p")) == Extent::Whole;
            assert_eq!(is_told, needs, "{port}");
            let extent = share.extent("security-groups", &group("q"));
            assert_eq!(extent, Extent::Nothing, "{port}");
        }
    }

    /// Short is a document of its kind, or an agent that reads it fails.
    #[test]
    fn a_short_document_is_a_whole_one_of_its_kind() {
        fn check<S, T>(kind: &str)
        where
            S: Default + Serialize + serde::de::DeserializeOwned,
            T: Default + Serialize + serde::de::DeserializeOwned,
        {
            let name = format!("projects/p/{kind}/x").parse().unwrap();
            let meta = Meta::new(name, Placement::new("eu", "cell-1"));
            let uid = meta.uid.clone();
            let object = Resource::new(meta, S::default(), T::default());
            let share = Share::empty(Assignee::Node("node-a".into()));
            let object = serde_json::to_value(object).unwrap();
            let short = share.shorten(kind, &object).expect(kind);
            let read: Resource<S, T> = serde_json::from_value(short).expect(kind);
            assert_eq!(read.meta.uid, uid, "{kind}");
        }
        use crate::{migration::MigrationStatus, resources::*};
        check::<InstanceSpec, InstanceStatus>("instances");
        check::<PortSpec, PortStatus>("ports");
        check::<AttachmentSpec, AttachmentStatus>("attachments");
        check::<MigrationSpec, MigrationStatus>("migrations");
        check::<VolumeSpec, VolumeStatus>("volumes");
        check::<SnapshotSpec, SnapshotStatus>("snapshots");
        check::<NodeSpec, NodeStatus>("nodes");
        check::<PoolSpec, PoolStatus>("pools");
        check::<ImageSpec, ImageStatus>("images");
        check::<NetworkSpec, NetworkStatus>("networks");
    }

    #[test]
    fn a_file_lies_under_a_path_and_not_under_one_that_begins_like_it() {
        for (source, path, does) in [
            ("file:///srv/a/os.raw", "/srv/a", true),
            ("file:///srv/a/os.raw", "/srv/a/", true),
            ("file:///srv/ab/os.raw", "/srv/a", false),
            ("https:///srv/a/os.raw", "/srv/a", false),
            ("file:///srv/a/os.raw", "", false),
        ] {
            assert_eq!(lies_under(source, path), does, "{source} under {path}");
        }
    }
}
