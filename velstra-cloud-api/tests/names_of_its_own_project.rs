//! What a field that names another object may name: one of the same project, or
//! one that is shared with it on purpose.
//!
//! The tenant here may read everything in the other project. That is not enough
//! to use it, and a cell operator names nothing across projects either.

use std::sync::Arc;

use serde::Serialize;
use serde_json::{Value, json};
use velstra_cloud_api::{Api, ApiError, ApiResult, Code, Identity, StaticTokenVerifier};
use velstra_cloud_model::{
    Condition, Meta, ResourceName,
    backup::*,
    capture::{CaptureSpec, CaptureStatus},
    loadbalancer::{LoadBalancerSpec, LoadBalancerStatus},
    meta::{Placement, Revision},
    migration::{MigrationSpec, MigrationStatus},
    references::{REFERENCES, REFERENCES_CONDITION, Whose},
    resources::*,
    security::{SecurityGroupSpec, SecurityGroupStatus},
    storage::{SnapshotScheduleSpec, SnapshotScheduleStatus},
};
use velstra_cloud_store::{Expect, MemoryStore, Store, key_for};

const OPERATOR: &str = "ops";
const TENANT: &str = "ada";
const P1: &str = "projects/p1";
const GUEST: &str = "projects/p1/instances/web";
const DISK: &str = "projects/p1/volumes/data";
const DIGEST: &str = "sha256:3f9a2b0c1d2e3f405162738495a6b7c8d9eaf0b1c2d3e4f5061728394a5b6c7d";

/// A field, something of the other project for it, and what else a new object
/// of this kind has to say.
struct Case {
    kind: &'static str,
    field: &'static str,
    theirs: Value,
    beside: Value,
}

fn case(kind: &'static str, field: &'static str, theirs: Value, beside: Value) -> Case {
    Case {
        kind,
        field,
        theirs,
        beside,
    }
}

/// Written out, and not taken from the table that is tested.
fn cases() -> Vec<Case> {
    let p2 = |rest: &str| json!(format!("projects/p2/{rest}"));
    let many = |rest: &str| json!([format!("projects/p2/{rest}")]);
    let none = || json!({});
    let size = || json!({ "vcpus": 1, "memory_mib": 512, "root_disk_gib": 1 });
    let hourly = || json!({ "every_hours": 1, "keep": 1 });
    let rule = json!([{
        "direction": "ingress", "protocol": "tcp", "ports": { "from": 80, "to": 80 },
        "remote": { "group": "projects/p2/security-groups/g" }
    }]);
    vec![
        case(
            "attachments",
            "volume",
            p2("volumes/v"),
            json!({ "instance": GUEST }),
        ),
        case(
            "attachments",
            "instance",
            p2("instances/i"),
            json!({ "volume": DISK }),
        ),
        case("backup-schedules", "volume", p2("volumes/v"), hourly()),
        case("backups", "volume", p2("volumes/v"), none()),
        case(
            "captures",
            "instance",
            p2("instances/i"),
            json!({ "label": "l" }),
        ),
        case("floatingips", "port", p2("ports/p"), none()),
        case("floatingips", "instance", p2("instances/i"), none()),
        case("floatingips", "subnet", p2("subnets/s"), none()),
        case("images", "from", p2("images/base"), none()),
        case(
            "images",
            "replacement",
            p2("images/base"),
            json!({ "digest": DIGEST }),
        ),
        case("instances", "image", p2("images/base"), size()),
        case("instances", "ports", many("ports/p"), size()),
        case("instances", "networks", many("networks/n"), size()),
        case("instances", "volumes", many("volumes/v"), size()),
        case("instances", "boot_volume", p2("volumes/v"), size()),
        case("load-balancers", "network", p2("networks/n"), none()),
        case("load-balancers", "subnet", p2("subnets/s"), none()),
        case("load-balancers", "members", many("ports/p"), none()),
        case("load-balancers", "draining", many("ports/p"), none()),
        case(
            "migrations",
            "instance",
            p2("instances/i"),
            json!({ "to_node": "hv-2" }),
        ),
        case("ports", "network", p2("networks/n"), none()),
        case(
            "ports",
            "subnet",
            p2("subnets/s"),
            json!({ "network": "projects/p1/networks/n" }),
        ),
        case(
            "ports",
            "security_groups",
            many("security-groups/g"),
            json!({ "network": "projects/p1/networks/n" }),
        ),
        case("routers", "networks", many("networks/n"), none()),
        case("security-groups", "rules", rule, none()),
        case("snapshot-schedules", "volume", p2("volumes/v"), hourly()),
        case(
            "subnets",
            "network",
            p2("networks/n"),
            json!({ "cidr": "10.9.0.0/24" }),
        ),
        case(
            "volumes",
            "source_image",
            p2("images/base"),
            json!({ "size_gib": 1 }),
        ),
        case(
            "volumes",
            "source_snapshot",
            p2("volumes/v/snapshots/s"),
            json!({ "size_gib": 1 }),
        ),
        case(
            "volumes",
            "source_backup",
            p2("backups/b"),
            json!({ "size_gib": 1 }),
        ),
    ]
}

/// The kinds and fields only an operator writes at all.
fn is_an_operators(case: &Case) -> bool {
    matches!(
        (case.kind, case.field),
        ("migrations", _) | ("images", "replacement")
    )
}

struct Cell {
    api: Api,
    store: Arc<dyn Store>,
}

impl Cell {
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let verifier = Arc::new(StaticTokenVerifier::single("t"));
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec![OPERATOR.to_string()]);
        let cell = Self { api, store };
        let as_a = |role: &str| {
            json!({ "bindings": [{ "role": role, "members": [TENANT] }],
                    "policy": { "floating_ips": true } })
        };
        cell.has(P1, as_a("admin")).await;
        cell.has("projects/p2", as_a("viewer")).await;
        for project in [P1, "projects/p2"] {
            let on = |rest: &str| format!("{project}/{rest}");
            cell.has(&on("networks/n"), json!({ "mtu": 1450 })).await;
            cell.has(
                &on("subnets/s"),
                json!({ "network": on("networks/n"), "cidr": "10.1.0.0/24" }),
            )
            .await;
            cell.has(
                &on("ports/p"),
                json!({ "network": on("networks/n"), "subnet": on("subnets/s") }),
            )
            .await;
            cell.has(&on("security-groups/g"), json!({})).await;
            cell.has(&on("instances/i"), json!({ "ports": [on("ports/p")] }))
                .await;
            cell.has(&on("volumes/v"), json!({ "size_gib": 1, "pool": "a" }))
                .await;
            cell.has(&on("images/base"), json!({ "digest": DIGEST }))
                .await;
        }
        cell.has(GUEST, json!({ "vcpus": 1 })).await;
        cell.has(DISK, json!({ "size_gib": 1, "pool": "a" })).await;
        cell
    }

    /// Past the API, like an object that is there already.
    async fn has(&self, name: &str, spec: Value) {
        let parsed = ResourceName::parse(name).unwrap();
        let (empty, status) = blank(parsed.collection());
        let meta = Meta::new(parsed, Placement::new("eu-central", "cell-1"));
        let document = json!({ "meta": meta, "spec": merged(empty, &spec), "status": status });
        self.put(name, &document).await;
    }

    async fn put(&self, name: &str, document: &Value) {
        let kind = ResourceName::parse(name).unwrap().collection().to_string();
        let bytes = serde_json::to_vec(document).unwrap();
        let key = key_for("cell-1", &kind, name);
        self.store.put(&key, bytes, Expect::Any).await.unwrap();
    }

    async fn stored(&self, name: &str) -> Value {
        let kind = ResourceName::parse(name).unwrap().collection().to_string();
        let entry = self.store.get(&key_for("cell-1", &kind, name)).await;
        serde_json::from_slice(&entry.unwrap().unwrap().value).unwrap()
    }

    async fn make(&self, kind: &str, id: &str, spec: Value, who: &str) -> ApiResult<()> {
        let body = json!({ "id": id, "spec": spec });
        let made = self.api.create(P1, kind, &body, &Identity::new(who)).await;
        made.map(|_| ())
    }

    async fn patch(&self, name: &str, spec: Value, who: &str) -> ApiResult<()> {
        let name = ResourceName::parse(name).unwrap();
        let body = json!({ "spec": spec });
        let who = Identity::new(who);
        let changed = self.api.patch(&name, &body, None::<Revision>, &who).await;
        changed.map(|_| ())
    }

    async fn read(&self, name: &str, who: &str) -> Value {
        let name = ResourceName::parse(name).unwrap();
        self.api.get(&name, &Identity::new(who)).await.unwrap()
    }

    /// An image whose bytes were looked at, of the other project.
    async fn their_image_is_shared_with(&self, with: &[&str]) {
        let name = "projects/p2/images/base";
        let mut image = self.stored(name).await;
        image["spec"]["shared_with"] = json!(with);
        image["status"]["conditions"] = json!([Condition::ready(1)]);
        self.put(name, &image).await;
    }
}

/// The spec and the status an object of this kind begins with.
fn blank(kind: &str) -> (Value, Value) {
    fn of<S: Default + Serialize, T: Default + Serialize>() -> (Value, Value) {
        let spec = serde_json::to_value(S::default()).unwrap();
        (spec, serde_json::to_value(T::default()).unwrap())
    }
    match kind {
        "attachments" => of::<AttachmentSpec, AttachmentStatus>(),
        "backup-schedules" => of::<BackupScheduleSpec, BackupScheduleStatus>(),
        "backups" => of::<BackupSpec, BackupStatus>(),
        "captures" => of::<CaptureSpec, CaptureStatus>(),
        "floatingips" => of::<FloatingIpSpec, FloatingIpStatus>(),
        "images" => of::<ImageSpec, ImageStatus>(),
        "instances" => of::<InstanceSpec, InstanceStatus>(),
        "load-balancers" => of::<LoadBalancerSpec, LoadBalancerStatus>(),
        "migrations" => of::<MigrationSpec, MigrationStatus>(),
        "networks" => of::<NetworkSpec, NetworkStatus>(),
        "ports" => of::<PortSpec, PortStatus>(),
        "projects" => of::<ProjectSpec, ProjectStatus>(),
        "routers" => of::<RouterSpec, RouterStatus>(),
        "security-groups" => of::<SecurityGroupSpec, SecurityGroupStatus>(),
        "snapshot-schedules" => of::<SnapshotScheduleSpec, SnapshotScheduleStatus>(),
        "subnets" => of::<SubnetSpec, SubnetStatus>(),
        "volumes" => of::<VolumeSpec, VolumeStatus>(),
        other => panic!("{other} is not used here"),
    }
}

fn merged(onto: Value, more: &Value) -> Value {
    let mut all = onto.as_object().unwrap().clone();
    all.extend(more.as_object().unwrap().clone());
    Value::Object(all)
}

/// As the wire spells it.
fn camel(name: &str) -> String {
    let mut words = name.split('_');
    let first = words.next().unwrap_or_default().to_string();
    words.fold(first, |said, word| {
        said + &word[..1].to_uppercase() + &word[1..]
    })
}

/// Whether the answer is the refusal this is about, and what it was otherwise.
fn not_refused(case: &Case, answer: ApiResult<()>) -> Option<String> {
    let at = format!("spec.{}", camel(case.field));
    match answer {
        Err(ApiError {
            code: Code::InvalidArgument,
            field: Some(field),
            message,
            ..
        }) if field.starts_with(&at) && message.contains("projects/p2/") => None,
        other => Some(format!("{}.{}: {other:?}", case.kind, case.field)),
    }
}

#[test]
fn every_field_that_names_an_object_is_tried_here() {
    let tried = cases();
    let missing: Vec<String> = REFERENCES
        .iter()
        .filter(|row| row.whose != Whose::TheCells)
        // Made by the platform, and by nobody who sends a document.
        .filter(|row| row.kind != "console-sessions")
        .filter(|row| {
            let field = row.field.split('/').next().unwrap();
            !tried.iter().any(|c| c.kind == row.kind && c.field == field)
        })
        .map(|row| format!("{}.{}", row.kind, row.field))
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
}

#[tokio::test]
async fn nothing_is_made_that_names_what_another_project_has() {
    let mut wrong = Vec::new();
    for case in cases() {
        for who in [TENANT, OPERATOR] {
            if who == TENANT && is_an_operators(&case) {
                continue;
            }
            let cell = Cell::new().await;
            let spec = merged(case.beside.clone(), &json!({ case.field: case.theirs }));
            let answer = cell.make(case.kind, "new", spec, who).await;
            wrong.extend(not_refused(&case, answer).map(|why| format!("{who}: {why}")));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// On its own, and in the whole object sent back.
#[tokio::test]
async fn nothing_is_changed_to_name_what_another_project_has() {
    let theirs_to_change = [
        ("backup-schedules", "volume"),
        ("floatingips", "port"),
        ("floatingips", "subnet"),
        ("instances", "ports"),
        ("instances", "volumes"),
        ("load-balancers", "network"),
        ("load-balancers", "subnet"),
        ("load-balancers", "members"),
        ("load-balancers", "draining"),
        ("ports", "security_groups"),
        ("routers", "networks"),
        ("security-groups", "rules"),
        ("snapshot-schedules", "volume"),
    ];
    let mut wrong = Vec::new();
    // A guest keeps its image, which is said before anything else is asked.
    for case in cases().into_iter().filter(|c| c.field != "image") {
        for who in [TENANT, OPERATOR] {
            if who == TENANT && !theirs_to_change.contains(&(case.kind, case.field)) {
                continue;
            }
            let cell = Cell::new().await;
            let name = format!("{P1}/{}/old", case.kind);
            cell.has(&name, case.beside.clone()).await;
            let change = json!({ case.field: case.theirs });
            let whole = merged(cell.read(&name, who).await["spec"].clone(), &change);
            for sent in [change, whole] {
                let answer = cell.patch(&name, sent, who).await;
                wrong.extend(not_refused(&case, answer).map(|why| format!("{who}: {why}")));
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Nothing is said about whether there is such an object.
#[tokio::test]
async fn what_is_not_there_is_refused_in_the_same_words() {
    let cell = Cell::new().await;
    let mut said = Vec::new();
    for port in ["projects/p2/ports/p", "projects/p2/ports/q"] {
        let spec = json!({ "port": port });
        let refused = cell
            .make("floatingips", "ip", spec, TENANT)
            .await
            .unwrap_err();
        said.push(refused.message.replace(port, "it"));
    }
    assert_eq!(said[0], said[1]);
}

#[tokio::test]
async fn an_image_is_used_by_the_projects_it_is_shared_with() {
    let guest = json!({
        "image": "projects/p2/images/base", "ports": [],
        "vcpus": 1, "memory_mib": 512, "root_disk_gib": 1
    });
    for (with, is_used) in [
        (&["projects/p1"][..], true),
        (&["p1"], true),
        (&["*"], true),
        (&[], false),
        (&["projects/p3", "projects/p10"], false),
    ] {
        let cell = Cell::new().await;
        cell.their_image_is_shared_with(with).await;
        for who in [TENANT, OPERATOR] {
            let answer = cell.make("instances", who, guest.clone(), who).await;
            assert_eq!(answer.is_ok(), is_used, "{with:?} by {who}: {answer:?}");
        }
        let copy = json!({ "from": "projects/p2/images/base" });
        let answer = cell.make("images", "copy", copy, TENANT).await;
        assert_eq!(answer.is_ok(), is_used, "{with:?} published: {answer:?}");
    }
}

/// The public pools of the cell are for every project, and nothing else of its
/// networks is.
#[tokio::test]
async fn a_public_address_comes_from_an_external_network_of_the_cell() {
    let cell = Cell::new().await;
    for (id, external) in [("public", true), ("inside", false)] {
        cell.has(&format!("networks/{id}"), json!({ "external": external }))
            .await;
        let spec = json!({ "network": format!("networks/{id}"), "cidr": "198.51.100.0/24" });
        cell.has(&format!("subnets/{id}"), spec).await;
    }
    let balancer = |of: &str| {
        json!({ "network": format!("networks/{of}"), "subnet": format!("subnets/{of}"),
                "listeners": [{ "protocol": "Tcp", "port": 80, "member_port": 80 }] })
    };
    cell.make("load-balancers", "out", balancer("public"), TENANT)
        .await
        .unwrap();
    let refused = cell
        .make("load-balancers", "in", balancer("inside"), TENANT)
        .await;
    assert_eq!(refused.unwrap_err().field.as_deref(), Some("spec.network"));

    let address = |of: &str| json!({ "subnet": format!("subnets/{of}") });
    cell.make("floatingips", "out", address("public"), TENANT)
        .await
        .unwrap();
    let refused = cell
        .make("floatingips", "in", address("inside"), TENANT)
        .await;
    assert_eq!(refused.unwrap_err().field.as_deref(), Some("spec.subnet"));

    // A port is on a network of its project, whatever the cell has.
    let refused = cell
        .make(
            "ports",
            "x",
            json!({ "network": "networks/public" }),
            TENANT,
        )
        .await;
    assert_eq!(refused.unwrap_err().field.as_deref(), Some("spec.network"));
}

/// One that names no subnet gets one of the cell's, and not the external
/// network of another project.
#[tokio::test]
async fn an_address_without_a_subnet_is_one_of_the_cells() {
    let cell = Cell::new().await;
    cell.has("projects/p2/networks/out", json!({ "external": true }))
        .await;
    let spec = json!({ "network": "projects/p2/networks/out", "cidr": "192.0.2.0/24" });
    cell.has("projects/p2/subnets/out", spec).await;
    let none = cell.make("floatingips", "a", json!({}), TENANT).await;
    assert_eq!(none.unwrap_err().code, Code::FailedPrecondition);

    cell.has("networks/public", json!({ "external": true }))
        .await;
    let spec = json!({ "network": "networks/public", "cidr": "198.51.100.0/24" });
    cell.has("subnets/public", spec).await;
    cell.make("floatingips", "b", json!({}), TENANT)
        .await
        .unwrap();
    let stored = cell.stored("projects/p1/floatingips/b").await;
    assert_eq!(stored["spec"]["subnet"], "subnets/public");
}

/// One that is there already says what is wrong with it, and the rest of it can
/// still be changed.
#[tokio::test]
async fn an_object_that_names_a_stranger_says_so() {
    let cell = Cell::new().await;
    let name = "projects/p1/ports/old";
    let spec = json!({
        "network": "projects/p1/networks/n", "security_groups": ["projects/p2/security-groups/g"]
    });
    cell.has(name, spec).await;
    let condition = |port: &Value| {
        let conditions = port["status"]["conditions"].as_array().cloned();
        let mut found = conditions.unwrap_or_default().into_iter();
        found.find(|c| c["kind"] == REFERENCES_CONDITION || c["type"] == REFERENCES_CONDITION)
    };
    let said = condition(&cell.read(name, TENANT).await).expect("it says what is wrong");
    assert_eq!(said["status"], "False");
    let why = said["message"].as_str().unwrap();
    assert!(why.contains("projects/p2/security-groups/g"), "{why}");

    let own = json!({ "security_groups": ["projects/p1/security-groups/g"] });
    cell.patch(name, own, TENANT).await.unwrap();
    assert_eq!(condition(&cell.read(name, TENANT).await), None);
}
