//! What a project reads names the project's own objects.
//!
//! No machine, no other project and no text of an operator, at any door and of any
//! kind, and whatever is stored. The operators of the cell read all of it.

use std::{collections::BTreeSet, path::Path, sync::Arc, time::Duration};

use futures::StreamExt;
use serde_json::{Value, json};
use velstra_cloud_api::{
    Api, Code, Filter, Identity, StaticTokenVerifier, TokenVerifier, WatchEvent,
};
use velstra_cloud_model::{
    ha::FENCED_FROM_LABEL,
    handover::HANDED_OVER_LABEL,
    meta::{Meta, Placement, ResourceName},
    place::{KINDS, Place},
};
use velstra_cloud_store::{Expect, MemoryStore, Store};

const OPERATOR: &str = "ops";
const ADA: &str = "ada";
/// The machine everything here is on.
const NODE: &str = "rack7-hv3";
/// Where a volume is, on the machine of its pool or in Ceph.
const PLACE: &str = "rbd:cell-pool-7/v-0001";
/// Where a device is in the machine.
const DEVICE: &str = "0000:41:00.0";
/// The process of a guest, and the interface of a port, on the machine.
const PID: u32 = 4_194_301;
const TAP: &str = "vt0a1b2c3d";
/// The directory in which a capture leaves an image, on the machines of the cell.
const DIRECTORY: &str = "/srv/rack7/captures";
/// The other project.
const OTHER: &str = "projects/p2";

fn who(subject: &str) -> Identity {
    Identity::new(subject)
}

fn name(text: &str) -> ResourceName {
    ResourceName::parse(text).unwrap()
}

struct Cell {
    api: Api,
    store: Arc<dyn Store>,
}

impl Cell {
    /// A cell with two projects, of which the first is Ada's.
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec![OPERATOR.to_string()]);
        for (id, admin) in [("p1", ADA), ("p2", "bob")] {
            let project = json!({ "id": id, "spec": {
                "quota": {}, "bindings": [{ "role": "admin", "members": [admin] }],
            }});
            let made = api.create("", "projects", &project, &who(OPERATOR)).await;
            made.unwrap();
        }
        Self { api, store }
    }

    /// Store an object as it is, whatever the API would say of it.
    async fn put(&self, object: &str, spec: Value, status: Value) {
        let kind = name(object).collection().to_string();
        let meta = Meta::new(name(object), Placement::new("eu-central", "cell-1"));
        let document = json!({ "meta": meta, "spec": spec, "status": status });
        let key = format!("/cell-1/{kind}/{object}");
        let bytes = document.to_string().into_bytes();
        self.store.put(&key, bytes, Expect::Any).await.unwrap();
    }

    /// Give an object the labels with which the cell notes where a guest was, and one
    /// of its project.
    async fn label(&self, object: &str) {
        let key = format!("/cell-1/{}/{object}", name(object).collection());
        let entry = self.store.get(&key).await.unwrap().unwrap();
        let mut document: Value = serde_json::from_slice(&entry.value).unwrap();
        document["meta"]["labels"] = json!({
            FENCED_FROM_LABEL: format!("other-hv,{NODE}"), HANDED_OVER_LABEL: NODE,
            "tier": "front",
        });
        let bytes = document.to_string().into_bytes();
        self.store.put(&key, bytes, Expect::Any).await.unwrap();
    }

    async fn delete(&self, object: &str, subject: &str) -> String {
        let asked = self.api.delete(&name(object), None, &who(subject)).await;
        let refused = asked.map(|_| ()).expect_err("something names it");
        assert_eq!(refused.code, Code::FailedPrecondition);
        refused.to_string()
    }
}

/// Every word in the sources that could be the reason of a condition, so that a new
/// one is in here on the day it is written.
fn every_reason() -> BTreeSet<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut found = BTreeSet::new();
    for part in ["model", "controller", "nodeagent", "api"] {
        read_reasons(&root.join(format!("velstra-cloud-{part}/src")), &mut found);
    }
    for known in ["NoValidHost", "ActionFailed", "Scheduled", "Served"] {
        assert!(found.contains(known), "{known} is not found");
    }
    found
}

fn read_reasons(directory: &Path, into: &mut BTreeSet<String>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            read_reasons(&path, into);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            let is_reason = |word: &&str| {
                word.starts_with(|c: char| c.is_ascii_uppercase())
                    && word.chars().all(|c| c.is_ascii_alphanumeric())
            };
            into.extend(text.split('"').filter(is_reason).map(str::to_string));
        }
    }
}

/// The kinds with a field for the machine they are on. A bare name in a sentence is
/// known by it. Without such a field only a name that says of what kind it is can be
/// told from any other word, unless the sentence is not handed on for its reason.
const ON_A_MACHINE: &[&str] = &[
    "attachments",
    "backups",
    "captures",
    "console-sessions",
    "images",
    "instances",
    "ports",
];

/// Sentences no project is to read, one for each way of naming what is not its own.
fn strange_sentences(kind: &str) -> Vec<String> {
    let mut all = vec![
        format!("see nodes/{NODE}."),
        format!("held by {OTHER}/instances/theirs, and by \"{OTHER}\""),
    ];
    if ON_A_MACHINE.contains(&kind) {
        all.push(format!("{NODE}: out of service: ticket-4711"));
        all.push(format!(
            "answered on {NODE}. it is placed on {NODE} but waits"
        ));
    }
    all
}

fn strange_conditions(of: &str) -> Vec<Value> {
    let mut all = Vec::new();
    for reason in every_reason() {
        for status in ["True", "False", "Unknown"] {
            for (n, message) in strange_sentences(of).into_iter().enumerate() {
                all.push(json!({
                    "kind": format!("{reason}{status}{n}"), "status": status,
                    "reason": reason, "message": message,
                    "observed_generation": 1, "last_transition": 1,
                }));
            }
        }
    }
    all
}

fn digest() -> String {
    format!("sha256:{}", "a".repeat(64))
}

/// Where a captured image of this digest is, in this directory.
fn captured_at(directory: &str) -> String {
    velstra_cloud_model::capture::image_url(directory, &digest())
}

fn stored(kind: &str, half: &str) -> Value {
    let path = format!(
        "{}/tests/stored/{kind}.{half}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// One object of this kind of Ada's project, or of the cell where it has no other
/// place, that names in its status all it can.
async fn put_one(cell: &Cell, kind: &str, place: Place) -> String {
    let object = match place {
        Place::Cell if kind == "projects" => "projects/p1".to_string(),
        Place::Cell => format!("{kind}/x"),
        Place::Project | Place::CellOrProject => format!("projects/p1/{kind}/x"),
        Place::Volume => format!("projects/p1/volumes/v/{kind}/x"),
    };
    let (mut spec, mut status) = (stored(kind, "spec"), stored(kind, "status"));
    spec["node"] = json!(NODE);
    status["node"] = json!(NODE);
    status["conditions"] = json!(strange_conditions(kind));
    match kind {
        "images" => {
            spec["digest"] = json!(digest());
            spec["source_url"] = json!(captured_at(DIRECTORY));
            status["verified_source_url"] = json!(captured_at(DIRECTORY));
            let unread = format!("could not read {DIRECTORY}/x: no such file");
            for reason in ["NotCaptured", "VerificationFailed"] {
                let said = json!({
                    "kind": format!("{reason}Place"), "status": "False", "reason": reason,
                    "message": unread, "observed_generation": 1, "last_transition": 1,
                });
                status["conditions"].as_array_mut().unwrap().push(said);
            }
        }
        "projects" => spec["bindings"] = json!([{ "role": "admin", "members": [ADA] }]),
        "audit" => spec["target"] = json!("projects/p1/instances/x"),
        "usage" => spec["project"] = json!("projects/p1"),
        "volumes" => status["at"] = json!(PLACE),
        "attachments" => spec["at"] = json!(PLACE),
        "instances" => {
            status["devices"] = json!([DEVICE]);
            status["vmm_pid"] = json!(PID);
        }
        "ports" => status["tap_device"] = json!(TAP),
        "backups" => {
            status["agent"] = json!(NODE);
            status["verify_error"] = json!(format!("{NODE}: /srv/x is not there"));
        }
        "operations" => {
            spec["target"] = json!("projects/p1/instances/x");
            status["done"] = json!(true);
            status["error"] = json!(format!("NoValidHost: {NODE}: draining"));
        }
        _ => {}
    }
    cell.put(&object, spec, status).await;
    cell.label(&object).await;
    object
}

fn assert_own(document: &Value, at: &str) {
    let text = document.to_string();
    let pid = PID.to_string();
    for strange in [
        NODE,
        PLACE,
        DEVICE,
        &pid,
        TAP,
        DIRECTORY,
        OTHER,
        "nodes/",
        "ticket-4711",
    ] {
        if let Some(found) = text.find(strange) {
            let from = text[..found].char_indices().rev().nth(120);
            let from = from.map_or(0, |(i, _)| i);
            panic!(
                "{at} names {strange}: ...{}",
                &text[from..found + strange.len()]
            );
        }
    }
}

/// The kinds a project does not read at all.
const NOT_READ: &[&str] = &[
    "backup-targets",
    "bgp-peers",
    "ceph-clusters",
    "device-classes",
    "enrollments",
    "folders",
    "image-sources",
    "maintenance-windows",
    "migrations",
    "nodes",
    "pools",
    "releases",
    "roles",
    "rollouts",
    "users",
];

#[tokio::test]
async fn nothing_a_project_reads_names_a_machine_or_another_project() {
    let (mut not_read, mut not_watched) = (Vec::new(), Vec::new());
    for kind in KINDS {
        let cell = Cell::new().await;
        let object = put_one(&cell, kind.name, kind.place).await;
        let kind = kind.name;
        // The machine says itself which images it has.
        if kind == "images" {
            let mut status = stored("nodes", "status");
            let digest = digest();
            status["images"] = json!([velstra_cloud_model::images::stored_name(&digest)]);
            cell.put(&format!("nodes/{NODE}"), stored("nodes", "spec"), status)
                .await;
        }
        let read = cell.api.get(&name(&object), &who(ADA)).await;
        let whole = cell.api.get(&name(&object), &who(OPERATOR)).await.unwrap();
        assert!(whole.to_string().contains(NODE), "{kind}: the operator");
        match kind {
            "images" => {
                assert_eq!(whole["status"]["cached_on"], json!([NODE]));
                assert_eq!(whole["spec"]["source_url"], captured_at(DIRECTORY));
            }
            "volumes" => assert_eq!(whole["status"]["at"], PLACE),
            "attachments" => assert_eq!(whole["spec"]["at"], PLACE),
            "instances" => {
                assert_eq!(whole["status"]["devices"], json!([DEVICE]));
                assert_eq!(whole["status"]["vmm_pid"], PID);
            }
            "ports" => assert_eq!(whole["status"]["tap_device"], TAP),
            _ => {}
        }
        let read = match read {
            Err(refused) => {
                assert_eq!(refused.code, Code::PermissionDenied, "{kind}: {refused}");
                not_read.push(kind);
                continue;
            }
            Ok(read) => read,
        };
        assert_own(&read, &format!("a read of {kind}"));
        assert_eq!(read["meta"]["labels"], json!({ "tier": "front" }), "{kind}");
        assert_eq!(whole["meta"]["labels"][HANDED_OVER_LABEL], NODE, "{kind}");
        // Status and reason stay: they are the project's to know.
        let said = read["status"]["conditions"].as_array().unwrap();
        for before in strange_conditions(kind) {
            let after = said.iter().find(|c| c["kind"] == before["kind"]);
            let after = after.unwrap_or_else(|| panic!("{kind}: {} is gone", before["kind"]));
            assert_eq!(after["status"], before["status"], "{kind}");
            assert_eq!(after["reason"], before["reason"], "{kind}");
        }
        for parent in ["", "projects/p1"] {
            let listed = cell
                .api
                .list_for(parent, kind, &Filter::none(), &who(ADA))
                .await;
            let Ok(listed) = listed else { continue };
            for item in &listed.items {
                assert_own(item, &format!("a list of {kind} in {parent:?}"));
            }
        }
        if !is_watched(&cell, kind, &object).await {
            not_watched.push(kind);
        }
    }
    assert_eq!(not_read, NOT_READ);
    assert_eq!(not_watched, ["audit"]);
}

/// Whether a watch says anything of a change to this object. What it says is judged.
async fn is_watched(cell: &Cell, kind: &str, object: &str) -> bool {
    let asked = cell
        .api
        .watch_for("", kind, None, Filter::none(), &who(ADA))
        .await;
    let Ok(events) = asked else {
        panic!("{kind} can be read and not watched")
    };
    let mut events = Box::pin(events);
    // Written again, so that there is an event of it.
    let key = format!("/cell-1/{kind}/{object}");
    let entry = cell.store.get(&key).await.unwrap().unwrap();
    let written = cell.store.put(&key, entry.value, Expect::Any).await;
    written.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), events.next()).await;
    let Ok(Some(WatchEvent::Put(document))) = event else {
        return false;
    };
    assert_own(&document, &format!("a watch of {kind}"));
    true
}

/// An instance of Ada's that a machine of the cell has.
async fn a_guest(cell: &Cell, finalizers: Value) -> &'static str {
    let guest = "projects/p1/instances/web";
    let (mut spec, mut status) = (stored("instances", "spec"), stored("instances", "status"));
    spec["node"] = json!(NODE);
    spec["vcpus"] = json!(1);
    spec["memory_mib"] = json!(512);
    status["node"] = json!(NODE);
    status["conditions"] = json!(strange_conditions("instances"));
    cell.put(guest, spec, status).await;
    let key = format!("/cell-1/instances/{guest}");
    let entry = cell.store.get(&key).await.unwrap().unwrap();
    let mut document: Value = serde_json::from_slice(&entry.value).unwrap();
    document["meta"]["finalizers"] = finalizers;
    let bytes = document.to_string().into_bytes();
    cell.store.put(&key, bytes, Expect::Any).await.unwrap();
    guest
}

#[tokio::test]
async fn the_answer_to_a_change_is_what_a_read_says() {
    let cell = Cell::new().await;
    let guest = name(a_guest(&cell, json!(["test"])).await);
    let body = json!({ "meta": { "labels": { "tier": "front" } } });
    let changed = cell.api.patch(&guest, &body, None, &who(ADA)).await;
    assert_own(&changed.unwrap().resource, "a change");
    let whole = cell.api.patch(&guest, &body, None, &who(OPERATOR)).await;
    assert_eq!(whole.unwrap().resource["status"]["node"], NODE);

    let deleted = cell.api.delete(&guest, None, &who(ADA)).await.unwrap();
    assert!(!deleted.gone, "something still holds it");
    assert_own(&deleted.resource, "a delete");
}

/// The file of a captured image is told without its directory. A client that sends the
/// object back as it read it says nothing about the source, and one that names another
/// file still may not.
#[tokio::test]
async fn a_project_sends_a_captured_image_back_as_it_read_it() {
    let cell = Cell::new().await;
    let image = name("projects/p1/images/x");
    let mut spec = stored("images", "spec");
    spec["digest"] = json!(digest());
    spec["source_url"] = json!(captured_at(DIRECTORY));
    let mut status = stored("images", "status");
    status["verified_digest"] = json!(digest());
    status["verified_source_url"] = json!(captured_at(DIRECTORY));
    cell.put(&image.to_string(), spec, status).await;

    let read = cell.api.get(&image, &who(ADA)).await.unwrap();
    assert_eq!(read["spec"]["source_url"], captured_at(""));
    assert_eq!(read["status"]["verified_source_url"], captured_at(""));

    let mut sent = json!({ "spec": read["spec"] });
    sent["spec"]["family"] = json!("golden");
    let changed = cell.api.patch(&image, &sent, None, &who(ADA)).await;
    let answered = changed.unwrap().resource;
    assert_eq!(answered["spec"]["family"], "golden");
    assert_eq!(answered["spec"]["source_url"], captured_at(""));
    let whole = cell.api.get(&image, &who(OPERATOR)).await.unwrap();
    assert_eq!(whole["spec"]["source_url"], captured_at(DIRECTORY));
    assert_eq!(whole["spec"]["family"], "golden");
    assert_eq!(
        whole["status"]["conditions"],
        json!([]),
        "nothing to verify"
    );

    for other in [captured_at("/srv/other"), "file:///etc/passwd".to_string()] {
        let sent = json!({ "spec": { "source_url": other } });
        let refused = cell.api.patch(&image, &sent, None, &who(ADA)).await;
        let refused = refused.map(|_| ()).expect_err(&other);
        assert_eq!(refused.code, Code::PermissionDenied, "{other}");
    }
}

/// What a project reads of a condition, and that the operators read what is stored.
async fn told(cell: &Cell, kind: &str, reason: &str, message: &str) -> String {
    let object = name(&format!("projects/p1/{kind}/x"));
    let mut status = stored(kind, "status");
    status["conditions"] = json!([{
        "kind": "Told", "status": "False", "reason": reason, "message": message,
        "observed_generation": 1, "last_transition": 1,
    }]);
    cell.put(&object.to_string(), stored(kind, "spec"), status)
        .await;
    let mut said = Vec::new();
    for subject in [OPERATOR, ADA] {
        let read = cell.api.get(&object, &who(subject)).await.unwrap();
        let conditions = read["status"]["conditions"].as_array().unwrap();
        let one = conditions.iter().find(|c| c["kind"] == "Told").unwrap();
        said.push(one["message"].as_str().unwrap().to_string());
    }
    assert_eq!(said[0], message, "the operators read all of it");
    said.pop().unwrap()
}

/// It decides where the guest can be moved, and which release the cell has does not
/// concern the project.
#[tokio::test]
async fn a_project_reads_its_machine_type_and_no_release() {
    let cell = Cell::new().await;
    let mut status = stored("instances", "status");
    status["hypervisor"] = json!({ "version": "11.1.2", "machine_type": "pc-i440fx-11.1" });
    let guest = "projects/p1/instances/x";
    cell.put(guest, stored("instances", "spec"), status).await;
    for (subject, version) in [(OPERATOR, json!("11.1.2")), (ADA, Value::Null)] {
        let read = cell.api.get(&name(guest), &who(subject)).await.unwrap();
        let said = &read["status"]["hypervisor"];
        assert_eq!(said["machine_type"], "pc-i440fx-11.1", "{subject}");
        assert_eq!(said["version"], version, "{subject}");
    }
}

#[tokio::test]
async fn a_project_still_reads_why() {
    let cell = Cell::new().await;
    for (kind, reason, message, said) in [
        (
            "instances",
            "NoValidHost",
            "hv-1: draining; hv-2: 0 vcpus free, 4 wanted",
            "no machine of this cell takes the guest now: out of service; not enough \
             processors free",
        ),
        (
            "instances",
            "VolumesUnreadable",
            "pools/local cannot be read, so it is not known which nodes reach this guest's \
             volumes",
            "it cannot be told at the moment where its volumes can be opened",
        ),
        (
            "instances",
            "ActionFailed",
            "reaching the fabric at https://10.0.0.7:50051: connection refused",
            "its machine could not do what is asked; the operators of this cell can read why",
        ),
        (
            "instances",
            "ActionFailed",
            "there is no device class gpu",
            "there is no such device class",
        ),
        (
            "instances",
            "ActionFailed",
            "a disk of the guest could not be opened on this node (failed 3 times in a row; the \
             next attempt is 20 s after the last)",
            "a disk of the guest could not be opened on its machine",
        ),
        (
            "load-balancers",
            "Served",
            "answered on hv-1, hv-2. projects/p1/ports/a is left out",
            "answered. projects/p1/ports/a is left out",
        ),
        (
            "floatingips",
            "PortNotReady",
            "projects/p1/ports/a is placed on hv-1 but the fabric has no port for it yet",
            "projects/p1/ports/a is placed but the fabric has no port for it yet",
        ),
        (
            "volumes",
            "PoolFailed",
            "lvcreate on hv-1: no space",
            "the operators of this cell can read why",
        ),
        (
            "instances",
            "HandedOver",
            "hv-1 has let go of this guest for a migration",
            "it was handed over to another machine, and is ready when that one has taken it over",
        ),
        (
            "instances",
            "OwnershipUnknown",
            "hv-1 cannot read projects/p2/migrations/m",
            "its machine cannot tell at the moment whether it may run the guest",
        ),
        (
            "volumes",
            "WillNotShrink",
            "it is 4 GiB and was asked to be 2 GiB",
            "it is 4 GiB and was asked to be 2 GiB",
        ),
    ] {
        assert_eq!(told(&cell, kind, reason, message).await, said);
    }
}

/// The sentences of a node about a guest that moves, and about a disk it cannot sync.
#[tokio::test]
async fn a_project_reads_that_its_guest_moves_and_not_where_to() {
    const MOVES: &str = "it is being moved to another machine, and nothing is done until it is \
                         clear where it runs";
    const ATTACHED: &str = "a volume that is attached to it cannot go along while it runs, and it \
                            runs on where it is. Detach the volume, or move the guest with the \
                            mode Reboot";
    const OLD_COPY: &str =
        "it runs on another machine now, and an old copy of it has not ended yet";
    const ENDS_FIRST: &str = "an old copy of it has to end before it is started again";
    const NOT_MOVED: &str = "it could not be moved to another machine, and that is not tried again \
                             by itself";
    const DISK: &str = "a disk of the guest cannot be used on its machine at the moment";
    const ANY: &str = "its machine could not do what is asked; the operators of this cell can \
                       read why";
    let cell = Cell::new().await;
    let m = "projects/p2/migrations/m";
    for (message, said) in [
        (
            format!(
                "this guest is being moved to {NODE} and is not stopped before {NODE} has said \
                 whether it arrived. If {NODE} is gone for good, turn it off and confirm that on \
                 the node; see {m}"
            ),
            MOVES,
        ),
        (
            format!(
                "the hypervisor of this guest does not answer while it is being moved to {NODE}; \
                 nothing is done until it does, or {NODE} says where the guest is"
            ),
            MOVES,
        ),
        (
            format!(
                "this guest stopped running here while it was being moved to {NODE}; it is not \
                 started again until {NODE} says whether it arrived"
            ),
            MOVES,
        ),
        (
            format!("this guest runs on {NODE} and could not be ended here: no answer"),
            OLD_COPY,
        ),
        (
            format!(
                "{NODE} was fenced after this guest had arrived there; the copy here has to end \
                 before the guest is started again: no answer"
            ),
            ENDS_FIRST,
        ),
        (
            format!(
                "3 transfers to {NODE} failed, and no further one is begun; delete {m} and look \
                 at the hypervisors' logs on both nodes"
            ),
            NOT_MOVED,
        ),
        (
            "the agent on rack7-hv3 does not say that it takes projects/p1/volumes/v along with \
             this guest. Update it, detach what is attached, or create the migration with the \
             mode Reboot"
                .to_string(),
            ATTACHED,
        ),
        (
            "/var/lib/cell/web/root.raw cannot be synced, so no guest is given it: \
             Input/output error (os error 5)"
                .to_string(),
            DISK,
        ),
        (
            "projects/p1/instances/x is on its way in; it is not started from its disk now"
                .to_string(),
            MOVES,
        ),
        (
            "guest-in-x.service is still here from an earlier move and may run this guest, so it \
             gets no other receiver"
                .to_string(),
            ANY,
        ),
        ("guest-x.service did not stop".to_string(), ANY),
        (
            "no gpu here".to_string(),
            "its machine has no device of the class it asks for",
        ),
        (
            "no further gpu here".to_string(),
            "its machine has fewer devices of the class than it asks for",
        ),
        (
            "no free gpu here — 0000:41:00.0: another guest is using it".to_string(),
            "no device of the class it asks for is free on its machine",
        ),
    ] {
        let read = told(&cell, "instances", "ActionFailed", &message).await;
        assert_eq!(read, said, "{message}");
    }
    for be in ["opened", "synced", "read"] {
        let disk = format!("/var/lib/cell/v.raw cannot be {be}, so no guest is given it: failed");
        let read = told(&cell, "attachments", "ActionFailed", &disk).await;
        assert_eq!(read, DISK);
    }
}

#[tokio::test]
async fn a_failed_operation_says_what_its_target_says() {
    let cell = Cell::new().await;
    let target = "projects/p1/instances/x";
    let mut status = stored("instances", "status");
    status["observed_generation"] = json!(1);
    status["conditions"] = json!([{
        "kind": "Ready", "status": "False", "reason": "NoValidHost",
        "message": format!("{NODE}: not ready"),
        "observed_generation": 1, "last_transition": 1,
    }]);
    cell.put(target, stored("instances", "spec"), status).await;
    let mut spec = stored("operations", "spec");
    spec["target"] = json!(target);
    spec["target_generation"] = json!(1);
    spec["verb"] = json!("create");
    let operation = "projects/p1/operations/o";
    cell.put(operation, spec, stored("operations", "status"))
        .await;
    let read = async |subject| {
        let read = cell.api.get(&name(operation), &who(subject)).await;
        read.unwrap()["status"]["error"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(
        read(OPERATOR).await,
        format!("NoValidHost: {NODE}: not ready")
    );
    assert_eq!(
        read(ADA).await,
        "NoValidHost: no machine of this cell takes the guest now: out of service"
    );
}

#[tokio::test]
async fn a_refused_delete_names_what_the_caller_may_read_and_counts_the_rest() {
    let cell = Cell::new().await;
    let network = "projects/p1/networks/n";
    cell.put(
        network,
        stored("networks", "spec"),
        stored("networks", "status"),
    )
    .await;
    let port_on_it = async |port: &str| {
        let mut spec = stored("ports", "spec");
        spec["network"] = json!(network);
        cell.put(port, spec, stored("ports", "status")).await;
    };
    let theirs = ["projects/p2/ports/a", "projects/p2/ports/b"];

    port_on_it(theirs[0]).await;
    let why = cell.delete(network, ADA).await;
    assert!(
        why.contains("named by 1 object that you may not read."),
        "{why}"
    );
    assert!(!why.contains("p2"), "{why}");

    port_on_it(theirs[1]).await;
    port_on_it("projects/p1/ports/mine").await;
    let why = cell.delete(network, ADA).await;
    let said = "named by projects/p1/ports/mine, and by 2 objects that you may not read.";
    assert!(why.contains(said), "{why}");
    assert!(!why.contains("p2"), "{why}");

    // One that nobody can read is counted and named by the same rule.
    let key = "/cell-1/ports/projects/p2/ports/c";
    let torn = json!({ "meta": { "name": "projects/p2/ports/c" }, "spec": { "network": network } });
    let bytes = torn.to_string().into_bytes();
    cell.store.put(key, bytes, Expect::Any).await.unwrap();
    let why = cell.delete(network, ADA).await;
    assert!(why.contains("by 3 objects that you may not read"), "{why}");
    let why = cell.delete(network, OPERATOR).await;
    for port in theirs {
        assert!(why.contains(port), "the operator reads all: {why}");
    }
    assert!(why.contains("ports/c (which cannot be read)"), "{why}");

    // However many there are, what is not to be read does not take the place of
    // what is.
    for n in 0..6 {
        port_on_it(&format!("projects/p1/ports/more-{n}")).await;
    }
    let why = cell.delete(network, ADA).await;
    let said = " and 2 more, and by 3 objects that you may not read";
    assert!(why.contains(said), "{why}");
}

#[tokio::test]
async fn a_port_of_a_guest_elsewhere_is_refused_without_its_name() {
    let cell = Cell::new().await;
    let port = "projects/p1/ports/a";
    cell.put(port, stored("ports", "spec"), stored("ports", "status"))
        .await;
    let mut spec = stored("instances", "spec");
    spec["ports"] = json!([port]);
    let theirs = "projects/p2/instances/theirs";
    cell.put(theirs, spec, stored("instances", "status")).await;
    let body = json!({ "id": "web", "spec": {
        "vcpus": 1, "memory_mib": 512, "ports": [port],
    }});
    let asked = cell
        .api
        .create("projects/p1", "instances", &body, &who(ADA))
        .await;
    let why = asked.map(|_| ()).unwrap_err().to_string();
    assert!(why.contains("is already another guest's"), "{why}");
    assert!(!why.contains("p2"), "{why}");
}

#[tokio::test]
async fn why_a_guest_is_not_brought_back_is_said_without_the_machine() {
    let cell = Cell::new().await;
    let guest = name(a_guest(&cell, json!([])).await);
    let (mut spec, status) = (stored("nodes", "spec"), stored("nodes", "status"));
    let mut told = Vec::new();
    for (policy, fence_after_s) in [("leave", 0), ("restart", 0), ("restart", 60)] {
        spec["fence_after_s"] = json!(fence_after_s);
        cell.put(&format!("nodes/{NODE}"), spec.clone(), status.clone())
            .await;
        let key = format!("/cell-1/instances/{guest}");
        let entry = cell.store.get(&key).await.unwrap().unwrap();
        let mut document: Value = serde_json::from_slice(&entry.value).unwrap();
        document["spec"]["on_node_loss"] = json!(policy);
        document["status"]["state"] = json!("Running");
        let bytes = document.to_string().into_bytes();
        cell.store.put(&key, bytes, Expect::Any).await.unwrap();

        let whole = cell.api.explain_recovery(&guest, &who(OPERATOR)).await;
        let whole = whole.unwrap();
        assert_eq!(whole["node"], NODE);
        let said = cell.api.explain_recovery(&guest, &who(ADA)).await.unwrap();
        assert_own(&said, "why it is not brought back");
        assert_eq!(said["why"], whole["why"]);
        assert_ne!(said["detail"], "");
        told.push(said["why"].as_str().unwrap().to_string());
    }
    let reasons = ["PolicyIsLeave", "NodeDoesNotFence", "FenceNotConfirmed"];
    assert_eq!(told, reasons);
}

#[tokio::test]
async fn a_machine_without_a_console_is_not_named() {
    let cell = Cell::new().await;
    let (spec, status) = (stored("nodes", "spec"), stored("nodes", "status"));
    cell.put(&format!("nodes/{NODE}"), spec, status).await;
    let session = "projects/p1/console-sessions/x";
    let (mut spec, status) = (
        stored("console-sessions", "spec"),
        stored("console-sessions", "status"),
    );
    spec["node"] = json!(NODE);
    cell.put(session, spec, status).await;
    let asked = cell.api.console_endpoint_for(&name(session)).await;
    let why = asked.unwrap_err().to_string();
    assert!(why.contains("serves no console"), "{why}");
    assert!(!why.contains(NODE), "{why}");
}

/// What is not told is not cleared by whoever sends back what they read.
#[tokio::test]
async fn sending_back_what_was_read_keeps_what_was_not() {
    let cell = Cell::new().await;
    for (kind, node, agent) in [("instances", "node", "node"), ("backups", "", "agent")] {
        let object = match kind {
            "instances" => a_guest(&cell, json!([])).await.to_string(),
            _ => {
                let object = "projects/p1/backups/x";
                let mut status = stored("backups", "status");
                status["agent"] = json!(NODE);
                cell.put(object, stored("backups", "spec"), status).await;
                object.to_string()
            }
        };
        let read = cell.api.get(&name(&object), &who(ADA)).await.unwrap();
        let labels = json!({ "tier": "front" });
        let mut body = json!({ "meta": { "labels": labels } });
        if kind == "instances" {
            body["spec"] = read["spec"].clone();
            body["spec"]["vcpus"] = json!(2);
        }
        let changed = cell.api.patch(&name(&object), &body, None, &who(ADA)).await;
        changed.unwrap_or_else(|why| panic!("{kind}: {why}"));
        let whole = cell.api.get(&name(&object), &who(OPERATOR)).await.unwrap();
        assert_eq!(whole["meta"]["labels"], labels, "{kind}");
        assert_eq!(whole["status"][agent], NODE, "{kind}");
        if !node.is_empty() {
            assert_eq!(whole["spec"][node], NODE, "{kind}");
            assert_eq!(whole["spec"]["vcpus"], 2, "{kind}");
        }
        // And the status is nobody's to send over REST, whatever is in it.
        let body = json!({ "status": read["status"] });
        let refused = cell.api.patch(&name(&object), &body, None, &who(ADA)).await;
        let refused = refused.map(|_| ()).unwrap_err();
        assert_eq!(refused.code, Code::InvalidArgument, "{kind}");
    }
}

/// Which class a guest asks for, and how many, is the project's own and stays.
#[tokio::test]
async fn a_project_reads_the_classes_of_its_devices() {
    let cell = Cell::new().await;
    let guest = "projects/p1/instances/web";
    let (mut spec, mut status) = (stored("instances", "spec"), stored("instances", "status"));
    spec["devices"] = json!(["gpu", "gpu"]);
    status["devices"] = json!([DEVICE, "0000:42:00.0"]);
    cell.put(guest, spec, status).await;
    let read = cell.api.get(&name(guest), &who(ADA)).await.unwrap();
    assert_eq!(read["spec"]["devices"], json!(["gpu", "gpu"]));
    assert_eq!(read["status"].get("devices"), None);
}

/// Where a guest was is not told, so neither is whether a guess at it is right: not by a
/// change, and not by a list or a watch that is narrowed by it.
#[tokio::test]
async fn the_labels_of_the_cell_are_not_confirmed() {
    let cell = Cell::new().await;
    let guest = a_guest(&cell, json!([])).await;
    cell.label(guest).await;
    for label in [FENCED_FROM_LABEL, HANDED_OVER_LABEL] {
        let mut answers = BTreeSet::new();
        let stored = format!("other-hv,{NODE}");
        for guess in [json!(stored), json!(NODE), json!("hv-9"), Value::Null] {
            let body = json!({ "meta": { "labels": { label: guess } } });
            let asked = cell.api.patch(&name(guest), &body, None, &who(ADA)).await;
            let refused = asked.map(|_| ()).unwrap_err();
            assert_eq!(refused.code, Code::InvalidArgument, "{label}");
            answers.insert(refused.to_string());
        }
        assert_eq!(answers.len(), 1, "{answers:?}");

        for text in [label.to_string(), format!("{label}={NODE}")] {
            let narrowed = Filter {
                labels: velstra_cloud_model::meta::parse_selector(&text),
                ..Filter::none()
            };
            for parent in ["", "projects/p1"] {
                let list = |subject| {
                    let (api, narrowed) = (cell.api.clone(), narrowed.clone());
                    async move {
                        let who = who(subject);
                        api.list_for(parent, "instances", &narrowed, &who).await
                    }
                };
                let refused = list(ADA).await.map(|_| ()).unwrap_err();
                assert_eq!(refused.code, Code::InvalidArgument, "{text}");
                assert!(list(OPERATOR).await.is_ok(), "{text}");
                let watched = cell
                    .api
                    .watch_for(parent, "instances", None, narrowed.clone(), &who(ADA))
                    .await;
                let refused = watched.map(|_| ()).unwrap_err();
                assert_eq!(refused.code, Code::InvalidArgument, "{text}");
            }
        }
    }
    // Its own label is changed as ever, and the others stay.
    let body = json!({ "meta": { "labels": { "tier": "back" } } });
    let changed = cell.api.patch(&name(guest), &body, None, &who(ADA)).await;
    assert_own(&changed.unwrap().resource, "a change");
    let whole = cell.api.get(&name(guest), &who(OPERATOR)).await.unwrap();
    assert_eq!(whole["meta"]["labels"]["tier"], "back");
    assert_eq!(whole["meta"]["labels"][HANDED_OVER_LABEL], NODE);
}

/// Nor by a list or a watch that asks for what one machine has: the answer is the same
/// for the machine a guest is on, for another one and for none.
#[tokio::test]
async fn a_project_does_not_ask_for_what_one_machine_has() {
    let cell = Cell::new().await;
    a_guest(&cell, json!([])).await;
    let mut answers = BTreeSet::new();
    for node in [NODE, "hv-9", ""] {
        let narrowed = Filter::for_node(node);
        for parent in ["", "projects/p1"] {
            let list = async |subject| {
                let who = who(subject);
                cell.api
                    .list_for(parent, "instances", &narrowed, &who)
                    .await
            };
            let refused = list(ADA).await.map(|_| ()).unwrap_err();
            assert_eq!(refused.code, Code::InvalidArgument, "{node:?}");
            answers.insert(refused.to_string());
            let found = list(OPERATOR).await.unwrap().items.len();
            assert_eq!(found, usize::from(node == NODE), "{node:?}");

            let ada = who(ADA);
            let watched = cell
                .api
                .watch_for(parent, "instances", None, narrowed.clone(), &ada)
                .await;
            let refused = watched.map(|_| ()).unwrap_err();
            assert_eq!(refused.code, Code::InvalidArgument, "{node:?}");
            answers.insert(refused.to_string());
        }
    }
    assert_eq!(answers.len(), 1, "{answers:?}");

    // Its pool is a volume's own, and a project may ask by it.
    let by_pool = Filter::for_pool("nvme");
    let ada = who(ADA);
    let asked = cell.api.list_for("projects/p1", "volumes", &by_pool, &ada);
    assert!(asked.await.is_ok());
}
