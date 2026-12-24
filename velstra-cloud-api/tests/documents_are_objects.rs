//! A document names its fields. Wherever a type has fields, what a client sends
//! there is an object with their names, on a create as on a change, at the top
//! as inside a list.
//!
//! Every rule about who may set what asks for a field by its name. So a place
//! that has fields and was sent something else is refused before any of them.

use std::sync::{
    Arc,
    atomic::{AtomicIsize, Ordering},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower::ServiceExt;
use velstra_cloud_api::{Api, Identity, StaticTokenVerifier, error::Code};
use velstra_cloud_model::meta::Revision;
use velstra_cloud_store::{Admission, Entry, Event, Expect, MemoryStore, Page, Result, Store};

const OPERATOR: &str = "ops";
const TENANT: &str = "ada";
/// May run what is there, and decides nothing about it.
const RUNNER: &str = "rob";

struct Cell {
    rest: Router,
}

impl Cell {
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let who = [OPERATOR, TENANT, RUNNER].map(|w| (w.to_string(), Identity::new(w)));
        let api = Api::new(
            store,
            "eu-central",
            "cell-1",
            Arc::new(StaticTokenVerifier::new(who)),
        )
        .with_cell_admins(vec![OPERATOR.to_string()]);
        let cell = Self {
            rest: velstra_cloud_api::rest::router(api),
        };
        cell.made(
            "projects",
            "p1",
            json!({
                "quota": { "vcpus": 4 },
                "bindings": [
                    { "role": "admin", "members": [TENANT] },
                    { "role": "operator", "members": [RUNNER] },
                ],
            }),
        )
        .await;
        let there = "projects/p1";
        cell.made(
            &format!("{there}/networks"),
            "net",
            json!({ "vni": 5001, "mtu": 1500 }),
        )
        .await;
        cell.made(
            &format!("{there}/security-groups"),
            "web",
            json!({ "rules": [] }),
        )
        .await;
        let light = json!({ "verb": "operate", "collections": ["instances"] });
        cell.made("roles", "ops-light", json!({ "grants": [light] }))
            .await;
        cell
    }

    async fn ask(&self, who: &str, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {who}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.rest.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, body)
    }

    async fn made(&self, collection: &str, id: &str, spec: Value) {
        let body = json!({ "id": id, "spec": spec });
        let (status, answer) = self.ask(OPERATOR, "POST", collection, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{collection}/{id}: {answer}");
    }

    async fn read(&self, path: &str) -> Value {
        let (status, body) = self.ask(OPERATOR, "GET", path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    /// The change is refused for its shape, at `field`, and nothing changed.
    async fn keeps(&self, who: &str, path: &str, spec: Value, field: &str) -> Option<String> {
        let before = self.read(path).await;
        let body = json!({ "spec": spec });
        let (status, answer) = self.ask(who, "PATCH", path, body.clone()).await;
        let after = self.read(path).await;
        let said = answer["error"]["field"].as_str().unwrap_or_default();
        let refused = status == StatusCode::BAD_REQUEST && said == field;
        if refused && before["spec"] == after["spec"] {
            return None;
        }
        Some(format!("PATCH {path} {body} by {who}: {status} {answer}"))
    }

    /// The same for something that is not there yet, and is not afterwards.
    async fn makes_none(
        &self,
        who: &str,
        collection: &str,
        spec: Value,
        field: &str,
    ) -> Option<String> {
        let body = json!({ "id": "fresh", "spec": spec });
        let (status, answer) = self.ask(who, "POST", collection, body.clone()).await;
        let (there, _) = self
            .ask(OPERATOR, "GET", &format!("{collection}/fresh"), Value::Null)
            .await;
        let said = answer["error"]["field"].as_str().unwrap_or_default();
        let refused = status == StatusCode::BAD_REQUEST && said == field;
        if refused && there == StatusCode::NOT_FOUND {
            return None;
        }
        Some(format!(
            "POST {collection} {body} by {who}: {status} {answer}"
        ))
    }
}

fn none(wrong: Vec<Option<String>>) {
    let wrong: Vec<String> = wrong.into_iter().flatten().collect();
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// A whole project, by position: name, parent, quota, policy, bindings.
fn project(admin: &str) -> Value {
    json!([
        "mine", "", { "vcpus": 400 }, { "device_passthrough": true },
        [{ "role": "admin", "members": [admin] }]
    ])
}

#[tokio::test]
async fn a_spec_is_an_object() {
    let cell = Cell::new().await;
    let p = "projects/p1";
    let mut wrong = vec![
        cell.keeps(TENANT, p, project(TENANT), "spec").await,
        cell.keeps(RUNNER, p, project(RUNNER), "spec").await,
        cell.keeps(
            TENANT,
            "projects/p1/networks/net",
            json!([1, 1500, true, "br0"]),
            "spec",
        )
        .await,
        cell.makes_none(OPERATOR, "projects", project(TENANT), "spec")
            .await,
        cell.makes_none(
            TENANT,
            "projects/p1/networks",
            json!([1, 1500, true, "br0"]),
            "spec",
        )
        .await,
        cell.makes_none(TENANT, "projects/p1/instances", json!([2, 2048]), "spec")
            .await,
    ];
    for other in [json!([]), json!("x"), json!(7), json!(true), Value::Null] {
        wrong.push(cell.keeps(TENANT, p, other.clone(), "spec").await);
        wrong.push(cell.makes_none(OPERATOR, "projects", other, "spec").await);
    }
    none(wrong);
}

#[tokio::test]
async fn so_is_every_part_of_it_that_has_fields() {
    let cell = Cell::new().await;
    let p = "projects/p1";
    let sg = "projects/p1/security-groups";
    let rule = json!(["ingress", "tcp", { "from": 22, "to": 22 }, { "cidr": "0.0.0.0/0" }]);
    let ports = json!({
        "direction": "ingress", "protocol": "tcp", "ports": [22, 22],
        "remote": { "cidr": "0.0.0.0/0" },
    });
    let binding = json!([["admin", [RUNNER]]]);
    let grant = json!([["write", ["instances"]]]);
    let disk = json!([["nodes/n1", "/dev/sdb", true]]);
    none(vec![
        cell.keeps(OPERATOR, p, json!({ "quota": [9, 9] }), "spec.quota")
            .await,
        cell.keeps(OPERATOR, p, json!({ "quota": [] }), "spec.quota")
            .await,
        cell.keeps(
            OPERATOR,
            p,
            json!({ "policy": [[], true, true, true] }),
            "spec.policy",
        )
        .await,
        cell.keeps(
            TENANT,
            p,
            json!({ "bindings": binding }),
            "spec.bindings[0]",
        )
        .await,
        cell.makes_none(
            OPERATOR,
            "projects",
            json!({ "bindings": binding }),
            "spec.bindings[0]",
        )
        .await,
        cell.keeps(
            TENANT,
            &format!("{sg}/web"),
            json!({ "rules": [rule] }),
            "spec.rules[0]",
        )
        .await,
        cell.makes_none(TENANT, sg, json!({ "rules": [rule] }), "spec.rules[0]")
            .await,
        cell.makes_none(
            TENANT,
            sg,
            json!({ "rules": [ports] }),
            "spec.rules[0].ports",
        )
        .await,
        cell.keeps(
            OPERATOR,
            "roles/ops-light",
            json!({ "grants": grant }),
            "spec.grants[0]",
        )
        .await,
        cell.makes_none(
            OPERATOR,
            "roles",
            json!({ "grants": grant }),
            "spec.grants[0]",
        )
        .await,
        cell.makes_none(
            OPERATOR,
            "ceph-clusters",
            json!({ "publicNetwork": "10.0.0.0/24", "osds": disk }),
            "spec.osds[0]",
        )
        .await,
        cell.makes_none(
            TENANT,
            "projects/p1/load-balancers",
            json!({ "network": "projects/p1/networks/net", "listeners": [["Tcp", 80, 80]] }),
            "spec.listeners[0]",
        )
        .await,
    ]);
}

/// A word is a word: serde reads `{"stopped": null}` as the word `stopped`, and
/// a rule that asks for the word does not find it there.
#[tokio::test]
async fn a_word_is_not_an_object_around_it() {
    let cell = Cell::new().await;
    let sg = "projects/p1/security-groups";
    let rule = json!({
        "direction": { "ingress": null }, "protocol": "tcp", "remote": { "cidr": "0.0.0.0/0" },
    });
    none(vec![
        cell.makes_none(
            TENANT,
            sg,
            json!({ "rules": [rule] }),
            "spec.rules[0].direction",
        )
        .await,
        cell.makes_none(
            OPERATOR,
            "roles",
            json!({ "grants": [{ "verb": { "administer": null }, "collections": ["volumes"] }] }),
            "spec.grants[0].verb",
        )
        .await,
        cell.makes_none(
            TENANT,
            "projects/p1/instances",
            json!({ "vcpus": 1, "desiredState": { "Stopped": null } }),
            "spec.desiredState",
        )
        .await,
    ]);
}

#[tokio::test]
async fn meta_and_labels_are_objects_too() {
    let cell = Cell::new().await;
    let mut wrong = Vec::new();
    for other in [json!([]), json!("x"), json!(["a"]), Value::Null] {
        let whole = json!({ "id": "fresh", "spec": {}, "meta": other });
        let labels = json!({ "id": "fresh", "spec": {}, "meta": { "labels": other } });
        for (body, field) in [(whole, "meta"), (labels, "meta.labels")] {
            for (method, path) in [("POST", "projects"), ("PATCH", "projects/p1")] {
                let (status, answer) = cell.ask(OPERATOR, method, path, body.clone()).await;
                if status != StatusCode::BAD_REQUEST || answer["error"]["field"] != field {
                    wrong.push(format!("{method} {body}: {status} {answer}"));
                }
            }
        }
    }
    assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
}

/// One field, one spelling, by the time a rule asks for it.
#[tokio::test]
async fn another_spelling_of_a_field_is_the_same_field() {
    let cell = Cell::new().await;
    let twice = r#"{"id":"fresh","spec":{"vni":7,"mtu":1500,"hostBridge":"","hostBridge":"br0"}}"#;
    let both = r#"{"id":"fresh","spec":{"vni":7,"mtu":1500,"hostBridge":"","host_bridge":"br0"}}"#;
    let snake = r#"{"id":"fresh","spec":{"vni":7,"mtu":1500,"host_bridge":"br0"}}"#;
    for text in [twice, both, snake] {
        let request = Request::builder()
            .method("POST")
            .uri("/api/v1/projects/p1/networks")
            .header(header::AUTHORIZATION, format!("Bearer {TENANT}"))
            .body(Body::from(text))
            .unwrap();
        let answer = cell.rest.clone().oneshot(request).await.unwrap();
        assert_eq!(answer.status(), StatusCode::FORBIDDEN, "{text}");
    }
}

/// What a console or a tool sends back after reading is accepted as it is.
#[tokio::test]
async fn a_document_that_was_read_can_be_sent_back() {
    let cell = Cell::new().await;
    for path in [
        "projects/p1/networks/net",
        "projects/p1/security-groups/web",
        "roles/ops-light",
    ] {
        let spec = cell.read(path).await["spec"].clone();
        let (status, answer) = cell
            .ask(OPERATOR, "PATCH", path, json!({ "spec": spec }))
            .await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
    }
}

/// A store in which something is made just after it was asked for.
struct Late {
    inner: MemoryStore,
    /// How often `LATE` is still not there.
    unseen: AtomicIsize,
}

const LATE: &str = "projects/p1/security-groups/web";

#[async_trait]
impl Store for Late {
    async fn get(&self, key: &str) -> Result<Option<Entry>> {
        if key.ends_with(LATE) && self.unseen.fetch_sub(1, Ordering::SeqCst) > 0 {
            return Ok(None);
        }
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        self.inner.list(prefix).await
    }
    async fn list_at(&self, prefix: &str) -> Result<(Vec<Entry>, Revision)> {
        self.inner.list_at(prefix).await
    }
    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Result<Page> {
        self.inner.list_page(prefix, after, limit).await
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Result<Revision> {
        self.inner.put(key, value, expect).await
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Result<Revision> {
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Result<Revision> {
        self.inner.delete(key, expect).await
    }
    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        self.inner.watch(prefix, from)
    }
    async fn revision(&self) -> Result<Revision> {
        self.inner.revision().await
    }
}

/// What is judged is the document that is written, whatever was there when the
/// request came in.
#[tokio::test]
async fn an_object_made_meanwhile_is_changed_by_the_same_rule() {
    let store = Arc::new(Late {
        inner: MemoryStore::new(),
        unseen: AtomicIsize::new(0),
    });
    let who = Identity::new(OPERATOR);
    let known = [(OPERATOR.to_string(), who.clone())];
    let verifier = Arc::new(StaticTokenVerifier::new(known));
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
        .with_cell_admins(vec![OPERATOR.to_string()]);
    let project = json!({ "id": "p1", "spec": {} });
    api.create("", "projects", &project, &who).await.unwrap();
    let group = json!({ "id": "web", "spec": { "rules": [] } });
    api.create("projects/p1", "security-groups", &group, &who)
        .await
        .unwrap();

    let name = LATE.parse().unwrap();
    let rule = json!(["ingress", "tcp", { "from": 443, "to": 443 }, { "cidr": "0.0.0.0/0" }]);
    let change = json!({ "spec": { "rules": [rule] } });
    // Not there for the first question, for the first two, and so on.
    for unseen in 0..4 {
        store.unseen.store(unseen, Ordering::SeqCst);
        let answer = api.patch(&name, &change, None, &who).await;
        let refused = answer.err().map(|e| (e.code, e.message));
        let code = refused.as_ref().map(|(code, _)| *code);
        assert!(
            matches!(code, Some(Code::InvalidArgument | Code::NotFound)),
            "unseen {unseen} times: {refused:?}"
        );
    }
}
