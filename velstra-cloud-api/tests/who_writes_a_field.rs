//! What a tenant may write on their own objects, and what only the cell decides.
//!
//! Every field is judged by the value it would leave behind. So each is tried in
//! every way a document can carry it: another value, `null`, and the whole spec
//! in another shape.

use std::sync::Arc;

use serde::Serialize;
use serde_json::{Value, json};
use velstra_cloud_api::{
    Api, ApiError, ApiResult, Code, Identity, StaticTokenVerifier,
    core::{Changed, Created},
};
use velstra_cloud_model::{
    Meta, ResourceName,
    backup::{BackupSpec, BackupStatus},
    capture::{CaptureSpec, CaptureStatus},
    meta::{Placement, Revision},
    resources::*,
};
use velstra_cloud_store::{Expect, MemoryStore, Store, key_for};

const OPERATOR: &str = "ops";
const TENANT: &str = "ada";
const GUEST: &str = "projects/p1/instances/web";
const DISK: &str = "projects/p1/volumes/data";

/// One field of the cell on an object of a tenant: what it says, and what the
/// tenant would like it to say.
struct Field {
    object: &'static str,
    name: &'static str,
    is: Value,
    wanted: Value,
}

fn field(object: &'static str, name: &'static str, is: Value, wanted: Value) -> Field {
    Field {
        object,
        name,
        is,
        wanted,
    }
}

const PROJECT: &str = "projects/p1";
const JOIN: &str = "projects/p1/attachments/web-data";
const NET: &str = "projects/p1/networks/net";
const PORT: &str = "projects/p1/ports/web-0";
const SNAPSHOT: &str = "projects/p1/volumes/data/snapshots/s1";
const BACKUP: &str = "projects/p1/backups/b1";
const CAPTURE: &str = "projects/p1/captures/c1";
const IMAGE: &str = "projects/p1/images/base";

/// Those a tenant reads and the cell writes.
fn of_the_cell() -> Vec<Field> {
    let slow = json!({ "iops": 100, "read_mibps": 0, "write_mibps": 0 });
    vec![
        field(
            PROJECT,
            "quota",
            json!({ "vcpus": 4 }),
            json!({ "vcpus": 400 }),
        ),
        field(
            PROJECT,
            "policy",
            json!({ "custom_sizes": false, "device_passthrough": false }),
            json!({ "custom_sizes": true }),
        ),
        field(PROJECT, "cell", json!("cell-1"), json!("cell-2")),
        field(
            PROJECT,
            "parent",
            json!("folders/eng"),
            json!("folders/own"),
        ),
        field(
            GUEST,
            "machine_type",
            json!("pc-i440fx-10.0"),
            json!("pc-i440fx-11.1"),
        ),
        field(JOIN, "limits", slow, json!({ "iops": 0 })),
        field(NET, "vni", json!(5001), json!(5002)),
        field(NET, "external", json!(true), json!(false)),
        field(NET, "announce", json!("FromHost"), json!("FromGateway")),
        field(PORT, "rate_limit_mbit", json!(100), json!(1000)),
        field(SNAPSHOT, "pool", json!("pool-a"), json!("pool-b")),
        field(SNAPSHOT, "schedule_uid", json!("one"), json!("two")),
        field(BACKUP, "pool", json!("pool-a"), json!("pool-b")),
        field(BACKUP, "schedule", json!("one"), json!("two")),
        field(BACKUP, "schedule_uid", json!("one"), json!("two")),
        field(
            IMAGE,
            "source_instance",
            json!(GUEST),
            json!("projects/p2/instances/x"),
        ),
        field(IMAGE, "state", json!("Obsolete"), json!("Active")),
        field(
            IMAGE,
            "replacement",
            json!("images/new"),
            json!("images/other"),
        ),
    ]
}

/// Those a tenant says when the object is made, and not again.
fn of_the_maker() -> Vec<Field> {
    let digest = |c: &str| json!(format!("sha256:{}", c.repeat(64)));
    vec![
        field(
            GUEST,
            "boot_volume",
            json!(DISK),
            json!("projects/p1/volumes/other"),
        ),
        field(DISK, "pool", json!("pool-a"), json!("pool-b")),
        field(
            DISK,
            "source_backup",
            json!(BACKUP),
            json!("projects/p1/backups/b2"),
        ),
        field(
            JOIN,
            "volume",
            json!(DISK),
            json!("projects/p1/volumes/other"),
        ),
        field(
            JOIN,
            "instance",
            json!(GUEST),
            json!("projects/p1/instances/other"),
        ),
        field(
            PORT,
            "network",
            json!(NET),
            json!("projects/p1/networks/other"),
        ),
        field(
            PORT,
            "subnet",
            json!("projects/p1/subnets/s"),
            json!("projects/p1/subnets/t"),
        ),
        field(
            PORT,
            "mac",
            json!("02:00:00:00:00:01"),
            json!("02:00:00:00:00:02"),
        ),
        field(
            BACKUP,
            "volume",
            json!(DISK),
            json!("projects/p1/volumes/other"),
        ),
        field(
            CAPTURE,
            "instance",
            json!(GUEST),
            json!("projects/p1/instances/other"),
        ),
        field(CAPTURE, "label", json!("golden"), json!("silver")),
        field(IMAGE, "digest", digest("a"), digest("b")),
        field(IMAGE, "signature", json!("c2ln"), json!("b3RoZXI=")),
    ]
}

fn shown() -> Vec<Field> {
    of_the_cell().into_iter().chain(of_the_maker()).collect()
}

/// Those that name a machine or a place on one, which a tenant does not see. Not even
/// the right one may be said, or the answer would tell which it is.
fn hidden() -> Vec<Field> {
    let on = |object| field(object, "node", json!("n1"), json!("n2"));
    let at = field(JOIN, "at", json!("/dev/vg/data"), json!("/dev/vg/other"));
    vec![on(GUEST), on(JOIN), on(PORT), on(CAPTURE), at]
}

struct Cell {
    api: Api,
    store: Arc<dyn Store>,
}

impl Cell {
    async fn new() -> Self {
        let cell = Self::over(Arc::new(MemoryStore::new()));
        let admin = json!([{ "role": "admin", "members": [TENANT] }]);
        cell.has("projects/p1", json!({ "bindings": admin })).await;
        cell.has(
            GUEST,
            json!({ "vcpus": 2, "memory_mib": 2048, "root_disk_gib": 10 }),
        )
        .await;
        cell.has(DISK, json!({ "size_gib": 10, "pool": "pool-a" }))
            .await;
        cell.has(
            "projects/p1/attachments/web-data",
            json!({ "volume": DISK, "instance": GUEST }),
        )
        .await;
        cell.has("projects/p1/networks/net", json!({ "mtu": 1450 }))
            .await;
        cell.has(
            "projects/p1/ports/web-0",
            json!({ "network": "projects/p1/networks/net" }),
        )
        .await;
        cell.has("projects/p1/volumes/data/snapshots/s1", json!({}))
            .await;
        cell.has("projects/p1/backups/b1", json!({ "volume": DISK }))
            .await;
        cell.has(CAPTURE, json!({ "instance": GUEST })).await;
        cell.has(IMAGE, json!({ "source_url": "https://example.org/a" }))
            .await;
        for one in shown().into_iter().chain(hidden()) {
            let mut spec = json!({});
            spec[one.name] = one.is;
            cell.changed(one.object, spec).await;
        }
        cell
    }

    /// Past the API, like the controllers write.
    async fn has(&self, name: &str, spec: Value) {
        let parsed = ResourceName::parse(name).unwrap();
        let (empty, status) = blank(parsed.collection());
        let meta = Meta::new(parsed, Placement::new("eu-central", "cell-1"));
        let document = json!({ "meta": meta, "spec": merged(empty, spec), "status": status });
        self.put(name, &document, Expect::Absent).await;
    }

    async fn changed(&self, name: &str, spec: Value) {
        let mut document = self.stored(name).await;
        document["spec"] = merged(document["spec"].clone(), spec);
        self.put(name, &document, Expect::Any).await;
    }

    async fn put(&self, name: &str, document: &Value, expect: Expect) {
        let kind = ResourceName::parse(name).unwrap().collection().to_string();
        let bytes = serde_json::to_vec(document).unwrap();
        let key = key_for("cell-1", &kind, name);
        self.store.put(&key, bytes, expect).await.unwrap();
    }

    async fn stored(&self, name: &str) -> Value {
        let kind = ResourceName::parse(name).unwrap().collection().to_string();
        let entry = self
            .store
            .get(&key_for("cell-1", &kind, name))
            .await
            .unwrap();
        serde_json::from_slice(&entry.unwrap().value).unwrap()
    }

    fn over(store: Arc<dyn Store>) -> Self {
        let verifier = Arc::new(StaticTokenVerifier::single("t"));
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec![OPERATOR.to_string()]);
        Self { api, store }
    }

    async fn make(&self, parent: &str, kind: &str, spec: Value, who: &str) -> ApiResult<Created> {
        let id = format!("new-{}", next_number());
        let body = json!({ "id": id, "spec": spec });
        self.api
            .create(parent, kind, &body, &Identity::new(who))
            .await
    }

    async fn patch(&self, name: &str, spec: Value, who: &str) -> ApiResult<Changed> {
        let name = ResourceName::parse(name).unwrap();
        self.api
            .patch(
                &name,
                &json!({ "spec": spec }),
                None::<Revision>,
                &Identity::new(who),
            )
            .await
    }
}

/// Another number each time.
fn next_number() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// As the wire spells it.
fn camel(name: &str) -> String {
    let mut words = name.split('_');
    let first = words.next().unwrap_or_default().to_string();
    words.fold(first, |said, word| {
        said + &word[..1].to_uppercase() + &word[1..]
    })
}

/// The spec and the status an object of this kind begins with.
fn blank(kind: &str) -> (Value, Value) {
    fn of<S: Default + Serialize, T: Default + Serialize>() -> (Value, Value) {
        let spec = serde_json::to_value(S::default()).unwrap();
        (spec, serde_json::to_value(T::default()).unwrap())
    }
    match kind {
        "images" => of::<ImageSpec, ImageStatus>(),
        "projects" => of::<ProjectSpec, ProjectStatus>(),
        "instances" => of::<InstanceSpec, InstanceStatus>(),
        "volumes" => of::<VolumeSpec, VolumeStatus>(),
        "attachments" => of::<AttachmentSpec, AttachmentStatus>(),
        "networks" => of::<NetworkSpec, NetworkStatus>(),
        "routers" => of::<RouterSpec, RouterStatus>(),
        "subnets" => of::<SubnetSpec, SubnetStatus>(),
        "ports" => of::<PortSpec, PortStatus>(),
        "snapshots" => of::<SnapshotSpec, SnapshotStatus>(),
        "backups" => of::<BackupSpec, BackupStatus>(),
        "captures" => of::<CaptureSpec, CaptureStatus>(),
        "flavors" => of::<FlavorSpec, FlavorStatus>(),
        other => panic!("{other} is not used here"),
    }
}

fn merged(mut onto: Value, more: Value) -> Value {
    for (key, value) in more.as_object().unwrap() {
        onto[key] = value.clone();
    }
    onto
}

fn only(name: &str, value: Value) -> Value {
    let mut spec = json!({});
    spec[name] = value;
    spec
}

/// What came of a change that has to be refused, if it was not.
async fn not_refused(one: &Field, sent: Value, code: Code) -> Option<String> {
    let cell = Cell::new().await;
    let before = cell.stored(one.object).await;
    let answer = cell.patch(one.object, sent.clone(), TENANT).await;
    let at = Some(format!("spec.{}", camel(one.name)));
    // Some have to be there, and then clearing them is no spec of that kind.
    let is_no_spec = |e: &ApiError| {
        sent[one.name].is_null() && e.code == Code::InvalidArgument && e.message.contains("missing")
    };
    let is_refused =
        matches!(&answer, Err(e) if is_no_spec(e) || (e.code == code && e.field == at));
    if is_refused && before == cell.stored(one.object).await {
        return None;
    }
    let said = answer
        .map(|_| "accepted")
        .map_err(|e| (e.code, e.field, e.message));
    Some(format!("{} {} = {sent}: {said:?}", one.object, one.name))
}

/// By itself, cleared, and in the whole spec that was read.
async fn every_way(one: &Field) -> Vec<Value> {
    let whole = Cell::new().await.stored(one.object).await["spec"].clone();
    let mut ways = vec![
        only(one.name, one.wanted.clone()),
        only(one.name, Value::Null),
    ];
    if !hidden().iter().any(|h| h.object == one.object) {
        ways.push(merged(whole, only(one.name, one.wanted.clone())));
    }
    ways
}

#[tokio::test]
async fn a_tenant_changes_no_field_of_the_cell() {
    let mut wrong = Vec::new();
    for one in of_the_cell().iter().chain(&hidden()) {
        for sent in every_way(one).await {
            wrong.extend(not_refused(one, sent, Code::PermissionDenied).await);
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_tenant_says_once_what_an_object_is_made_of() {
    let mut wrong = Vec::new();
    for one in of_the_maker() {
        for sent in every_way(&one).await {
            wrong.extend(not_refused(&one, sent, Code::InvalidArgument).await);
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_field_that_stays_as_it_is_is_no_change() {
    let mut wrong = Vec::new();
    for one in shown() {
        let cell = Cell::new().await;
        let now = cell.stored(one.object).await["spec"][one.name].clone();
        if let Err(e) = cell.patch(one.object, only(one.name, now), TENANT).await {
            wrong.push(format!("{} {}: {}", one.object, one.name, e.message));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// The answer is the same for the right machine or place, a wrong one, and none.
#[tokio::test]
async fn what_is_not_shown_is_not_told_by_a_refusal() {
    for one in hidden() {
        let cell = Cell::new().await;
        let mut answers = Vec::new();
        for sent in [one.is, one.wanted, json!(""), Value::Null] {
            let refused = cell.patch(one.object, only(one.name, sent), TENANT).await;
            let refused = refused.map(|_| ()).expect_err(one.object);
            answers.push((refused.code, refused.field, refused.message));
        }
        answers.dedup();
        assert_eq!(answers.len(), 1, "{}: {answers:?}", one.object);
    }
}

/// Clearing a field that has a value of its own is a change to that value.
#[tokio::test]
async fn null_is_judged_as_the_value_it_leaves() {
    for (object, name) in [(DISK, "size_gib"), (DISK, "pool"), (GUEST, "root_disk_gib")] {
        let cell = Cell::new().await;
        let before = cell.stored(object).await["spec"][name].clone();
        let answer = cell.patch(object, only(name, Value::Null), OPERATOR).await;
        assert!(answer.is_err(), "{object} {name}");
        assert_eq!(cell.stored(object).await["spec"][name], before);
    }
}

/// With sizes on offer, a project without leave picks one of them.
#[tokio::test]
async fn a_size_by_hand_needs_leave_however_the_flavor_is_said() {
    let cell = Cell::new().await;
    let size = json!({ "vcpus": 2, "memory_mib": 2048, "root_disk_gib": 10 });
    cell.has("flavors/small", size).await;
    for flavor in [None, Some(Value::Null), Some(json!(""))] {
        let mut spec = json!({ "vcpus": 1 });
        if let Some(flavor) = &flavor {
            spec["flavor"] = flavor.clone();
        }
        let refused = cell.patch(GUEST, spec, TENANT).await;
        let code = refused.err().map(|e| e.code);
        assert_eq!(code, Some(Code::PermissionDenied), "{flavor:?}");
    }
    assert_eq!(cell.stored(GUEST).await["spec"]["vcpus"], 2);
    // The size it has, sent back, is not one by hand.
    cell.patch(GUEST, json!({ "vcpus": 2 }), TENANT)
        .await
        .unwrap();
    cell.patch(GUEST, json!({ "flavor": "small" }), TENANT)
        .await
        .unwrap();
}

/// Hardware is given to a project, and not only when a guest is made.
#[tokio::test]
async fn hardware_is_not_added_later_without_leave() {
    let cell = Cell::new().await;
    let refused = cell
        .patch(GUEST, json!({ "devices": ["gpu"] }), TENANT)
        .await;
    assert_eq!(refused.err().map(|e| e.code), Some(Code::PermissionDenied));
    cell.changed(GUEST, json!({ "devices": ["gpu"] })).await;
    cell.patch(GUEST, json!({ "devices": ["gpu"] }), TENANT)
        .await
        .unwrap();
    // One of two is given up, and neither a second nor another one taken for it.
    cell.changed(GUEST, json!({ "devices": ["gpu", "nic"] }))
        .await;
    for more in [
        json!(["gpu", "gpu"]),
        json!(["gpu", "nic", "gpu"]),
        json!(["fpga"]),
    ] {
        let refused = cell.patch(GUEST, json!({ "devices": more }), TENANT).await;
        assert_eq!(refused.err().map(|e| e.code), Some(Code::PermissionDenied));
    }
    cell.patch(GUEST, json!({ "devices": ["nic"] }), TENANT)
        .await
        .unwrap();
    cell.patch(GUEST, json!({ "devices": [] }), TENANT)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_tenant_makes_nothing_with_a_field_of_the_cell() {
    let cell = Cell::new().await;
    let join = |field: &str, value: Value| {
        merged(
            json!({ "volume": DISK, "instance": GUEST }),
            only(field, value),
        )
    };
    let port = |field: &str, value: Value| merged(json!({ "network": NET }), only(field, value));
    let image = |field: &str, value: Value| {
        let digest = format!("sha256:{}", "c".repeat(64));
        let whole = json!({ "digest": digest, "source_url": "https://example.org/a" });
        merged(whole, only(field, value))
    };
    let made = [
        ("networks", json!({ "vni": 5002 }), "spec.vni"),
        ("networks", json!({ "external": true }), "spec.external"),
        (
            "networks",
            json!({ "announce": "FromHost" }),
            "spec.announce",
        ),
        ("ports", port("node", json!("n1")), "spec.node"),
        (
            "ports",
            port("rate_limit_mbit", json!(9)),
            "spec.rateLimitMbit",
        ),
        ("instances", json!({ "node": "n1" }), "spec.node"),
        ("attachments", join("node", json!("n1")), "spec.node"),
        ("attachments", join("at", json!("/dev/vg/x")), "spec.at"),
        (
            "attachments",
            join("limits", json!({ "iops": 1 })),
            "spec.limits",
        ),
        (
            "captures",
            json!({ "instance": GUEST, "node": "n1" }),
            "spec.node",
        ),
        (
            "images",
            image("source_instance", json!(GUEST)),
            "spec.sourceInstance",
        ),
        ("images", image("state", json!("Deprecated")), "spec.state"),
        (
            "images",
            image("shared_with", json!(["*"])),
            "spec.sharedWith",
        ),
    ];
    let mut wrong = Vec::new();
    for (kind, spec, at) in made {
        let made = cell.make("projects/p1", kind, spec, TENANT).await;
        let refused = made.err().map(|e| (e.code, e.field));
        let wanted = Some((Code::PermissionDenied, Some(at.to_string())));
        if refused != wanted {
            wrong.push(format!("{kind} {at}: {refused:?}"));
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// The disk of a guest is not somebody's to copy or to open because they may
/// read it.
#[tokio::test]
async fn a_disk_is_one_of_the_same_project() {
    let cell = Cell::new().await;
    let reads = json!([{ "role": "viewer", "members": [TENANT] }]);
    cell.has("projects/p2", json!({ "bindings": reads })).await;
    cell.has("projects/p2/instances/x", json!({})).await;
    let theirs = "projects/p2/volumes/theirs";
    let guest = "projects/p2/instances/x";
    let made = [
        ("instances", json!({ "volumes": [theirs] }), "spec.volumes"),
        (
            "captures",
            json!({ "instance": guest, "label": "l" }),
            "spec.instance",
        ),
        (
            "attachments",
            json!({ "instance": GUEST, "volume": theirs }),
            "spec.volume",
        ),
        (
            "attachments",
            json!({ "instance": guest, "volume": DISK }),
            "spec.instance",
        ),
    ];
    let copied = [
        ("backups", json!({ "volume": theirs }), "spec.volume"),
        (
            "snapshot-schedules",
            json!({ "volume": theirs }),
            "spec.volume",
        ),
        (
            "backup-schedules",
            json!({ "volume": theirs }),
            "spec.volume",
        ),
        (
            "volumes",
            json!({ "pool": "a", "source_snapshot": "projects/p2/volumes/theirs/snapshots/s" }),
            "spec.sourceSnapshot",
        ),
        (
            "volumes",
            json!({ "pool": "a", "source_backup": "projects/p2/backups/b" }),
            "spec.sourceBackup",
        ),
    ];
    let both = made
        .into_iter()
        .chain(copied)
        .flat_map(|one| [(one.clone(), TENANT), (one, OPERATOR)]);
    let mut wrong = Vec::new();
    for ((kind, spec, at), who) in both {
        let answer = cell.make(PROJECT, kind, spec, who).await;
        let refused = answer.err().map(|e| (e.code, e.field));
        if refused != Some((Code::InvalidArgument, Some(at.to_string()))) {
            wrong.push(format!("{kind} {at} by {who}: {refused:?}"));
        }
    }
    let later = cell
        .patch(GUEST, json!({ "volumes": [theirs] }), TENANT)
        .await;
    let refused = later.err().map(|e| e.field);
    if refused != Some(Some("spec.volumes".to_string())) {
        wrong.push(format!("later: {refused:?}"));
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// Two networks with one number are one segment, whoever asks for it.
#[tokio::test]
async fn a_network_has_a_number_of_its_own_and_keeps_it() {
    let cell = Cell::new().await;
    let twice = cell
        .make("", "networks", json!({ "vni": 5001 }), OPERATOR)
        .await;
    let refused = twice.err().map(|e| (e.code, e.field));
    let wanted = Some((Code::FailedPrecondition, Some("spec.vni".to_string())));
    assert_eq!(refused, wanted);
    let moved = cell.patch(NET, json!({ "vni": 6000 }), OPERATOR).await;
    assert_eq!(moved.err().map(|e| e.code), Some(Code::InvalidArgument));
    let big = cell.make("", "networks", json!({ "vni": 16_777_216 }), OPERATOR);
    assert_eq!(big.await.err().map(|e| e.code), Some(Code::InvalidArgument));
    cell.make("", "networks", json!({ "vni": 77 }), OPERATOR)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_mac_address_is_chosen_once_and_free() {
    let cell = Cell::new().await;
    cell.has(
        "projects/p1/subnets/s",
        json!({ "network": NET, "cidr": "10.0.0.0/24" }),
    )
    .await;
    let gateway = velstra_cloud_model::network::mac_for("projects/p1/subnets/s");
    let router = "projects/p1/routers/r";
    cell.has(router, json!({ "networks": [NET] })).await;
    let routers = velstra_cloud_model::network::gateway_mac_for(router);
    let port = |mac: &str| json!({ "network": NET, "mac": mac });
    for (mac, code) in [
        // The other port's, spelled in another way.
        ("02-00-00-00-00-01", Code::FailedPrecondition),
        (gateway.as_str(), Code::FailedPrecondition),
        (routers.as_str(), Code::FailedPrecondition),
        ("ff:ff:ff:ff:ff:ff", Code::InvalidArgument),
        ("00:00:00:00:00:00", Code::InvalidArgument),
    ] {
        for who in [TENANT, OPERATOR] {
            let refused = cell.make(PROJECT, "ports", port(mac), who).await.err();
            let refused = refused.map(|e| (e.code, e.field));
            assert_eq!(refused, Some((code, Some("spec.mac".into()))), "{mac}");
        }
    }
    cell.make(PROJECT, "ports", port("02:00:00:00:00:09"), TENANT)
        .await
        .unwrap();
    let moved = cell
        .patch(PORT, json!({ "mac": "02:00:00:00:00:0a" }), OPERATOR)
        .await;
    assert_eq!(moved.err().map(|e| e.code), Some(Code::InvalidArgument));
}

/// `NET` is external here, and its prefixes are given to the cell from above.
#[tokio::test]
async fn a_prefix_on_an_external_network_is_the_cells() {
    let cell = Cell::new().await;
    let public = json!({ "network": NET, "cidr": "203.0.113.0/24", "gateway": "203.0.113.1" });
    let made = cell
        .make(PROJECT, "subnets", public.clone(), TENANT)
        .await
        .err();
    let refused = made.map(|e| (e.code, e.field));
    let wanted = Some((Code::PermissionDenied, Some("spec.cidr".to_string())));
    assert_eq!(refused, wanted);
    cell.has("projects/p1/subnets/s", public).await;
    let wider = json!({ "cidr": "203.0.112.0/23" });
    let refused = cell.patch("projects/p1/subnets/s", wider, TENANT).await;
    assert_eq!(refused.err().map(|e| e.code), Some(Code::PermissionDenied));
}

/// A limit on a volume is what the volume asks for. The pool has the ceiling.
#[tokio::test]
async fn a_tenant_sets_what_is_theirs() {
    let cell = Cell::new().await;
    for (object, change) in [
        (PROJECT, json!({ "display_name": "Ours" })),
        (DISK, json!({ "limits": { "iops": 500 } })),
        (GUEST, json!({ "desired_state": "Stopped" })),
        (PORT, json!({ "security_groups": [] })),
        (
            IMAGE,
            json!({ "shared_with": ["projects/p2"], "version": "2" }),
        ),
        (NET, json!({ "mtu": 1400 })),
    ] {
        cell.patch(object, change.clone(), TENANT).await.unwrap();
        let (field, value) = change.as_object().unwrap().iter().next().unwrap();
        let now = cell.stored(object).await["spec"][field].clone();
        match (now, value) {
            (Value::Object(now), Value::Object(said)) => {
                assert!(said.iter().all(|(k, v)| now[k] == *v), "{object} {field}");
            }
            (now, value) => assert_eq!(now, *value, "{object} {field}"),
        }
    }
}
