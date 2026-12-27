//! Taking away an object nobody can read.
//!
//! What such an object may name is kept. Between two of them only what is
//! written there counts, so that neither keeps the other for good, and a cell
//! operator can always take one away.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_api::{Api, Code, Identity, StaticTokenVerifier, TokenVerifier};
use velstra_cloud_model::{
    ha::{FENCED_HEARTBEAT_LABEL, OnNodeLoss},
    meta::{Meta, Placement, ResourceName},
    resources::{
        Instance, InstanceSpec, InstanceState, InstanceStatus, Node, NodeSpec, NodeStatus, Resource,
    },
};
use velstra_cloud_store::{Expect, MemoryStore, Store};

const OPERATOR: &str = "ops";
const ADA: &str = "ada";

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
    /// A cell with one project, which is Ada's.
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec![OPERATOR.to_string(), "dev".to_string()]);
        let project = json!({"id": "p1", "spec": {
            "quota": {}, "bindings": [{"role": "admin", "members": [ADA]}],
        }});
        api.create("", "projects", &project, &who(OPERATOR))
            .await
            .unwrap();
        Self { api, store }
    }

    async fn put(&self, object: &str, bytes: &[u8]) {
        let kind = name(object).collection().to_string();
        let key = format!("/cell-1/{kind}/{object}");
        self.store
            .put(&key, bytes.to_vec(), Expect::Any)
            .await
            .unwrap();
    }

    /// An object this build cannot read: it says no more of itself than `spec`.
    async fn unreadable(&self, object: &str, spec: Value) {
        let document = json!({ "meta": { "name": object }, "spec": spec });
        self.put(object, document.to_string().as_bytes()).await;
    }

    async fn delete(&self, object: &str, subject: &str) -> Result<(), String> {
        let asked = self.api.delete(&name(object), None, &who(subject)).await;
        asked.map(|_| ()).map_err(|why| why.to_string())
    }
}

#[tokio::test]
async fn two_objects_nobody_can_read_do_not_keep_each_other() {
    // Neither says a word about the other: a field with nothing in it is not
    // written down, and that is all that is missing here.
    for (one, other) in [
        ("folders/a", "folders/b"),
        ("projects/p1/volumes/v", "projects/p1/backups/b"),
    ] {
        for (first, second) in [(one, other), (other, one)] {
            let cell = Cell::new().await;
            cell.unreadable(one, json!({})).await;
            cell.unreadable(other, json!({})).await;
            cell.delete(first, OPERATOR).await.unwrap();
            cell.delete(second, OPERATOR).await.unwrap();
            // Nor when nothing at all can be made out of them.
            cell.put(one, b"not json").await;
            cell.put(other, b"not json").await;
            cell.delete(first, OPERATOR).await.unwrap();
        }
    }
}

#[tokio::test]
async fn what_an_unreadable_object_does_say_counts_beside_another_one() {
    let cell = Cell::new().await;
    let (volume, backup) = ("projects/p1/volumes/v", "projects/p1/backups/b");
    cell.unreadable(volume, json!({})).await;
    for says in [json!(volume), json!(7)] {
        cell.unreadable(backup, json!({ "volume": says })).await;
        let why = cell.delete(volume, ADA).await.unwrap_err();
        assert!(why.contains(backup), "{why}");
        // And who can do something about it.
        assert!(why.contains("operator"), "{why}");
    }
    cell.delete(backup, ADA).await.unwrap();
    cell.delete(volume, ADA).await.unwrap();
}

/// A window nobody can read keeps no other machine out of maintenance, and its own
/// only while it may be open there.
#[tokio::test]
async fn a_window_is_declared_beside_one_nobody_can_read() {
    let cell = Cell::new().await;
    let now = velstra_cloud_model::meta::Timestamp::now().0;
    let declare = async |id: &str, node: &str, starts_at: u64| {
        let spec = json!({"node": node, "starts_at": starts_at, "minutes": 60});
        let body = json!({"id": id, "spec": spec});
        let asked = cell
            .api
            .create("", "maintenance-windows", &body, &who(OPERATOR))
            .await;
        asked.map(|_| ()).map_err(|why| (why.code, why.to_string()))
    };
    let lost = "maintenance-windows/lost";
    for says in [
        json!({"node": 7}),
        json!({"node": "node-a", "minutes": "x"}),
    ] {
        cell.unreadable(lost, says).await;
        let id = format!("b{}", cell.store.list("/").await.unwrap().len());
        declare(&id, &id, now).await.expect("another machine");
    }
    let (code, why) = declare("a", "node-a", now).await.unwrap_err();
    assert_eq!(code, Code::FailedPrecondition);
    assert!(why.contains(lost), "{why}");
}

/// One that can be read is kept as before: it is the unreadable one that has to
/// go first, and it can.
#[tokio::test]
async fn a_readable_object_is_kept_for_an_unreadable_one() {
    let cell = Cell::new().await;
    let folder = json!({"id": "a", "spec": {}});
    let ops = who(OPERATOR);
    cell.api.create("", "folders", &folder, &ops).await.unwrap();
    cell.unreadable("folders/b", json!({})).await;
    let why = cell.delete("folders/a", OPERATOR).await.unwrap_err();
    assert!(why.contains("folders/b"), "{why}");
    let forced = cell.api.force_delete(&name("folders/a"), &ops).await;
    assert_eq!(forced.err().unwrap().code, Code::FailedPrecondition);
    cell.delete("folders/b", OPERATOR).await.unwrap();
    cell.delete("folders/a", OPERATOR).await.unwrap();
}

#[tokio::test]
async fn an_operator_and_nobody_else_can_force_an_unreadable_object_away() {
    let cell = Cell::new().await;
    let (volume, backup) = ("projects/p1/volumes/v", "projects/p1/backups/b");
    cell.unreadable(volume, json!({ "source_backup": 7 })).await;
    cell.unreadable(backup, json!({ "volume": 7 })).await;
    for held in [volume, backup] {
        assert!(cell.delete(held, OPERATOR).await.is_err());
    }
    let refused = cell.api.force_delete(&name(volume), &who(ADA)).await;
    assert_eq!(refused.err().unwrap().code, Code::PermissionDenied);

    let gone = cell.api.force_delete(&name(volume), &who(OPERATOR)).await;
    // The answer says what was not asked any further.
    assert_eq!(gone.unwrap().resource["passed_over"], json!([backup]));
    let left = cell.store.list("/cell-1/volumes/").await.unwrap();
    assert!(left.is_empty());
    cell.delete(backup, OPERATOR).await.unwrap();

    // It is written down who did it, to what, that it was forced, and past what.
    let filter = velstra_cloud_api::Filter::none();
    let audit = cell
        .api
        .list_for("", "audit", &filter, &who(OPERATOR))
        .await
        .unwrap();
    let forced: Vec<_> = audit
        .items
        .iter()
        .filter(|line| line["spec"]["verb"] == "force-delete")
        .collect();
    assert_eq!(forced.len(), 1, "{:?}", audit.items);
    assert_eq!(forced[0]["spec"]["target"], volume);
    assert_eq!(forced[0]["spec"]["subject"], OPERATOR);
    let said = forced[0]["spec"]["detail"].as_str().unwrap();
    assert!(said.contains(backup), "{said}");
}

/// Everybody may read an image of the cell, and with it the audit lines about it.
#[tokio::test]
async fn the_audit_line_of_a_forced_delete_counts_what_is_not_of_the_project() {
    let cell = Cell::new().await;
    let image = "images/x";
    let elsewhere = "projects/p2/instances/y";
    cell.unreadable(image, json!({ "project": 7 })).await;
    cell.unreadable(elsewhere, json!({ "image": 7, "ports": 7 }))
        .await;

    let gone = cell.api.force_delete(&name(image), &who(OPERATOR)).await;
    let told = gone.unwrap().resource["passed_over"].to_string();
    assert!(told.contains(elsewhere), "{told}");

    let filter = velstra_cloud_api::Filter::none();
    let audit = cell
        .api
        .list_for("", "audit", &filter, &who(ADA))
        .await
        .unwrap();
    let line = audit
        .items
        .iter()
        .find(|line| line["spec"]["verb"] == "force-delete")
        .expect("Ada may read the image, so the line about it as well");
    let said = line["spec"]["detail"].as_str().unwrap();
    assert!(!said.contains("projects/"), "{said}");
    assert!(said.contains("Outside its project, 1 "), "{said}");
}

/// Force is for what cannot be told. An object that can be read and names it is
/// a fact, and something can be done about it.
#[tokio::test]
async fn force_does_not_take_an_object_from_under_one_that_names_it() {
    let cell = Cell::new().await;
    let ops = who(OPERATOR);
    cell.unreadable("folders/top", json!({ "parent": 7 })).await;
    let made = json!({"id": "below", "spec": {}});
    cell.api.create("", "folders", &made, &ops).await.unwrap();
    let key = "/cell-1/folders/folders/below";
    let entry = cell.store.get(key).await.unwrap().unwrap();
    let mut document: Value = serde_json::from_slice(&entry.value).unwrap();
    document["spec"]["parent"] = json!("folders/top");
    cell.put("folders/below", document.to_string().as_bytes())
        .await;

    let refused = cell.api.force_delete(&name("folders/top"), &ops).await;
    let why = refused.err().unwrap().to_string();
    assert!(why.contains("folders/below"), "{why}");
    // So nobody is sent to it either, whatever else may name the folder.
    cell.unreadable("folders/other", json!({ "parent": 7 }))
        .await;
    let why = cell.delete("folders/top", OPERATOR).await.unwrap_err();
    assert!(why.contains("folders/other"), "{why}");
    assert!(!why.contains("force"), "{why}");
}

#[tokio::test]
async fn an_object_that_is_not_there_is_not_there_to_force_either() {
    let cell = Cell::new().await;
    let asked = cell
        .api
        .force_delete(&name("folders/none"), &who(OPERATOR))
        .await;
    assert_eq!(asked.err().unwrap().code, Code::NotFound);
}

#[tokio::test]
async fn force_is_a_parameter_of_the_delete() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;
    let cell = Cell::new().await;
    let backup = "projects/p1/backups/b";
    cell.unreadable("projects/p1/volumes/v", json!({ "source_backup": 7 }))
        .await;
    cell.unreadable(backup, json!({ "volume": 7 })).await;
    let app = velstra_cloud_api::server(cell.api.clone());
    let send = async |query: &str, revision: Option<&str>| {
        let mut request =
            Request::delete(format!("/api/v1/{backup}{query}")).header("authorization", "Bearer t");
        if let Some(revision) = revision {
            request = request.header("if-match", revision);
        }
        let request = request.body(Body::empty()).unwrap();
        app.clone().oneshot(request).await.unwrap()
    };
    for query in ["", "?force=false", "?force=yes"] {
        assert_eq!(send(query, None).await.status(), 400, "{query}");
    }
    // One that cannot be read has no revision anybody could have seen.
    let matched = send("?force=true", Some("\"3\"")).await;
    assert_eq!(matched.status(), 400);
    let gone = send("?force=true", None).await;
    assert_eq!(gone.status(), 202);
    let body = axum::body::to_bytes(gone.into_body(), 4096).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["passedOver"], json!(["projects/p1/volumes/v"]));
}

/// A guest that runs on `node-a` and is to be recovered from there.
async fn guest(cell: &Cell, object: &str) {
    let meta = Meta::new(name(object), Placement::new("eu-central", "cell-1"));
    let on = Some("node-a".to_string());
    let guest: Instance = Resource::new(
        meta,
        InstanceSpec {
            node: on.clone(),
            on_node_loss: OnNodeLoss::Restart,
            ..Default::default()
        },
        InstanceStatus {
            state: InstanceState::Running,
            node: on,
            ..Default::default()
        },
    );
    cell.put(object, &serde_json::to_vec(&guest).unwrap()).await;
}

/// It keeps its guest where it is. If it does not say which one that is, it keeps
/// those of its project, and no other project notices.
#[tokio::test]
async fn a_migration_nobody_can_read_holds_only_what_it_may_be_of() {
    let cell = Cell::new().await;
    let guests = ["projects/p1/instances/a", "projects/p1/instances/b"];
    let other = "projects/p2/instances/c";
    for object in guests.into_iter().chain([other]) {
        guest(&cell, object).await;
    }
    let lost = "projects/p1/migrations/lost";
    for (says, held) in [
        (json!({"instance": guests[0]}), &guests[..1]),
        (json!({}), &guests[..]),
    ] {
        cell.unreadable(lost, says).await;
        for object in guests.into_iter().chain([other]) {
            let spec = json!({"instance": object, "to_node": "node-b"});
            let project = &object[..11];
            let asked = json!({"id": "m", "spec": spec});
            let ops = who(OPERATOR);
            let answer = cell.api.create(project, "migrations", &asked, &ops).await;
            // There are no nodes here, so one that is not held fails for that.
            let why = answer.err().unwrap().to_string();
            assert_eq!(
                why.contains(lost),
                held.contains(&object),
                "{object}: {why}"
            );
            assert_eq!(why.contains("node-a"), !held.contains(&object), "{why}");
        }
    }
}

/// A migration names machines, so only who may read it is told which one it is.
#[tokio::test]
async fn a_tenant_is_not_told_which_migration_keeps_a_guest_from_recovery() {
    let cell = Cell::new().await;
    let lost = "projects/p2/migrations/lost";
    let of_ada = "projects/p1/instances/a";
    guest(&cell, of_ada).await;
    let meta = Meta::new(name("nodes/node-a"), Placement::new("eu-central", "cell-1"));
    let mut node: Node = Resource::new(
        meta,
        NodeSpec {
            fence_after_s: 60,
            ..Default::default()
        },
        NodeStatus::default(),
    );
    node.status.last_heartbeat.0 = 1_000;
    let label = FENCED_HEARTBEAT_LABEL.to_string();
    node.meta.labels.insert(label, "1000".to_string());
    let bytes = serde_json::to_vec(&node).unwrap();
    cell.put("nodes/node-a", &bytes).await;
    cell.unreadable(lost, json!({"instance": of_ada, "to_node": "node-b"}))
        .await;

    for (subject, is_told) in [(OPERATOR, true), (ADA, false)] {
        let answer = cell
            .api
            .explain_recovery(&name(of_ada), &who(subject))
            .await
            .unwrap();
        assert_eq!(answer["why"], "MigrationUnreadable", "{answer}");
        let detail = answer["detail"].as_str().unwrap();
        assert_eq!(detail.contains(lost), is_told, "{subject}: {detail}");
    }
}
