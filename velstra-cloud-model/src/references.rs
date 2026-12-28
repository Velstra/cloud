//! Which field names another object, and whose that may be.
//!
//! A field that names an object lets whoever fills it in reach that object, so
//! what it may name is not a matter of what its writer can read. There is one
//! row here for every such field of every kind. The API asks before it writes,
//! and the controllers and the agents ask again before they act on what is
//! stored.
//!
//! [`NAMES_NOTHING`] lists the other fields. A field that is on neither list
//! fails a test of the API, so a new one is decided on here.

use std::fmt;

use serde::Serialize;
use serde_json::Value;

use crate::{meta::ResourceName, resources::Resource, unread::Unread};

/// How a field spells what it names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// `node-a`, an id on its own.
    BareId,
    /// `projects/p1/volumes/v1`, the whole name.
    Name,
}

/// Whose object a field may name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Whose {
    /// One of the same project; for an object of the cell, one of the cell.
    Beside,
    /// One of the same project, or one the cell has for every project.
    BesideOrTheCells,
    /// The same, or an image its owner shares with the project.
    Shared,
    /// One of the cell. Whether a project may use it is said by the project's
    /// policy, by the object itself, or by the field being an operator's.
    TheCells,
}

/// One field that names an object.
#[derive(Clone, Copy, Debug)]
pub struct Reference {
    /// The kind that has the field.
    pub kind: &'static str,
    /// The field in the model's spelling, with `/` into what it holds. Lists on
    /// the way are walked.
    pub field: &'static str,
    pub form: Form,
    /// The collections it can name something of.
    pub into: &'static [&'static str],
    pub whose: Whose,
    /// Whether what is named has to stay for as long as it is named.
    pub is_held: bool,
}

const fn name(
    kind: &'static str,
    field: &'static str,
    into: &'static [&'static str],
    whose: Whose,
) -> Reference {
    Reference {
        kind,
        field,
        form: Form::Name,
        into,
        whose,
        is_held: false,
    }
}

const fn id(kind: &'static str, field: &'static str, into: &'static [&'static str]) -> Reference {
    Reference {
        kind,
        field,
        form: Form::BareId,
        into,
        whose: Whose::TheCells,
        is_held: false,
    }
}

const fn held(reference: Reference) -> Reference {
    Reference {
        is_held: true,
        ..reference
    }
}

/// Every field that names an object.
pub const REFERENCES: &[Reference] = {
    use Whose::*;
    &[
        held(name("attachments", "volume", &["volumes"], Beside)),
        held(name("attachments", "instance", &["instances"], Beside)),
        held(id("attachments", "node", &["nodes"])),
        held(name("backup-schedules", "volume", &["volumes"], Beside)),
        held(name(
            "backup-schedules",
            "target",
            &["backup-targets"],
            TheCells,
        )),
        id("backup-targets", "agent", &["pools"]),
        held(name("backups", "volume", &["volumes"], Beside)),
        held(name("backups", "target", &["backup-targets"], TheCells)),
        held(id("backups", "pool", &["pools"])),
        id("bgp-peers", "node", &["nodes"]),
        name("captures", "instance", &["instances"], Beside),
        name("captures", "target", &["backup-targets"], TheCells),
        id("captures", "node", &["nodes"]),
        id("ceph-clusters", "monitors", &["nodes"]),
        id("ceph-clusters", "osds/node", &["nodes"]),
        name("console-sessions", "instance", &["instances"], Beside),
        id("console-sessions", "node", &["nodes"]),
        id("enrollments", "node", &["nodes"]),
        id("enrollments", "pool", &["pools"]),
        // An address is the project's own, or one from a pool of the cell.
        held(name(
            "floatingips",
            "subnet",
            &["subnets"],
            BesideOrTheCells,
        )),
        held(name("floatingips", "port", &["ports"], Beside)),
        name("floatingips", "instance", &["instances"], Beside),
        held(name(
            "folders",
            "parent",
            &["projects", "folders"],
            TheCells,
        )),
        name("images", "from", &["images"], Shared),
        name("images", "replacement", &["images"], Shared),
        held(id("instances", "node", &["nodes"])),
        held(name("instances", "image", &["images"], Shared)),
        held(name("instances", "ports", &["ports"], Beside)),
        name("instances", "networks", &["networks", "subnets"], Beside),
        name("instances", "volumes", &["volumes"], Beside),
        name("instances", "boot_volume", &["volumes"], Beside),
        id("instances", "flavor", &["flavors"]),
        id("instances", "devices", &["device-classes"]),
        held(name(
            "load-balancers",
            "network",
            &["networks"],
            BesideOrTheCells,
        )),
        held(name(
            "load-balancers",
            "subnet",
            &["subnets"],
            BesideOrTheCells,
        )),
        held(name("load-balancers", "members", &["ports"], Beside)),
        name("load-balancers", "draining", &["ports"], Beside),
        id("maintenance-windows", "node", &["nodes"]),
        held(name("migrations", "instance", &["instances"], Beside)),
        held(id("migrations", "from_node", &["nodes"])),
        held(id("migrations", "to_node", &["nodes"])),
        id("pools", "node", &["nodes"]),
        held(name("ports", "network", &["networks"], Beside)),
        held(name("ports", "subnet", &["subnets"], Beside)),
        held(name(
            "ports",
            "security_groups",
            &["security-groups"],
            Beside,
        )),
        id("ports", "node", &["nodes"]),
        held(name(
            "projects",
            "parent",
            &["projects", "folders"],
            TheCells,
        )),
        name("rollouts", "release", &["releases"], TheCells),
        id("rollouts", "nodes", &["nodes"]),
        held(name("routers", "networks", &["networks"], Beside)),
        name(
            "security-groups",
            "rules/remote/group",
            &["security-groups"],
            Beside,
        ),
        held(name("snapshot-schedules", "volume", &["volumes"], Beside)),
        held(id("snapshots", "pool", &["pools"])),
        held(name("subnets", "network", &["networks"], Beside)),
        // A volume is filled from what the cell has for everybody, and not from
        // what another project shares to boot from.
        held(name(
            "volumes",
            "source_image",
            &["images"],
            BesideOrTheCells,
        )),
        held(name("volumes", "source_snapshot", &["snapshots"], Beside)),
        held(name("volumes", "source_backup", &["backups"], Beside)),
        held(id("volumes", "pool", &["pools"])),
    ]
};

/// The other fields: numbers, settings and text that is looked up nowhere.
///
/// Some join objects all the same, and are only ever compared inside a project:
/// `backups.schedule` and the `schedule_uid` of both kinds of copy say which
/// schedule made one, and the groups of `instances.placement_policy` say which guests stand
/// apart. Projects are named by `images.shared_with` and `pools.projects`, and
/// people by `bindings`, which grants something to them and takes nothing.
pub const NAMES_NOTHING: &[(&str, &[&str])] = &[
    ("attachments", &["at", "read_only", "limits", "only_on"]),
    (
        "audit",
        &[
            "kind",
            "subject",
            "subject_uid",
            "target",
            "verb",
            "detail",
            "at",
        ],
    ),
    ("backup-schedules", &["every_hours", "keep"]),
    (
        "backup-targets",
        &["kind", "path", "accepting", "verify_every_hours"],
    ),
    ("backups", &["schedule", "schedule_uid"]),
    (
        "bgp-peers",
        &[
            "peer",
            "peer_as",
            "local_as",
            "description",
            "password",
            "multihop",
        ],
    ),
    ("captures", &["label"]),
    (
        "ceph-clusters",
        &["public_network", "cluster_network", "pools", "paused"],
    ),
    (
        "console-sessions",
        &[
            "subject",
            "subject_uid",
            "ticket_sha256",
            "expires_at",
            "read_only",
            "kind",
        ],
    ),
    ("device-classes", &["matches", "description"]),
    (
        "enrollments",
        &[
            "runs_guests",
            "serves_storage",
            "is_control_plane",
            "approved",
            "refused",
        ],
    ),
    (
        "flavors",
        &["vcpus", "memory_mib", "root_disk_gib", "description"],
    ),
    ("floatingips", &["address", "delivery", "announce"]),
    ("folders", &["display_name", "bindings"]),
    (
        "image-sources",
        &[
            "family",
            "url",
            "checksums",
            "every_ms",
            "keep",
            "paused",
            "format",
        ],
    ),
    (
        "images",
        &[
            "family",
            "version",
            "digest",
            // Written down by the capture, and followed only as far as the
            // capture itself, which is found in the image's own project.
            "source_instance",
            "format",
            "size_bytes",
            "source_url",
            "signature",
            "state",
            "shared_with",
        ],
    ),
    (
        "instances",
        &[
            "vcpus",
            "memory_mib",
            "root_disk_gib",
            "desired_state",
            "ssh_keys",
            "user_data",
            "placement_policy",
            "start_order",
            "start_delay_s",
            "on_node_loss",
            "console",
            "machine_type",
        ],
    ),
    ("load-balancers", &["vip", "listeners", "session_affinity"]),
    (
        "maintenance-windows",
        &["starts_at", "minutes", "drain", "note"],
    ),
    (
        "migrations",
        &["mode", "downtime_ms", "timeout_s", "connections"],
    ),
    (
        "networks",
        &["vni", "mtu", "external", "host_bridge", "announce"],
    ),
    (
        "nodes",
        &[
            "roles",
            "schedulable",
            "evacuate",
            "labels",
            "fence_after_s",
            "vcpu_overcommit",
            "gateway",
            "cpu_baseline",
            "wanted",
        ],
    ),
    // What a request was about, which may be anything.
    (
        "operations",
        &["target", "target_generation", "verb", "requested_by"],
    ),
    (
        "pools",
        &[
            "scope",
            "backend",
            "backend_target",
            "thin_pool",
            "accepting",
            "labels",
            "projects",
            "volume_ceiling",
        ],
    ),
    ("ports", &["address", "mac", "rate_limit_mbit"]),
    (
        "projects",
        &["display_name", "quota", "policy", "bindings", "cell"],
    ),
    ("releases", &["url"]),
    ("roles", &["display_name", "description", "grants"]),
    ("rollouts", &["evacuate", "max_unavailable", "paused"]),
    ("snapshot-schedules", &["every_hours", "keep"]),
    ("snapshots", &["schedule_uid"]),
    ("subnets", &["cidr", "gateway", "dns", "reserved"]),
    ("usage", &["project", "at", "used", "traffic"]),
    (
        "users",
        &["display_name", "email", "service", "disabled", "cell_admin"],
    ),
    ("volumes", &["size_gib", "encryption_key", "limits"]),
];

/// The rows of one kind.
pub fn of(kind: &str) -> impl Iterator<Item = &'static Reference> {
    REFERENCES.iter().filter(move |r| r.kind == kind)
}

impl Reference {
    /// Everything this field names in `spec`, which may be a part of one. An
    /// empty field names nothing.
    pub fn named<'a>(&self, spec: &'a Value) -> Vec<&'a str> {
        let mut found = Vec::new();
        let path: Vec<&str> = self.field.split('/').collect();
        walk(spec, &path, &mut found);
        found
    }

    /// Whether an object called `object` may name `named` here, as far as the
    /// two names say. An image of another project may still be a shared one.
    fn takes(&self, object: &ResourceName, named: &ResourceName) -> bool {
        let is_beside = named.project() == object.project();
        let is_the_cells = named.project().is_none();
        self.into.contains(&named.collection())
            && match self.whose {
                Whose::Beside => is_beside,
                Whose::BesideOrTheCells | Whose::Shared => is_beside || is_the_cells,
                Whose::TheCells => is_the_cells,
            }
    }
}

fn walk<'a>(value: &'a Value, path: &[&str], found: &mut Vec<&'a str>) {
    if let Value::Array(items) = value {
        items.iter().for_each(|item| walk(item, path, found));
        return;
    }
    match path.split_first() {
        Some((step, rest)) => {
            if let Some(inner) = value.get(step) {
                walk(inner, rest, found);
            }
        }
        None => found.extend(value.as_str().filter(|text| !text.is_empty())),
    }
}

/// The condition that says an object is left alone because of what it names.
pub const REFERENCES_CONDITION: &str = "References";

/// The reason in that condition, and in what a pool or a node says about one.
pub const NOT_OF_THIS_PROJECT: &str = "NotOfThisProject";

/// Something a field names and may not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stranger {
    /// The field, as in [`Reference::field`].
    pub field: &'static str,
    pub name: String,
    into: &'static [&'static str],
    /// Whose it would have to be.
    project: Option<String>,
}

impl Stranger {
    fn new(reference: &Reference, object: &ResourceName, name: &str) -> Self {
        Self {
            field: reference.field,
            name: name.to_string(),
            into: reference.into,
            project: object.project().map(str::to_string),
        }
    }
}

/// The same words whether there is such an object or not.
impl fmt::Display for Stranger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kinds = self.into.join(" or ");
        write!(f, "`{}` is not one of the {kinds} of ", self.name)?;
        match &self.project {
            Some(project) => write!(f, "projects/{project}"),
            None => f.write_str("the cell"),
        }
    }
}

/// The first thing `spec` names that an object called `object` may not name.
///
/// `spec` may be a part of one. What the cell's objects are used for is asked
/// elsewhere, and so is whether an image is shared: see [`images_elsewhere`].
pub fn stranger(object: &ResourceName, spec: &Value) -> Option<Stranger> {
    first_stranger(object, spec, true)
}

fn first_stranger(object: &ResourceName, spec: &Value, or_no_name: bool) -> Option<Stranger> {
    of(object.collection())
        .filter(|reference| reference.whose != Whose::TheCells)
        .find_map(|reference| {
            let is_strange = |text: &&str| match ResourceName::parse(text) {
                Ok(named) => !reference.takes(object, &named) && !may_be_shared(reference, &named),
                Err(_) => or_no_name,
            };
            let named = reference.named(spec).into_iter().find(is_strange)?;
            Some(Stranger::new(reference, object, named))
        })
}

/// [`stranger`] for a stored object, whose spec has its type.
pub fn stranger_in<S: Serialize, T>(object: &Resource<S, T>) -> Option<Stranger> {
    let spec = serde_json::to_value(&object.spec).ok()?;
    stranger(&object.meta.name, &spec)
}

/// [`stranger`] for one nobody can read, as far as it says. What is there and is no
/// name may be the spelling of another version, and says nothing.
pub fn stranger_in_unread(object: &Unread) -> Option<Stranger> {
    let name = ResourceName::parse(&object.name).ok()?;
    first_stranger(&name, object.spec()?, false)
}

fn may_be_shared(reference: &Reference, named: &ResourceName) -> bool {
    reference.whose == Whose::Shared && reference.into.contains(&named.collection())
}

/// The images of other projects that `spec` names. Each is a [`Stranger`] unless
/// its owner shares it with the project of `object`.
pub fn images_elsewhere(object: &ResourceName, spec: &Value) -> Vec<Stranger> {
    of(object.collection())
        .filter(|reference| reference.whose == Whose::Shared)
        .flat_map(|reference| {
            let elsewhere = reference.named(spec).into_iter().filter(|text| {
                ResourceName::parse(text).is_ok_and(|named| !reference.takes(object, &named))
            });
            elsewhere.map(|text| Stranger::new(reference, object, text))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        ceph::{CephPoolSpec, OsdSpec},
        loadbalancer::Listener,
        place::{self, Place},
        resources::PlacementPolicy,
        security::{Remote, SecurityRule},
    };

    fn parsed(name: &str) -> ResourceName {
        ResourceName::parse(name).unwrap()
    }

    /// `rules/remote/group` as a document has it.
    fn holding(field: &str, name: &str) -> Value {
        field
            .rsplit('/')
            .fold(json!(name), |inner, step| json!({ step: inner }))
    }

    #[test]
    fn a_field_of_a_project_names_nothing_of_another_one() {
        let mut wrong = Vec::new();
        for row in REFERENCES.iter().filter(|r| r.whose != Whose::TheCells) {
            let lives_in = place::of(row.kind).unwrap().place;
            let object = match lives_in {
                Place::Cell => continue,
                _ => parsed(&format!("projects/p1/{}/it", row.kind)),
            };
            for into in row.into {
                let says = |name: String| stranger(&object, &holding(row.field, &name));
                let own = says(format!("projects/p1/{into}/x"));
                let near = says(format!("projects/p10/{into}/x"));
                let far = says(format!("projects/p2/{into}/x"));
                let cells = says(format!("{into}/x"));
                let is_for_all = row.whose != Whose::Beside;
                let is_image = row.whose == Whose::Shared;
                if own.is_some()
                    || near.is_some() == is_image
                    || far.is_some() == is_image
                    || cells.is_none() != is_for_all
                {
                    wrong.push(format!("{}.{}", row.kind, row.field));
                }
            }
            if stranger(&object, &holding(row.field, "projects/p1/nodes/x")).is_none()
                || stranger(&object, &holding(row.field, "x")).is_none()
                || stranger(&object, &holding(row.field, "")).is_some()
            {
                wrong.push(format!("{}.{} takes anything", row.kind, row.field));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// A name says whose it is also where the rest cannot be read. No name is no
    /// evidence.
    #[test]
    fn what_can_be_made_out_is_judged() {
        let judged = |subnet: Value| {
            let document = json!({ "spec": { "subnet": subnet, "vip": 7 } });
            let unread = Unread::document("projects/p1/load-balancers/lb", document);
            stranger_in_unread(&unread).map(|stranger| stranger.name)
        };
        let theirs = "projects/p2/subnets/s";
        assert_eq!(judged(json!(theirs)).as_deref(), Some(theirs));
        for own in [
            json!("projects/p1/subnets/s"),
            json!("subnets/public"),
            json!("s of another spelling"),
            json!(""),
            json!(null),
            json!(7),
        ] {
            assert_eq!(judged(own.clone()), None, "{own}");
        }
        let named = Unread::named("projects/p1/load-balancers/lb");
        assert!(stranger_in_unread(&named).is_none());
    }

    #[test]
    fn what_the_cell_has_names_what_the_cell_has() {
        let subnet = parsed("subnets/public-v4");
        let on = |network: &str| stranger(&subnet, &json!({ "network": network }));
        assert_eq!(on("networks/public"), None);
        let said = on("projects/p1/networks/n").unwrap().to_string();
        assert_eq!(
            said,
            "`projects/p1/networks/n` is not one of the networks of the cell"
        );
    }

    #[test]
    fn an_image_of_another_project_is_asked_about() {
        let guest = parsed("projects/p1/instances/web");
        let asked = |image: &str| images_elsewhere(&guest, &json!({ "image": image }));
        assert!(asked("images/debian").is_empty());
        assert!(asked("projects/p1/images/own").is_empty());
        let theirs = asked("projects/p2/images/base");
        assert_eq!(theirs[0].field, "image");
        assert_eq!(theirs[0].name, "projects/p2/images/base");
    }

    #[test]
    fn every_row_is_about_kinds_there_are() {
        for row in REFERENCES {
            assert!(place::of(row.kind).is_some(), "{}", row.kind);
            for into in row.into {
                let lives_in = place::of(into).unwrap().place;
                let is_the_cells = matches!(lives_in, Place::Cell);
                assert_eq!(
                    is_the_cells,
                    row.whose == Whose::TheCells,
                    "{}.{} into {into}",
                    row.kind,
                    row.field
                );
            }
        }
    }

    /// The fields that hold more than one value. A new one inside them does not
    /// compile here until somebody has decided whether it names an object, and
    /// has given it a row if it does.
    #[test]
    fn what_is_inside_a_field_is_decided_on_too() {
        fn rule(
            SecurityRule {
                direction: _,
                protocol: _,
                ports: _,
                remote,
            }: SecurityRule,
        ) {
            match remote {
                Remote::Cidr(_) | Remote::Group(_) => {}
            }
        }
        fn listener(
            Listener {
                protocol: _,
                port: _,
                member_port: _,
            }: Listener,
        ) {
        }
        fn placement(
            PlacementPolicy {
                anti_affinity_group: _,
                required_labels: _,
                min_cpu_level: _,
                affinity_group: _,
                spread: _,
                affinity: _,
            }: PlacementPolicy,
        ) {
        }
        fn osd(
            OsdSpec {
                node: _,
                device: _,
                even_if_unsuitable: _,
            }: OsdSpec,
        ) {
        }
        fn pool(
            CephPoolSpec {
                pool: _,
                size: _,
                min_size: _,
                delete: _,
            }: CephPoolSpec,
        ) {
        }
        let _ = (rule, listener, placement, osd, pool);
    }
}
