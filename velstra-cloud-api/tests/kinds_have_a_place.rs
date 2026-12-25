//! Each kind lives in one place: the cell, or a project.
//!
//! What the cell keeps for one of its own, a machine's credential or a person's
//! password, it keeps under the bare id. So a name that ends in the same id
//! somewhere else has to mean nothing, for every verb, whether an object is
//! there or not.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tonic::Request as Call;
use tower::ServiceExt;
use velstra_cloud_api::{
    Api, Identity, StaticTokenVerifier,
    core::{COLLECTIONS, Filter, WatchEvent},
    grpc::Service,
    sessions::{IdentityStore, StoreTokenVerifier},
};
use velstra_cloud_model::{meta::Placement, place::CellName};
use velstra_cloud_proto::v1::{self, admin_server::Admin};
use velstra_cloud_store::{Expect, MemoryStore, Store, key_for};

const OPERATOR: &str = "ops";
const EDITOR: &str = "ada";
const VIEWER: &str = "vic";
const GUEST: &str = "projects/p1/instances/web";
const ELSEWHERE: &str = "projects/p2/instances/theirs";
const PASSWORD: &str = "correct horse battery";

/// Those that are the cell's, and nobody's in a project.
const OF_THE_CELL: [&str; 17] = [
    "audit",
    "backup-targets",
    "bgp-peers",
    "ceph-clusters",
    "device-classes",
    "enrollments",
    "flavors",
    "folders",
    "image-sources",
    "maintenance-windows",
    "nodes",
    "pools",
    "projects",
    "releases",
    "roles",
    "rollouts",
    "users",
];

/// Those that are always in a project.
const OF_A_PROJECT: [&str; 16] = [
    "attachments",
    "backup-schedules",
    "backups",
    "captures",
    "console-sessions",
    "floatingips",
    "instances",
    "load-balancers",
    "migrations",
    "ports",
    "routers",
    "security-groups",
    "snapshot-schedules",
    "snapshots",
    "usage",
    "volumes",
];

/// Those the platform writes when something happens.
const WRITTEN_BY_THE_PLATFORM: [&str; 4] = ["audit", "console-sessions", "operations", "usage"];

struct Cell {
    api: Api,
    rest: Router,
    store: Arc<dyn Store>,
}

impl Cell {
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let placement = Placement {
            region: "eu-central".into(),
            cell: "cell-1".into(),
        };
        let identity = IdentityStore::new(store.clone(), &placement.region, &placement.cell);
        let known = [OPERATOR, EDITOR, VIEWER].map(|w| (w.to_string(), Identity::new(w)));
        let verifier = StoreTokenVerifier::new(identity)
            .with_fallback(Arc::new(StaticTokenVerifier::new(known)));
        let api = Api::new(store.clone(), "eu-central", "cell-1", Arc::new(verifier))
            .with_cell_admins(vec![OPERATOR.to_string()]);
        api.identity()
            .bootstrap_admin("root", PASSWORD)
            .await
            .unwrap();
        let rest = velstra_cloud_api::rest::router(api.clone());
        let cell = Self { api, rest, store };
        cell.made("nodes", "hv-1", json!({})).await;
        let bindings = json!([
            { "role": "editor", "members": [EDITOR] },
            { "role": "viewer", "members": [VIEWER] },
        ]);
        cell.made("projects", "p1", json!({ "bindings": bindings }))
            .await;
        cell.made("projects", "p2", json!({})).await;
        let guest = json!({ "vcpus": 1, "memoryMib": 512, "rootDiskGib": 2 });
        cell.made("projects/p1/instances", "web", guest.clone())
            .await;
        cell.made("projects/p2/instances", "theirs", guest).await;
        cell
    }

    async fn ask(&self, who: &str, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let body = match body {
            Value::Null => Body::empty(),
            body => Body::from(body.to_string()),
        };
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {who}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap();
        let response = self.rest.clone().oneshot(request).await.unwrap();
        let status = response.status();
        // A watch that was granted has no end.
        let whole = axum::body::to_bytes(response.into_body(), 1 << 20);
        let bytes = tokio::time::timeout(Duration::from_secs(1), whole).await;
        let bytes = bytes.map(Result::unwrap).unwrap_or_default();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    async fn made(&self, collection: &str, id: &str, spec: Value) {
        let body = json!({ "id": id, "spec": spec });
        let (status, answer) = self.ask(OPERATOR, "POST", collection, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{collection}/{id}: {answer}");
    }

    /// Refused for where it is, whoever asks. Anything else is what is said.
    async fn refuses(&self, who: &str, method: &str, path: &str, body: Value) -> Option<String> {
        let (status, answer) = self.ask(who, method, path, body).await;
        let refused = status == StatusCode::BAD_REQUEST && answer["error"]["field"] == "meta.name";
        (!refused).then(|| format!("{method} {path} by {who}: {status} {answer}"))
    }

    /// Put a copy of `from` into the store under a name the API gives nobody.
    async fn planted(&self, from: &str, name: &str) {
        let kind = from.rsplit('/').nth(1).unwrap();
        let entry = self
            .store
            .get(&key_for("cell-1", kind, from))
            .await
            .unwrap();
        let mut document: Value = serde_json::from_slice(&entry.unwrap().value).unwrap();
        document["meta"]["name"]["segments"] = json!(name.split('/').collect::<Vec<_>>());
        let key = key_for("cell-1", kind, name);
        let bytes = document.to_string().into_bytes();
        self.store.put(&key, bytes, Expect::Absent).await.unwrap();
    }

    async fn stored(&self, kind: &str) -> Vec<String> {
        let prefix = velstra_cloud_store::prefix_for("cell-1", kind);
        let entries = self.store.list(&prefix).await.unwrap();
        entries.into_iter().map(|e| e.key).collect()
    }

    async fn credentials_of(&self, machine: &str) -> usize {
        let mut held = 0;
        for kind in ["nodes", "pools"] {
            let name = format!("{kind}/{machine}").parse().unwrap();
            let agent = CellName::of(kind, &name).unwrap();
            let found = self.api.identity().agent_credentials_for(&agent).await;
            held += found.unwrap().len();
        }
        held
    }

    /// Give a guest to a node, as its agent would say it.
    async fn runs(&self, guest: &str) {
        let key = key_for("cell-1", "instances", guest);
        let entry = self.store.get(&key).await.unwrap().unwrap();
        let mut document: Value = serde_json::from_slice(&entry.value).unwrap();
        document["status"]["node"] = json!("hv-1");
        let bytes = document.to_string().into_bytes();
        let expect = Expect::Revision(entry.revision);
        self.store.put(&key, bytes, expect).await.unwrap();
    }

    async fn binds(&self, role: &str, member: &str) {
        let spec = json!({ "spec": { "bindings": [{ "role": role, "members": [member] }] } });
        let (status, answer) = self.ask(OPERATOR, "PATCH", "projects/p1", spec).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }

    /// Open a console as `who`, and say what the stream answers `with`.
    async fn stream(&self, who: &str, meanwhile: impl Future<Output = ()>) -> (StatusCode, Value) {
        let (status, grant) = self
            .ask(who, "POST", &format!("{GUEST}:console"), json!({}))
            .await;
        assert_eq!(status, StatusCode::OK, "{grant}");
        meanwhile.await;
        self.attach(GUEST, &grant).await
    }

    async fn attach(&self, guest: &str, grant: &Value) -> (StatusCode, Value) {
        let of = |key: &str| grant[key].as_str().unwrap().to_string();
        let query = format!("session={}&ticket={}", of("session"), of("ticket"));
        let request = Request::builder()
            .uri(format!("/api/v1/{guest}:consoleStream?{query}"))
            .body(Body::empty())
            .unwrap();
        let response = self.rest.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

fn none(wrong: Vec<Option<String>>) {
    let wrong: Vec<String> = wrong.into_iter().flatten().collect();
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

#[tokio::test]
async fn what_is_the_cells_is_not_made_in_a_project() {
    let cell = Cell::new().await;
    let mut wrong = Vec::new();
    for kind in OF_THE_CELL {
        let before = cell.stored(kind).await;
        for who in [EDITOR, OPERATOR] {
            let body = json!({ "id": "hv-1", "spec": {} });
            let path = format!("projects/p1/{kind}");
            wrong.push(cell.refuses(who, "POST", &path, body).await);
        }
        // An audit line about a refusal is one the platform writes itself.
        if kind != "audit" && cell.stored(kind).await != before {
            wrong.push(Some(format!("{kind}: something was stored")));
        }
    }
    assert_eq!(
        cell.credentials_of("hv-1").await,
        1,
        "a credential was made"
    );
    none(wrong);
}

#[tokio::test]
async fn what_is_a_projects_is_not_made_in_the_cell() {
    let cell = Cell::new().await;
    let mut wrong = Vec::new();
    for kind in OF_A_PROJECT {
        let body = json!({ "id": "x", "spec": {} });
        wrong.push(cell.refuses(OPERATOR, "POST", kind, body).await);
    }
    none(wrong);
}

/// Every verb, on a name with nothing behind it and on one the store holds.
#[tokio::test]
async fn a_name_in_the_wrong_place_means_nothing() {
    let cell = Cell::new().await;
    cell.planted("nodes/hv-1", "projects/p1/nodes/hv-1").await;
    let mut wrong = Vec::new();
    for kind in OF_THE_CELL {
        let name = format!("projects/p1/{kind}/hv-1");
        for who in [EDITOR, OPERATOR] {
            wrong.push(cell.refuses(who, "GET", &name, Value::Null).await);
            wrong.push(
                cell.refuses(who, "PATCH", &name, json!({ "spec": {} }))
                    .await,
            );
            wrong.push(cell.refuses(who, "DELETE", &name, Value::Null).await);
        }
        let forced = format!("{name}?force=true");
        wrong.push(cell.refuses(OPERATOR, "DELETE", &forced, Value::Null).await);
        let under = format!("projects/p1/{kind}");
        wrong.push(cell.refuses(EDITOR, "GET", &under, Value::Null).await);
        let watched = format!("{under}?watch=true");
        wrong.push(cell.refuses(EDITOR, "GET", &watched, Value::Null).await);
    }
    for verb in ["issueCredential", "joinFile", "cloudInit", "installMedium"] {
        let name = format!("projects/p1/nodes/hv-1:{verb}");
        wrong.push(cell.refuses(EDITOR, "POST", &name, json!({})).await);
    }
    let asked = "projects/p1/nodes/hv-1:explainMaintenance";
    wrong.push(cell.refuses(EDITOR, "GET", asked, Value::Null).await);
    none(wrong);
    assert_eq!(cell.credentials_of("hv-1").await, 1);
}

/// What the store may hold from before is not shown among the cell's own.
#[tokio::test]
async fn an_object_in_the_wrong_place_is_not_listed() {
    let cell = Cell::new().await;
    cell.planted("nodes/hv-1", "projects/p1/nodes/hv-2").await;
    let (_, listed) = cell.ask(OPERATOR, "GET", "nodes", Value::Null).await;
    let names: Vec<&Value> = listed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| &n["meta"]["name"])
        .collect();
    assert_eq!(names, ["nodes/hv-1"]);
}

/// Somebody keeps their password and their sessions when a name that only ends
/// like theirs is deleted.
#[tokio::test]
async fn a_delete_in_a_project_leaves_the_people_of_the_cell_alone() {
    let cell = Cell::new().await;
    let signed_in = cell.api.identity().sign_in("root", PASSWORD).await.unwrap();
    let there = "projects/p1/users/root";
    cell.ask(EDITOR, "DELETE", there, Value::Null).await;
    cell.planted("users/root", there).await;
    cell.ask(EDITOR, "DELETE", there, Value::Null).await;
    assert!(cell.api.identity().session_present(&signed_in.token).await);
    cell.api.identity().sign_in("root", PASSWORD).await.unwrap();
}

#[tokio::test]
async fn over_grpc_too() {
    let cell = Cell::new().await;
    let grpc = Service::new(cell.api.clone());
    fn asked<T>(message: T) -> Call<T> {
        let mut call = Call::new(message);
        let token = format!("Bearer {EDITOR}").parse().unwrap();
        call.metadata_mut().insert("authorization", token);
        call
    }
    let made = grpc
        .create_node(asked(v1::CreateNodeRequest {
            parent: "projects/p1".into(),
            node_id: "hv-1".into(),
            ..Default::default()
        }))
        .await;
    assert_eq!(made.unwrap_err().code(), tonic::Code::InvalidArgument);
    let gone = grpc
        .delete_node(asked(v1::DeleteRequest {
            name: "projects/p1/nodes/hv-1".into(),
            ..Default::default()
        }))
        .await;
    assert_eq!(gone.unwrap_err().code(), tonic::Code::InvalidArgument);
    assert_eq!(cell.credentials_of("hv-1").await, 1);
}

/// An operator of the cell included: these records say what happened.
#[tokio::test]
async fn nobody_sends_what_the_platform_writes() {
    let cell = Cell::new().await;
    cell.runs(GUEST).await;
    let (_, grant) = cell
        .ask(EDITOR, "POST", &format!("{GUEST}:console"), json!({}))
        .await;
    let session = grant["session"].as_str().unwrap().to_string();
    let mut wrong = Vec::new();
    for kind in WRITTEN_BY_THE_PLATFORM {
        let under = match kind {
            "audit" => kind.to_string(),
            _ => format!("projects/p1/{kind}"),
        };
        let name = match kind {
            "console-sessions" => session.clone(),
            _ => format!("{under}/x"),
        };
        for who in [EDITOR, OPERATOR] {
            for (method, path) in [("POST", &under), ("PATCH", &name), ("DELETE", &name)] {
                if (kind, method, who) == ("audit", "DELETE", OPERATOR) {
                    continue; // The one that may be cleared away, below.
                }
                let body = json!({ "id": "x", "spec": { "instance": ELSEWHERE } });
                let (status, answer) = cell.ask(who, method, path, body).await;
                let refused = matches!(status, StatusCode::BAD_REQUEST | StatusCode::FORBIDDEN);
                wrong.push((!refused).then(|| format!("{method} {path} {who}: {status} {answer}")));
            }
        }
    }
    none(wrong);
    // And the session the platform wrote is still what it was.
    let (status, stored) = cell.ask(OPERATOR, "GET", &session, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    assert_eq!(stored["spec"]["instance"], GUEST);
}

/// An operator of the cell may remove a record of the audit, and only they. That
/// they did is a record too.
#[tokio::test]
async fn an_operator_clears_away_an_audit_record() {
    let cell = Cell::new().await;
    // Refused, which is what is written down.
    let (status, _) = cell.ask(EDITOR, "DELETE", "nodes/hv-1", Value::Null).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, listed) = cell.ask(OPERATOR, "GET", "audit", Value::Null).await;
    let about = |r: &&Value| r["spec"]["target"] == "nodes/hv-1" && r["spec"]["subject"] == EDITOR;
    let record = listed["items"].as_array().unwrap().iter().find(about);
    let record = record.unwrap()["meta"]["name"].as_str().unwrap();
    for role in ["viewer", "operator", "editor", "admin"] {
        cell.binds(role, EDITOR).await;
        let (status, said) = cell.ask(EDITOR, "DELETE", record, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{role}: {said}");
    }
    let node = CellName::of("nodes", &"nodes/hv-1".parse().unwrap()).unwrap();
    let identity = cell.api.identity();
    let token = identity
        .mint_agent_credential_for(&node, None, "test")
        .await
        .unwrap();
    // It is one, so what is refused below is what it asks for.
    let (status, said) = cell.ask(&token, "GET", "nodes/hv-1", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{said}");
    let (status, said) = cell.ask(&token, "DELETE", record, Value::Null).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{said}");

    let (status, said) = cell.ask(OPERATOR, "DELETE", record, Value::Null).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{said}");
    let (_, listed) = cell.ask(OPERATOR, "GET", "audit", Value::Null).await;
    let says_so = |r: &Value| {
        let spec = &r["spec"];
        spec["target"] == record && spec["verb"] == "delete" && spec["subject"] == OPERATOR
    };
    let listed = listed["items"].as_array().unwrap();
    assert!(listed.iter().any(says_so), "{listed:#?}");
    assert!(!listed.iter().any(|r| r["meta"]["name"] == record));
}

/// A console session is a record of a visit, and nobody can take it away. It goes
/// by itself, so its project does not wait for it.
#[tokio::test]
async fn a_console_session_does_not_hold_its_project() {
    let cell = Cell::new().await;
    cell.runs(GUEST).await;
    let (status, grant) = cell
        .ask(EDITOR, "POST", &format!("{GUEST}:console"), json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "{grant}");
    // In a project with nothing else in it.
    cell.made("projects", "p3", json!({})).await;
    let session = grant["session"].as_str().unwrap();
    let moved = session.replace("projects/p1/", "projects/p3/");
    cell.planted(session, &moved).await;
    let (status, said) = cell
        .ask(OPERATOR, "DELETE", "projects/p3", Value::Null)
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{said}");
}

/// Nor is one that was never served said to be gone.
#[tokio::test]
async fn a_watch_does_not_name_an_object_in_the_wrong_place() {
    use futures::StreamExt;
    let cell = Cell::new().await;
    let who = Identity::new(OPERATOR);
    let watched = cell
        .api
        .watch_for("", "nodes", None, Filter::none(), &who)
        .await
        .unwrap();
    let mut events = Box::pin(watched);
    let there = "projects/p1/nodes/hv-1";
    cell.planted("nodes/hv-1", there).await;
    let key = key_for("cell-1", "nodes", there);
    let entry = cell.store.get(&key).await.unwrap().unwrap();
    let expect = Expect::Revision(entry.revision);
    cell.store.delete(&key, expect).await.unwrap();
    cell.made("nodes", "hv-2", json!({})).await;
    loop {
        let next = tokio::time::timeout(Duration::from_secs(5), events.next());
        let event = next.await.expect("the watch said nothing");
        match event.expect("the watch ended") {
            WatchEvent::Delete { name, .. } => panic!("{name} is gone"),
            WatchEvent::Put(node) if node.to_string().contains("hv-2") => break,
            _ => {}
        }
    }
}

/// The stream asks again: a ticket says who was allowed when it was made.
#[tokio::test]
async fn a_console_opens_for_who_may_have_it_now() {
    let cell = Cell::new().await;
    cell.runs(GUEST).await;
    // Allowed, and told that this request is no websocket.
    let (status, said) = cell.stream(EDITOR, async {}).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    let why = said["error"]["message"].as_str().unwrap();
    assert!(why.contains("websocket"), "{why}");
    // Meanwhile only allowed to watch, and the ticket is one to type with.
    let (status, said) = cell.stream(EDITOR, cell.binds("viewer", EDITOR)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{said}");
    // One to watch with is good for as long as they may watch.
    let (status, said) = cell.stream(EDITOR, async {}).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    let (status, said) = cell.stream(EDITOR, cell.binds("viewer", VIEWER)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{said}");
}

/// A session is about a guest in its own project, whatever it says.
#[tokio::test]
async fn a_console_session_is_about_a_guest_beside_it() {
    let cell = Cell::new().await;
    cell.runs(GUEST).await;
    let (_, grant) = cell
        .ask(OPERATOR, "POST", &format!("{GUEST}:console"), json!({}))
        .await;
    let session = grant["session"].as_str().unwrap();
    let moved = session.replace("projects/p1/", "projects/p2/");
    cell.planted(session, &moved).await;
    let grant = json!({ "session": moved, "ticket": grant["ticket"] });
    let (status, said) = cell.attach(GUEST, &grant).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{said}");
}

/// A role is the cell's to define, and a binding names one of those.
#[tokio::test]
async fn a_binding_names_a_role_of_the_cell() {
    let cell = Cell::new().await;
    let own = json!({ "id": "mine", "spec": { "grants": [
        { "verb": "administer", "collections": ["instances"] }
    ] } });
    let refused = cell
        .refuses(EDITOR, "POST", "projects/p1/roles", own.clone())
        .await;
    none(vec![refused]);
    let (status, _) = cell.ask(EDITOR, "POST", "roles", own).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let bindings = json!([{ "role": "projects/p1/roles/mine", "members": [EDITOR] }]);
    let (status, answer) = cell
        .ask(
            OPERATOR,
            "PATCH",
            "projects/p1",
            json!({ "spec": { "bindings": bindings } }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
}

/// Watching is reading, and it is the kind watched that is read.
#[tokio::test]
async fn a_watch_asks_for_what_is_watched() {
    let cell = Cell::new().await;
    let grants = json!([{ "verb": "read", "collections": ["projects"] }]);
    cell.made("roles", "outside", json!({ "grants": grants }))
        .await;
    cell.binds("roles/outside", VIEWER).await;
    let (status, said) = cell.ask(VIEWER, "GET", "projects/p1", Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{said}");
    for asked in ["", "?watch=true"] {
        let path = format!("projects/p1/instances{asked}");
        let (status, said) = cell.ask(VIEWER, "GET", &path, Value::Null).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {said}");
    }
}

/// This file knows every collection there is, so a new one is looked at here.
#[tokio::test]
async fn every_collection_has_a_place() {
    let either = ["images", "networks", "operations", "subnets"];
    let mut known: Vec<&str> = [&OF_THE_CELL[..], &OF_A_PROJECT[..], &either[..]].concat();
    let mut served = COLLECTIONS.to_vec();
    known.sort_unstable();
    served.sort_unstable();
    assert_eq!(known, served);
}
