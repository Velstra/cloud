//! The contract, tested as a client sees it.
//!
//! Every test here is a promise from `docs/rest-contract.md` that a console is
//! being written against right now, without talking to this crate. If one of
//! them fails, somebody else's screen is wrong.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use futures::StreamExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use velstra_cloud_api::{Api, StaticTokenVerifier, TokenVerifier};
use velstra_cloud_model::{
    access::Writer,
    meta::{Condition, Meta, Placement, ResourceName},
    resources::{Capacity, NodeSpec, NodeStatus, PortSpec, PortStatus, Resource},
};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

#[tokio::test]
async fn an_image_source_edit_cannot_downgrade_its_checksum_transport() {
    let h = Harness::new();
    let created = h
        .post(
            "image-sources",
            json!({ "id": "test-source", "spec": {
                "family": "test-family",
                "url": "http://example.invalid/test.qcow2",
                "checksums": "https://example.invalid/SHA256SUMS"
            } }),
        )
        .await;
    assert_eq!(created.status, StatusCode::ACCEPTED);

    let refused = h
        .patch(
            "image-sources/test-source",
            json!({ "spec": { "checksums": "http://example.invalid/SHA256SUMS" } }),
        )
        .await;
    assert_eq!(refused.error_code(), "INVALID_ARGUMENT");
    assert_eq!(refused.field(), "spec.checksums");
    let unchanged = h.get("image-sources/test-source").await;
    assert_eq!(
        unchanged.body["spec"]["checksums"],
        "https://example.invalid/SHA256SUMS"
    );

    let paused = h
        .patch(
            "image-sources/test-source",
            json!({ "spec": { "paused": true } }),
        )
        .await;
    assert_eq!(paused.status, StatusCode::OK);
}

#[tokio::test]
async fn a_bgp_peer_cannot_wait_forever_on_a_node_that_is_not_a_gateway() {
    let h = Harness::new();
    let node = h
        .post(
            "nodes",
            json!({ "id": "cp01", "spec": { "gateway": false } }),
        )
        .await;
    assert_eq!(node.status, StatusCode::ACCEPTED);
    let peer = json!({ "id": "upstream", "spec": {
        "node": "cp01", "peer": "10.0.0.1", "localAs": 65010, "peerAs": 65020
    } });
    let refused = h.post("bgp-peers", peer.clone()).await;
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert_eq!(refused.field(), "spec.node");
    let enabled = h
        .patch("nodes/cp01", json!({ "spec": { "gateway": true } }))
        .await;
    assert_eq!(enabled.status, StatusCode::OK);
    let accepted = h.post("bgp-peers", peer).await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED);
    let other = h
        .post(
            "nodes",
            json!({ "id": "cp02", "spec": { "gateway": false } }),
        )
        .await;
    assert_eq!(other.status, StatusCode::ACCEPTED);
    let refused = h
        .patch("bgp-peers/upstream", json!({ "spec": { "node": "cp02" } }))
        .await;
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert_eq!(refused.field(), "spec.node");
}

const TOKEN: &str = "development-token";

struct Harness {
    router: Router,
    store: Arc<dyn Store>,
    /// The same `Api` the router serves, for the few tests that drive something
    /// no request reaches — a sweep, which takes the time to sweep against so
    /// the decision is a function of the objects and the clock rather than of
    /// waiting.
    api: Api,
}

struct Answer {
    status: StatusCode,
    body: Value,
    etag: Option<String>,
    revision_header: Option<String>,
    headers: Vec<(String, String)>,
}

/// An answer that is not JSON: the console, and the files it asks for.
struct Raw {
    status: StatusCode,
    headers: Vec<(String, String)>,
    bytes: Vec<u8>,
}

impl Raw {
    fn header(&self, name: &str) -> String {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    }

    fn content_type(&self) -> String {
        self.header("content-type")
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

impl Answer {
    fn error_code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }

    fn field(&self) -> &str {
        self.body["error"]["field"].as_str().unwrap_or("")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

impl Harness {
    /// The same cell, with a cap on how fast one caller may write. Off in every
    /// other test here: a limiter is about one tenant taking the write path
    /// from another, and these tests have one caller.
    fn with_write_rate(rate: velstra_cloud_model::limit::Rate) -> Self {
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single(TOKEN));
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec!["dev".into()])
            .with_write_rate(rate);
        Self {
            router: velstra_cloud_api::server(api.clone()),
            store,
            api,
        }
    }

    /// The same cell, having shipped a built console in `dir`.
    ///
    /// Named here rather than read from the environment inside the handler, so
    /// two tests in one process cannot disagree about which console this is.
    /// A cell that knows where it can be reached, so registrations answer
    /// with a join token.
    fn with_join(urls: Vec<String>, cert_pem: &str) -> Self {
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single(TOKEN));
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec!["dev".into()])
            .with_join_facts(urls, cert_pem.to_string());
        Self {
            router: velstra_cloud_api::server(api.clone()),
            store,
            api,
        }
    }

    fn with_console(dir: &std::path::Path) -> Self {
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single(TOKEN));
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec!["dev".into()])
            .with_console_dir(dir);
        Self {
            router: velstra_cloud_api::server(api.clone()),
            store,
            api,
        }
    }

    /// A request at an absolute path, answered as bytes.
    ///
    /// The console is not under `/api/v1` and does not answer JSON, so neither
    /// `send` nor `Answer` fits: a page, a bundle and a stylesheet have to be
    /// read as what they are.
    async fn raw(&self, method: &str, path: &str) -> Raw {
        self.raw_with(method, path, true).await
    }

    /// The same with no `Authorization` header, which is every request a
    /// browser makes before anybody has signed in.
    async fn anonymous(&self, method: &str, path: &str) -> Raw {
        self.raw_with(method, path, false).await
    }

    async fn raw_with(&self, method: &str, path: &str, token: bool) -> Raw {
        let mut request = Request::builder().method(method).uri(path);
        if token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
        }
        let response = self
            .router
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let bytes = axum::body::to_bytes(response.into_body(), 8 << 20)
            .await
            .unwrap();
        Raw {
            status,
            headers,
            bytes: bytes.to_vec(),
        }
    }

    fn new() -> Self {
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single(TOKEN));
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        // The harness acts as a cell operator: it registers nodes and creates
        // projects, which are the cell's and not any tenant's. Authorisation is
        // exercised on purpose in `tests/authz.rs` rather than incidentally
        // here.
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec!["dev".into()]);
        Self {
            // The whole server, gRPC routes and all: the REST paths have to
            // keep working next to their twins rather than only in isolation.
            router: velstra_cloud_api::server(api.clone()),
            store,
            api,
        }
    }

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Answer {
        let mut request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
            None => request.body(Body::empty()).unwrap(),
        };
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let etag = header_of(&response, header::ETAG.as_str());
        let revision_header = header_of(&response, velstra_cloud_api::rest::REVISION_HEADER);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        Answer {
            status,
            body,
            etag,
            revision_header,
            headers,
        }
    }

    /// The same request with **no** `Authorization` header — which is the only
    /// kind of request a browser can make when it opens a WebSocket.
    async fn send_bare(&self, path: &str) -> Answer {
        let request = Request::builder()
            .method("GET")
            .uri(format!("/api/v1/{path}"))
            .body(Body::empty())
            .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        Answer {
            status,
            body,
            etag: None,
            revision_header: None,
            headers: Vec::new(),
        }
    }

    async fn get(&self, path: &str) -> Answer {
        self.send("GET", path, None, &[]).await
    }

    /// A GET with a query string, spelled as pairs so a test does not have to
    /// escape one.
    async fn get_query(&self, path: &str, query: &[(&str, &str)]) -> Answer {
        let query: Vec<String> = query
            .iter()
            .map(|(k, v)| format!("{k}={}", v.replace(' ', "%20")))
            .collect();
        self.send("GET", &format!("{path}?{}", query.join("&")), None, &[])
            .await
    }

    async fn post(&self, path: &str, body: Value) -> Answer {
        self.send("POST", path, Some(body), &[]).await
    }

    async fn patch(&self, path: &str, body: Value) -> Answer {
        self.send("PATCH", path, Some(body), &[]).await
    }

    /// Create an instance and hand back its name.
    async fn instance(&self, project: &str, id: &str, spec: Value) -> String {
        let created = self
            .post(
                &format!("projects/{project}/instances"),
                json!({ "id": id, "spec": spec }),
            )
            .await;
        assert_eq!(created.status, StatusCode::ACCEPTED, "{:?}", created.body);
        created.body["target"].as_str().unwrap().to_string()
    }

    /// Somewhere to put a volume.
    ///
    /// A cell with no pools cannot hold one, and the API says so now rather
    /// than accepting a volume nothing will ever provision — so a test that
    /// makes a volume has to say where it goes. Written straight to the store
    /// because a pool is the cell's and these tests are about what a tenant
    /// does inside a project.
    async fn pool(&self, id: &str) {
        let pool = velstra_cloud_model::resources::Resource::new(
            velstra_cloud_model::meta::Meta::new(
                format!("pools/{id}").parse().unwrap(),
                velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
            ),
            // Said out loud, because `accepting` is a bare bool and its default
            // is the drained one. A fixture that took the default was a pool
            // being drained, and every volume in these tests went into it — the
            // flag meant nothing until a volume was refused into a pool that is
            // not taking work, and then the fixture was the first thing to say
            // so.
            velstra_cloud_model::resources::PoolSpec {
                scope: Default::default(),
                backend: Default::default(),
                backend_target: String::new(),
                thin_pool: String::new(),
                accepting: true,
                ..Default::default()
            },
            Default::default(),
        );
        let _ = self
            .pools()
            .create(
                &pool,
                &velstra_cloud_model::access::Writer::controller("test"),
            )
            .await;
    }

    /// A disk that really is there, to attach something to.
    ///
    /// An attachment names two objects and both have to exist, so a fixture
    /// that only wanted to watch the node being copied cannot go on naming a
    /// volume nothing backs. It used to be accepted.
    async fn disk(&self, project: &str, id: &str) -> String {
        self.pool("local").await;
        let made = self
            .post(
                &format!("projects/{project}/volumes"),
                json!({ "id": id, "spec": { "sizeGib": 1, "pool": "local" } }),
            )
            .await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
        format!("projects/{project}/volumes/{id}")
    }

    fn nodes(&self) -> TypedStore<NodeSpec, NodeStatus> {
        TypedStore::new(self.store.clone(), "cell-1", "nodes")
    }

    fn pools(
        &self,
    ) -> TypedStore<
        velstra_cloud_model::resources::PoolSpec,
        velstra_cloud_model::resources::PoolStatus,
    > {
        TypedStore::new(self.store.clone(), "cell-1", "pools")
    }

    fn backup_targets(
        &self,
    ) -> TypedStore<
        velstra_cloud_model::backup::BackupTargetSpec,
        velstra_cloud_model::backup::BackupTargetStatus,
    > {
        TypedStore::new(self.store.clone(), "cell-1", "backup-targets")
    }
}

/// Seeding a fixture straight into the store, as a controller would.
fn writer() -> velstra_cloud_model::access::Writer {
    velstra_cloud_model::access::Writer::controller("test")
}

/// The processor every node in these fixtures has.
///
/// One machine, repeated: these tests are about migrations, quotas and the
/// REST surface, and a cell whose nodes differ would make each of them also a
/// test of the CPU rules — which live in the model and are tested there.
fn a_cpu() -> velstra_cloud_model::cpu::NodeCpu {
    let flags: std::collections::BTreeSet<String> = [
        "cx16", "lahf_lm", "popcnt", "sse3", "sse4_1", "sse4_2", "ssse3",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    velstra_cloud_model::cpu::NodeCpu {
        arch: "x86_64".into(),
        vendor: "GenuineIntel".into(),
        presents: "host".into(),
        presented_flags: flags.clone(),
        flags,
        can_mask: true,
        ..Default::default()
    }
}

fn header_of(response: &axum::response::Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

// ---- the halves ----------------------------------------------------------

#[tokio::test]
async fn spec_is_writable_and_status_is_refused_by_name() {
    // Invariant 1, as a client meets it. The field matters as much as the
    // refusal: a client told only "invalid request" will guess, and the guess
    // that gets made is "retry".
    let h = Harness::new();
    let name = h
        .instance("p1", "i1", json!({ "vcpus": 2, "memory_mib": 2048 }))
        .await;

    let ok = h.patch(&name, json!({ "spec": { "vcpus": 4 } })).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(ok.body["spec"]["vcpus"], json!(4));

    let refused = h
        .patch(&name, json!({ "status": { "state": "Running" } }))
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.error_code(), "INVALID_ARGUMENT");
    assert_eq!(
        refused.field(),
        "status",
        "the refusal did not name the field"
    );

    // The same rule at create: a client may not describe a world it has not
    // observed.
    let refused = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i2", "spec": {}, "status": { "state": "Running" } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "status");
}

#[tokio::test]
async fn generation_moves_when_the_spec_changed_and_not_otherwise() {
    // The number every agent compares against `observedGeneration`. Bumping it
    // for a write that changed nothing makes every node in the cell redo its
    // work; not bumping it for a real change makes them all miss it.
    let h = Harness::new();
    let name = h.instance("p1", "i1", json!({ "vcpus": 2 })).await;
    let first = h.get(&name).await;
    assert_eq!(first.body["meta"]["generation"], json!(1));

    let changed = h.patch(&name, json!({ "spec": { "vcpus": 4 } })).await;
    assert_eq!(changed.body["meta"]["generation"], json!(2));

    let identical = h.patch(&name, json!({ "spec": { "vcpus": 4 } })).await;
    assert_eq!(
        identical.status,
        StatusCode::OK,
        "an identical change is not an error"
    );
    assert_eq!(
        identical.body["meta"]["generation"],
        json!(2),
        "a no-op moved the generation"
    );
    assert_eq!(
        identical.body["meta"]["revision"], changed.body["meta"]["revision"],
        "a no-op wrote to the store and woke every watcher in the cell"
    );
}

// ---- optimistic concurrency ----------------------------------------------

#[tokio::test]
async fn if_match_refuses_a_stale_write_and_says_what_the_revision_is_now() {
    let h = Harness::new();
    let name = h.instance("p1", "i1", json!({ "vcpus": 2 })).await;
    let read = h.get(&name).await;
    let stale = read.body["meta"]["revision"].as_str().unwrap().to_string();
    assert_eq!(
        read.etag,
        Some(format!("\"{stale}\"")),
        "the ETag is the revision"
    );

    // Somebody else writes.
    h.patch(&name, json!({ "spec": { "vcpus": 8 } })).await;

    let refused = h
        .send(
            "PATCH",
            &name,
            Some(json!({ "spec": { "vcpus": 4 } })),
            &[("if-match", &stale)],
        )
        .await;
    assert_eq!(refused.status, StatusCode::CONFLICT);
    assert_eq!(refused.error_code(), "ABORTED");
    let current = h.get(&name).await.body["meta"]["revision"].clone();
    assert_eq!(
        refused.body["error"]["revision"], current,
        "the conflict did not say what to re-read from"
    );
    assert_eq!(
        h.get(&name).await.body["spec"]["vcpus"],
        json!(8),
        "the stale write landed"
    );
}

#[tokio::test]
async fn a_write_without_if_match_is_last_writer_wins_because_the_client_said_so() {
    // Omitting the header is a decision, not an oversight: a client that never
    // reads before writing has nothing to be stale about.
    let h = Harness::new();
    let name = h.instance("p1", "i1", json!({ "vcpus": 2 })).await;
    h.patch(&name, json!({ "spec": { "vcpus": 8 } })).await;
    let late = h.patch(&name, json!({ "spec": { "vcpus": 16 } })).await;
    assert_eq!(late.status, StatusCode::OK);
    assert_eq!(late.body["spec"]["vcpus"], json!(16));
}

#[tokio::test]
async fn two_writers_who_both_said_last_writer_wins_both_land() {
    // Neither sent an `If-Match`, so neither asked to be told about the other.
    // An API that answered one of them with a conflict anyway would be handing
    // back a failure for a race it was told not to care about — and the change
    // that lost would be gone.
    let h = Harness::new();
    let name = h.instance("p1", "i1", json!({ "vcpus": 2 })).await;
    let (first, second) = tokio::join!(
        h.patch(&name, json!({ "spec": { "vcpus": 4 } })),
        h.patch(&name, json!({ "spec": { "memoryMib": 8192 } })),
    );
    assert_eq!(first.status, StatusCode::OK, "{:?}", first.body);
    assert_eq!(second.status, StatusCode::OK, "{:?}", second.body);

    let settled = h.get(&name).await;
    assert_eq!(settled.body["spec"]["vcpus"], json!(4));
    assert_eq!(settled.body["spec"]["memoryMib"], json!(8192));
}

// ---- deletion ------------------------------------------------------------

#[tokio::test]
async fn a_delete_stays_visible_until_the_last_finalizer_goes() {
    let h = Harness::new();
    let name = h.instance("p1", "i1", json!({ "vcpus": 2 })).await;

    // A controller takes a hold on the object, the way the node agent does
    // before it has anything to release.
    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut held = instances.get(&name).await.unwrap().unwrap();
    held.meta
        .add_finalizer(velstra_cloud_model::resources::NODE_RELEASE_FINALIZER);
    instances
        .update(
            &held,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    let deleted = h.send("DELETE", &name, None, &[]).await;
    assert_eq!(deleted.status, StatusCode::ACCEPTED);
    assert!(
        !deleted.body["meta"]["deletedAt"].is_null(),
        "deletedAt was not stamped"
    );

    let still_there = h.get(&name).await;
    assert_eq!(
        still_there.status,
        StatusCode::OK,
        "a deleting object stopped being readable"
    );
    let listed = h.get("projects/p1/instances").await;
    assert_eq!(
        listed.body["items"].as_array().unwrap().len(),
        1,
        "it left the list too early"
    );

    // The holder lets go, and only now may the object really disappear.
    let mut released = instances.get(&name).await.unwrap().unwrap();
    released
        .meta
        .remove_finalizer(velstra_cloud_model::resources::NODE_RELEASE_FINALIZER);
    instances
        .update(
            &released,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    let gone = h.send("DELETE", &name, None, &[]).await;
    assert_eq!(gone.status, StatusCode::ACCEPTED);
    assert_eq!(
        h.get(&name).await.status,
        StatusCode::NOT_FOUND,
        "404 is the only 'gone'"
    );
}

// ---- list, then watch ----------------------------------------------------

#[tokio::test]
async fn a_list_says_where_to_watch_from_and_the_watch_loses_nothing() {
    let h = Harness::new();
    h.instance("p1", "i1", json!({ "vcpus": 2 })).await;

    let listed = h.get("projects/p1/instances").await;
    let revision = listed
        .revision_header
        .clone()
        .expect("the list did not say where it ended");
    assert_eq!(listed.body["revision"], json!(revision));
    assert_eq!(listed.body["items"].as_array().unwrap().len(), 1);

    // Written *between* the list and the watch: this is the event a naive
    // implementation drops, and the one a console never recovers from without
    // a reload.
    h.instance("p1", "i2", json!({ "vcpus": 2 })).await;

    let request = Request::builder()
        .method("GET")
        .uri(format!(
            "/api/v1/projects/p1/instances?watch=true&fromRevision={revision}"
        ))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let response = h.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("the watch delivered nothing")
        .expect("the stream ended")
        .unwrap();
    let text = String::from_utf8(chunk.to_vec()).unwrap();
    let payload = text
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .expect("not a server-sent event");
    let event: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(event["type"], json!("PUT"));
    assert_eq!(
        event["resource"]["meta"]["name"],
        json!("projects/p1/instances/i2")
    );
    assert!(
        event["resource"]["status"]["observedGeneration"].is_number(),
        "the event is not in the contract's spelling"
    );
}

/// A watch, by hand: the bytes of an SSE response as they arrive.
async fn sse(h: &Harness, uri: &str) -> axum::body::BodyDataStream {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .unwrap();
    let response = h.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.into_body().into_data_stream()
}

/// The events in the next chunk a watch sends, or `None` once it has ended.
async fn next_events(stream: &mut axum::body::BodyDataStream) -> Option<Vec<Value>> {
    let chunk = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("the watch sent nothing and did not end")?;
    let text = String::from_utf8(chunk.unwrap().to_vec()).unwrap();
    Some(
        text.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect(),
    )
}

/// #95. A node's watch is served from the API's shared copy, and that copy
/// dropped `fromRevision` — it told a subscriber only what happened next. So
/// the write between an agent's list and its watch, which the unfiltered watch
/// above is careful to deliver, reached the agent on its next periodic pass.
#[tokio::test]
async fn a_node_watch_from_its_list_loses_nothing_either() {
    let h = Harness::new();
    h.api.serve_agents();
    h.instance("p1", "i1", json!({ "vcpus": 2, "node": "node-0" }))
        .await;
    let listed = h
        .get_query("projects/p1/instances", &[("node", "node-0")])
        .await;
    assert_eq!(listed.status, StatusCode::OK, "{:?}", listed.body);
    let revision = listed
        .revision_header
        .clone()
        .expect("the list did not say where it ended");

    h.instance("p1", "i2", json!({ "vcpus": 2, "node": "node-0" }))
        .await;

    let mut stream = sse(
        &h,
        &format!("/api/v1/projects/p1/instances?watch=true&node=node-0&fromRevision={revision}"),
    )
    .await;
    loop {
        let events = next_events(&mut stream)
            .await
            .expect("the watch ended without the write it missed");
        if events.iter().any(|event| {
            event["type"] == json!("PUT")
                && event["resource"]["meta"]["name"] == json!("projects/p1/instances/i2")
        }) {
            break;
        }
    }
}

/// #95, and the owner's answer to it: a `fromRevision` the shared copy can no
/// longer replay is told to list again, in so many words, and the stream ends.
/// It used to be served as though it had said "from now".
#[tokio::test]
async fn a_node_watch_from_before_what_the_cache_holds_is_told_to_list_again() {
    let h = Harness::new();
    h.instance("p1", "i1", json!({ "vcpus": 2, "node": "node-0" }))
        .await;
    // Started after the write, so the copy's history begins past revision 0.
    h.api.serve_agents();
    let listed = h
        .get_query("projects/p1/instances", &[("node", "node-0")])
        .await;
    assert_eq!(listed.status, StatusCode::OK, "{:?}", listed.body);

    let mut stream = sse(
        &h,
        "/api/v1/projects/p1/instances?watch=true&node=node-0&fromRevision=0",
    )
    .await;
    assert_eq!(
        next_events(&mut stream).await,
        Some(vec![json!({ "type": "RESYNC" })]),
        "a revision the cache cannot replay was not answered with RESYNC"
    );
    assert_eq!(
        next_events(&mut stream).await,
        None,
        "the stream stayed open after telling the client to list again"
    );
}

// ---- quota ---------------------------------------------------------------

#[tokio::test]
async fn quota_is_counted_from_the_store_and_refused_at_create() {
    let h = Harness::new();
    let project = h
        .post(
            "projects",
            json!({ "id": "p1", "spec": { "quota": { "instances": 1, "vcpus": 8 } } }),
        )
        .await;
    assert_eq!(project.status, StatusCode::ACCEPTED, "{:?}", project.body);

    h.instance("p1", "i1", json!({ "vcpus": 2 })).await;

    let refused = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i2", "spec": { "vcpus": 2 } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.error_code(), "RESOURCE_EXHAUSTED");

    // Counted, not reserved: what exists is what is charged, so deleting the
    // first instance makes room again without anything having to remember to
    // give a reservation back.
    h.send("DELETE", "projects/p1/instances/i1", None, &[])
        .await;
    let allowed = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i2", "spec": { "vcpus": 2 } }),
        )
        .await;
    assert_eq!(allowed.status, StatusCode::ACCEPTED, "{:?}", allowed.body);

    // A second project, with a limit on vCPUs and none on the count: a zero is
    // a limit nobody set, not a limit of nothing — otherwise a project created
    // without a quota would refuse every create and look broken.
    h.post(
        "projects",
        json!({ "id": "p2", "spec": { "quota": { "vcpus": 8 } } }),
    )
    .await;
    h.instance("p2", "i1", json!({ "vcpus": 4 })).await;
    let too_big = h
        .post(
            "projects/p2/instances",
            json!({ "id": "i2", "spec": { "vcpus": 16 } }),
        )
        .await;
    assert_eq!(too_big.error_code(), "RESOURCE_EXHAUSTED");
    assert_eq!(
        too_big.field(),
        "spec.vcpus",
        "the refusal did not name the limit that bit"
    );
}

/// A cap enforced only at create is not a cap.
///
/// Every dimension was counted at the door and never again, so a tenant capped
/// at eight vCPUs made a one-vCPU guest and patched it to five hundred and
/// twelve. The platform answered 200, and the project's own status then
/// reported it sixty-four times over the limit it had just been allowed to
/// pass — the count and the door disagreeing about the same number.
#[tokio::test]
async fn a_change_is_counted_against_the_quota_as_a_create_is() {
    let h = Harness::new();
    h.post(
        "projects",
        json!({ "id": "p1", "spec": { "quota": { "instances": 4, "vcpus": 8, "memoryMib": 8192 } } }),
    )
    .await;
    let one = h.instance("p1", "i1", json!({ "vcpus": 1 })).await;

    // The way round the door.
    let refused = h.patch(&one, json!({ "spec": { "vcpus": 512 } })).await;
    assert_eq!(
        refused.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.error_code(), "RESOURCE_EXHAUSTED");
    assert_eq!(
        refused.field(),
        "spec.vcpus",
        "the refusal did not name the limit that bit"
    );

    // Memory is counted on the same pass, and a patch says nothing about it —
    // so the question is put to the guest as it *would be*, not to the change.
    let refused = h
        .patch(&one, json!({ "spec": { "memoryMib": 65536 } }))
        .await;
    assert_eq!(refused.error_code(), "RESOURCE_EXHAUSTED");
    assert_eq!(refused.field(), "spec.memoryMib");

    // What must still be allowed: growing inside the cap, and — the case a
    // naive fix breaks — a tenant sitting exactly at their cap making a guest
    // *smaller*. The object being changed is taken out of the sum first, so it
    // is not counted twice.
    let allowed = h.patch(&one, json!({ "spec": { "vcpus": 8 } })).await;
    assert_eq!(allowed.status, StatusCode::OK, "{:?}", allowed.body);
    let smaller = h.patch(&one, json!({ "spec": { "vcpus": 2 } })).await;
    assert_eq!(
        smaller.status,
        StatusCode::OK,
        "a tenant at their cap could not make their guest smaller: {:?}",
        smaller.body
    );

    // And a volume, where the cap is a sum of gibibytes rather than a count.
    h.post("pools", json!({ "id": "nvme", "spec": {} })).await;
    h.post(
        "projects",
        json!({ "id": "p2", "spec": { "quota": { "volumes": 4, "volumeGib": 100 } } }),
    )
    .await;
    let volume = h
        .post(
            "projects/p2/volumes",
            json!({ "id": "v1", "spec": { "sizeGib": 10, "pool": "nvme" } }),
        )
        .await;
    assert_eq!(volume.status, StatusCode::ACCEPTED, "{:?}", volume.body);
    let refused = h
        .patch(
            "projects/p2/volumes/v1",
            json!({ "spec": { "sizeGib": 500 } }),
        )
        .await;
    assert_eq!(
        refused.error_code(),
        "RESOURCE_EXHAUSTED",
        "a volume grew past the project's whole allowance: {:?}",
        refused.body
    );
}

/// A subnet the node could not build is refused where it is written.
///
/// Nothing validated one at all, and a node acts on both fields almost
/// verbatim: `ip addr replace <gateway>/<prefix> dev <bridge>` and a
/// masquerade rule out of the range. The only check anywhere was that the
/// gateway's *family* matched — so a gateway outside its own range became a
/// route the node installed on itself for somebody else's network, and
/// `0.0.0.0/0` made it masquerade the world.
#[tokio::test]
async fn a_subnet_the_node_could_not_build_is_refused_where_it_is_written() {
    let h = Harness::new();
    h.post("projects", json!({ "id": "p1", "spec": {} })).await;
    h.post(
        "projects/p1/networks",
        json!({ "id": "n1", "spec": { "mtu": 1500 } }),
    )
    .await;

    let make = |spec: serde_json::Value| {
        let h = &h;
        async move {
            h.post("projects/p1/subnets", json!({ "id": "s1", "spec": spec }))
                .await
        }
    };

    // A gateway outside its own range: no guest could reach it, and the node
    // would hold that address on a bridge.
    let refused = make(json!({
        "network": "projects/p1/networks/n1",
        "cidr": "10.0.0.0/24",
        "gateway": "192.168.1.1"
    }))
    .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.field(), "spec.gateway");

    // Every address there is. The node masquerades out of the range it holds.
    let refused = make(json!({
        "network": "projects/p1/networks/n1",
        "cidr": "0.0.0.0/0",
        "gateway": "10.0.0.1"
    }))
    .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.field(), "spec.cidr");

    // Not a range at all.
    let refused = make(json!({
        "network": "projects/p1/networks/n1",
        "cidr": "10.0.0.0",
        "gateway": "10.0.0.1"
    }))
    .await;
    assert_eq!(refused.field(), "spec.cidr");

    // And the ordinary one still goes through.
    let made = make(json!({
        "network": "projects/p1/networks/n1",
        "cidr": "10.19.136.0/24",
        "gateway": "10.19.136.1"
    }))
    .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
}

/// A query parameter nobody has is refused, by name.
///
/// The contract argues the case for a bad *value* — `pageSize=twenty` silently
/// answering with the whole cell is the shape where a load test passes and
/// production does not — and the same failure was one keystroke away through
/// the *name*. Every one of these returned a plausible answer to a question
/// nobody asked.
#[tokio::test]
async fn a_query_parameter_nobody_has_is_refused_by_name() {
    let h = Harness::new();
    h.post("projects", json!({ "id": "p1", "spec": {} })).await;
    h.instance("p1", "i1", json!({ "vcpus": 1 })).await;

    for bad in [
        "label=env=prod",
        "pagesize=20",
        "Since=1h",
        "watch=1",
        "orderby=name",
    ] {
        let answer = h.get(&format!("projects/p1/instances?{bad}")).await;
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "`{bad}` was ignored and the answer looked like one to the question asked: {:?}",
            answer.body
        );
    }

    // The near-miss is named, because that is the whole of what somebody needs.
    let answer = h.get("projects/p1/instances?pagesize=20").await;
    let message = answer.body["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("pageSize"), "{message}");

    // A parameter carrying nothing is somebody echoing a URL back, or a client
    // building a query string from a struct with a blank field. Nothing was
    // meant by it, so nothing is lost.
    let fine = h.get("projects/p1/instances?somethingElse=").await;
    assert_eq!(fine.status, StatusCode::OK, "{:?}", fine.body);

    // And every real one still works.
    let fine = h.get("projects/p1/instances?pageSize=1&orderBy=name").await;
    assert_eq!(fine.status, StatusCode::OK, "{:?}", fine.body);
}

/// `?fields=` narrows one object as it narrows a list.
///
/// It was read in the collection branch and nowhere else, so a masked single
/// read came back whole — no error, just the thing the caller said they did
/// not want.
#[tokio::test]
async fn a_field_mask_narrows_one_object_too() {
    let h = Harness::new();
    h.post("projects", json!({ "id": "p1", "spec": {} })).await;
    let name = h.instance("p1", "i1", json!({ "vcpus": 2 })).await;

    let narrowed = h.get(&format!("{name}?fields=spec.vcpus")).await;
    assert_eq!(narrowed.status, StatusCode::OK, "{:?}", narrowed.body);
    assert_eq!(narrowed.body["spec"]["vcpus"], json!(2));
    assert!(
        narrowed.body["spec"].get("memoryMib").is_none(),
        "the mask was ignored on a single read: {}",
        narrowed.body["spec"]
    );
    // The name always survives: a document somebody cannot identify is not an
    // answer, whatever they asked for.
    assert_eq!(narrowed.body["meta"]["name"], name);
    assert!(narrowed.body.get("status").is_none(), "{:?}", narrowed.body);
}

// ---- explain -------------------------------------------------------------

#[tokio::test]
async fn explain_placement_answers_with_the_chain_of_rejections() {
    let h = Harness::new();
    // A node the way an agent would have reported it: ready, with capacity.
    let mut node = Resource::new(
        Meta::new(
            ResourceName::parse("nodes/node-a").unwrap(),
            Placement::new("eu-central", "cell-1"),
        ),
        NodeSpec {
            roles: vec![],
            evacuate: false,
            vcpu_overcommit: 0,
            fence_after_s: 0,
            schedulable: true,
            labels: vec![],
            cpu_baseline: None,
            gateway: false,
            wanted: None,
        },
        NodeStatus {
            // A live machine. Nothing is placed on one that has gone quiet,
            // so a fixture without a heartbeat is a fixture nothing schedules on.
            last_heartbeat: velstra_cloud_model::meta::Timestamp::now(),
            // Like the fixture's other machines: one state directory between
            // them, so what these tests are about is what they say they are
            // about — capacity, an image, a CPU — and not the disk rule.
            shared_state: true,
            shared_state_id: "one-directory".into(),
            vmm: "qemu".into(),
            hypervisor: Some(velstra_cloud_model::hypervisor::NodeHypervisor {
                version: "11.1.2".into(),
                machine_types: vec!["pc-i440fx-11.1".into()],
                ..Default::default()
            }),
            fetching: Vec::new(),
            pci_devices: Vec::new(),
            cpu: Some(a_cpu()),
            capacity: Capacity {
                vcpus: 8,
                memory_mib: 16384,
                disk_gib: 1000,
                numa_free_mib: vec![16384],
                hugepages_1gi: 0,
            },
            ..Default::default()
        },
    );
    velstra_cloud_model::meta::set_condition(&mut node.status.conditions, Condition::ready(1));
    h.nodes()
        .create(
            &node,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    let name = h
        .instance("p1", "i1", json!({ "vcpus": 2, "memory_mib": 99999 }))
        .await;
    let answer = h.get(&format!("{name}:explainPlacement")).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert!(
        answer.body["placed"].is_null(),
        "an impossible instance was placed"
    );
    let rejected = answer.body["rejected"].as_array().unwrap();
    assert_eq!(
        rejected.len(),
        1,
        "an operator must learn about every candidate"
    );
    assert_eq!(rejected[0]["node"], json!("node-a"));
    assert_eq!(rejected[0]["why"], json!("InsufficientMemory"));
    assert_eq!(
        rejected[0]["detail"],
        json!("16384 free, 99999 wanted"),
        "the numbers behind the refusal are the answer"
    );
}

// ---- operations ----------------------------------------------------------

#[tokio::test]
async fn an_operation_is_computed_from_the_object_it_describes() {
    let h = Harness::new();
    let created = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i1", "spec": { "vcpus": 2 } }),
        )
        .await;
    let operation = created.body["operation"].as_str().unwrap().to_string();
    assert_eq!(created.body["target"], json!("projects/p1/instances/i1"));

    let waiting = h.get(&operation).await;
    assert_eq!(waiting.status, StatusCode::OK);
    assert_eq!(waiting.body["spec"]["targetGeneration"], json!(1));
    assert_eq!(
        waiting.body["status"]["done"],
        json!(false),
        "an operation was done before anything had reported"
    );

    // The target goes. An operation that stored its own `done` would wait for
    // an object nobody will ever report on again.
    h.send("DELETE", "projects/p1/instances/i1", None, &[])
        .await;
    let finished = h.get(&operation).await;
    assert_eq!(finished.body["status"]["done"], json!(true));
    let ready = finished.body["status"]["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "Ready")
        .unwrap();
    assert_ne!(
        ready["status"], "Unknown",
        "completed operations must not look pending"
    );
    assert_eq!(
        ready["lastTransition"], 0,
        "computed reads must not invent completion times"
    );

    assert!(
        finished.body["status"]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no longer exists")
    );
}

#[tokio::test]
async fn an_operation_is_done_when_the_target_has_caught_up() {
    // The arithmetic, from the other side: an agent has reported the
    // generation the operation is waiting for.
    let h = Harness::new();
    let name = h.instance("p1", "i1", json!({ "vcpus": 2 })).await;
    let created = h.get("projects/p1/operations").await;
    let operation = created.body["items"][0]["meta"]["name"]
        .as_str()
        .unwrap()
        .to_string();

    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut reported = instances.get(&name).await.unwrap().unwrap();
    reported.status.observed_generation = reported.meta.generation;
    reported.status.state = velstra_cloud_model::resources::InstanceState::Running;
    // Written as the agent that owns the object would write it — status is its
    // half, and this test would be lying if it wrote it as a controller.
    reported.status.node = Some("node-a".into());
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "instances", &name),
            serde_json::to_vec(&reported).unwrap(),
            velstra_cloud_store::Expect::Revision(reported.meta.revision),
        )
        .await
        .unwrap();

    let finished = h.get(&operation).await;
    assert_eq!(finished.body["status"]["done"], json!(true));
    let ready = finished.body["status"]["conditions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == "Ready")
        .unwrap();
    assert_ne!(
        ready["status"], "Unknown",
        "completed operations must not look pending"
    );
    assert_eq!(
        ready["lastTransition"], 0,
        "computed reads must not invent completion times"
    );

    assert!(finished.body["status"]["error"].is_null());
}

#[tokio::test]
async fn a_scheduler_refusal_finishes_the_operation_without_an_agent_report() {
    let h = Harness::new();
    let created = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i1", "spec": { "vcpus": 2 } }),
        )
        .await;
    let operation = created.body["operation"].as_str().unwrap();
    let name = "projects/p1/instances/i1";
    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut refused = instances.get(name).await.unwrap().unwrap();
    assert_eq!(refused.status.observed_generation, 0);
    refused
        .status
        .conditions
        .push(velstra_cloud_model::meta::Condition::new(
            "Ready",
            velstra_cloud_model::meta::ConditionStatus::False,
            "NoValidHost",
            "no compute node has enough memory",
            refused.meta.generation,
        ));
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "instances", name),
            serde_json::to_vec(&refused).unwrap(),
            velstra_cloud_store::Expect::Revision(refused.meta.revision),
        )
        .await
        .unwrap();

    let finished = h.get(operation).await;
    assert_eq!(finished.body["status"]["done"], true);
    assert_eq!(
        finished.body["status"]["error"],
        "NoValidHost: no compute node has enough memory"
    );

    let updated = h.patch(name, json!({ "spec": { "vcpus": 3 } })).await;
    assert_eq!(updated.status, StatusCode::OK);
    let operations: TypedStore<
        velstra_cloud_model::resources::OperationSpec,
        velstra_cloud_model::resources::OperationStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "operations");
    let mut next = operations.get(operation).await.unwrap().unwrap();
    next.spec.target_generation = updated.body["meta"]["generation"].as_u64().unwrap();
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "operations", operation),
            serde_json::to_vec(&next).unwrap(),
            velstra_cloud_store::Expect::Revision(next.meta.revision),
        )
        .await
        .unwrap();
    assert_eq!(
        h.get(operation).await.body["status"]["done"],
        false,
        "a prior refusal must not finish the new generation"
    );
}

#[tokio::test]
async fn a_completed_operation_keeps_its_original_outcome_after_a_later_edit() {
    let h = Harness::new();
    let created = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i1", "spec": { "vcpus": 2 } }),
        )
        .await;
    let operation = created.body["operation"].as_str().unwrap();
    let operations: TypedStore<
        velstra_cloud_model::resources::OperationSpec,
        velstra_cloud_model::resources::OperationStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "operations");
    let mut completed = operations.get(operation).await.unwrap().unwrap();
    completed.status.done = true;
    completed.status.error = Some("NoValidHost: no node has enough memory".into());
    completed.status.finished_at = Some(velstra_cloud_model::meta::Timestamp::now());
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "operations", operation),
            serde_json::to_vec(&completed).unwrap(),
            velstra_cloud_store::Expect::Revision(completed.meta.revision),
        )
        .await
        .unwrap();

    let updated = h
        .patch(
            "projects/p1/instances/i1",
            json!({ "spec": { "vcpus": 3 } }),
        )
        .await;
    assert_eq!(updated.status, StatusCode::OK);
    let receipt = h.get(operation).await;
    assert_eq!(receipt.body["status"]["done"], true);
    assert_eq!(
        receipt.body["status"]["error"],
        "NoValidHost: no node has enough memory"
    );
}

#[tokio::test]
async fn operations_use_the_targets_actual_settlement_contract() {
    let h = Harness::new();

    let flavor = h
        .post(
            "flavors",
            json!({
                "id": "small",
                "spec": { "vcpus": 1, "memoryMib": 1024, "rootDiskGib": 8 }
            }),
        )
        .await;
    let flavor_operation = flavor.body["operation"].as_str().unwrap();
    assert_eq!(h.get(flavor_operation).await.body["status"]["done"], true);

    let group = h
        .post(
            "projects/p1/security-groups",
            json!({ "id": "web", "spec": { "rules": [] } }),
        )
        .await;
    let group_operation = group.body["operation"].as_str().unwrap();
    let finished = h.get(group_operation).await;
    assert_eq!(finished.body["status"]["done"], true, "{}", finished.body);
    assert!(finished.body["status"]["error"].is_null());
}

#[tokio::test]
async fn a_flavor_must_have_usable_compute_memory_and_disk() {
    let h = Harness::new();
    for (field, value) in [("vcpus", 0), ("memoryMib", 0), ("rootDiskGib", 0)] {
        let mut spec = json!({ "vcpus": 1, "memoryMib": 512, "rootDiskGib": 8 });
        spec[field] = json!(value);
        let refused = h
            .post("flavors", json!({ "id": "bad", "spec": spec }))
            .await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{field}");
        assert_eq!(refused.field(), format!("spec.{field}"));
        assert_eq!(h.get("flavors/bad").await.status, StatusCode::NOT_FOUND);
    }
    let valid = h
        .post(
            "flavors",
            json!({ "id": "small", "spec": { "vcpus": 1, "memoryMib": 512, "rootDiskGib": 8 } }),
        )
        .await;
    assert_eq!(valid.status, StatusCode::ACCEPTED);
    let refused = h
        .patch("flavors/small", json!({ "spec": { "memoryMib": 0 } }))
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.memoryMib");
    assert_eq!(h.get("flavors/small").await.body["spec"]["memoryMib"], 512);
}

#[tokio::test]
async fn a_device_class_must_name_real_pci_id_shapes() {
    let h = Harness::new();
    for (matches, field) in [
        (json!([]), "spec.matches"),
        (json!(["not-pci"]), "spec.matches[0]"),
        (json!(["10de:2204", "10de:xyz0"]), "spec.matches[1]"),
    ] {
        let refused = h
            .post(
                "device-classes",
                json!({ "id": "gpu", "spec": { "matches": matches } }),
            )
            .await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST);
        assert_eq!(refused.field(), field);
        assert_eq!(
            h.get("device-classes/gpu").await.status,
            StatusCode::NOT_FOUND
        );
    }
    let accepted = h
        .post(
            "device-classes",
            json!({ "id": "gpu", "spec": { "matches": ["10DE:2204"] } }),
        )
        .await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED);
    let refused = h
        .patch(
            "device-classes/gpu",
            json!({ "spec": { "matches": ["bad"] } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.matches[0]");
    assert_eq!(
        h.get("device-classes/gpu").await.body["spec"]["matches"],
        json!(["10DE:2204"])
    );
}

// ---- authentication ------------------------------------------------------

#[tokio::test]
async fn a_request_without_an_accepted_token_gets_nowhere() {
    let h = Harness::new();
    let request = Request::builder()
        .method("GET")
        .uri("/api/v1/projects/p1/instances")
        .body(Body::empty())
        .unwrap();
    let response = h.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let request = Request::builder()
        .method("GET")
        .uri("/api/v1/projects/p1/instances")
        .header(header::AUTHORIZATION, "Bearer guessed")
        .body(Body::empty())
        .unwrap();
    let response = h.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], json!("UNAUTHENTICATED"));
}

// ---- refusals an operator can act on -------------------------------------

#[tokio::test]
async fn a_taken_name_is_refused_on_the_id_in_a_sentence() {
    // Every refusal has to land on the control that caused it. A name
    // collision has exactly one control — the id — and a refusal without
    // `field` lands in a banner instead, which is the one place an operator
    // cannot do anything about it.
    let h = Harness::new();
    h.instance("p1", "i1", json!({ "vcpus": 2 })).await;
    let again = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i1", "spec": { "vcpus": 2 } }),
        )
        .await;

    assert_eq!(again.status, StatusCode::CONFLICT);
    assert_eq!(again.error_code(), "ALREADY_EXISTS");
    assert_eq!(again.field(), "id", "the refusal did not name the control");

    let message = again.body["error"]["message"].as_str().unwrap();
    assert_eq!(
        message, "an instance called i1 already exists in projects/p1",
        "the message is what an operator reads, article and all"
    );
    // The store's key layout is the store's business. A message carrying it is
    // one that clients start parsing, and an operator has to decode.
    assert!(
        !message.contains("/cell-1/"),
        "the message leaked a store key: {message}"
    );
}

#[tokio::test]
async fn a_field_of_the_wrong_shape_is_named() {
    // What a form produces most often: one control holding something the type
    // cannot be. `serde` says what is wrong but not where, so the API finds
    // the key itself rather than handing back "somewhere in your body".
    let h = Harness::new();
    // Under a project that exists, so quota really runs: quota reads the spec
    // as its real type too, and whichever check touches it first is the one
    // that reports the failure. Without a project this test passes for the
    // wrong reason — which is exactly how it slipped through the first time.
    h.post(
        "projects",
        json!({ "id": "p1", "spec": { "quota": { "vcpus": 64 } } }),
    )
    .await;
    let refused = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i1", "spec": { "vcpus": "four", "memoryMib": 2048 } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.vcpus");

    // The volume path, where quota counts gibibytes and would otherwise be the
    // first thing to read the field.
    let refused = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "v1", "spec": { "sizeGib": "fifty", "pool": "nvme" } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.sizeGib");

    // The same on the way through a change, where the known-good copy is what
    // is already stored rather than the type's defaults.
    let name = h.instance("p1", "i2", json!({ "vcpus": 2 })).await;
    let refused = h
        .patch(&name, json!({ "spec": { "rootDiskGib": [] } }))
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.rootDiskGib");
}

#[tokio::test]
async fn nothing_an_operator_is_shown_carries_a_store_key() {
    // A store key is `/{cell}/{kind}/{name}` and only the name was ever asked
    // for. This is the sweep the console asked for after finding one.
    let h = Harness::new();
    let mut messages = Vec::new();
    for answer in [
        h.get("projects/p1/instances/missing").await,
        h.patch(
            "projects/p1/instances/missing",
            json!({ "spec": { "vcpus": 2 } }),
        )
        .await,
        h.send("DELETE", "projects/p1/instances/missing", None, &[])
            .await,
        // A create that is refused for the *spec*, since a create with no id is
        // no longer refused at all — the API mints one.
        h.post(
            "projects/p1/instances",
            json!({ "id": "i9", "spec": { "nope": 1 } }),
        )
        .await,
        h.get("projects/p1/machines").await,
    ] {
        assert!(answer.status.is_client_error(), "{:?}", answer.body);
        messages.push(
            answer.body["error"]["message"]
                .as_str()
                .unwrap_or("")
                .to_string(),
        );
    }
    for message in messages {
        assert!(
            !message.starts_with('/'),
            "a store key reached an operator: {message}"
        );
        assert!(
            !message.contains("/cell-1/"),
            "a store key reached an operator: {message}"
        );
    }
}

#[tokio::test]
async fn a_node_reference_that_would_never_match_an_agent_is_refused() {
    // The two spellings in this system are both correct, for different things,
    // and getting them the wrong way round fails silently on both sides: the
    // object is assigned to a node that does not answer to that name, so the
    // agent simply never becomes its owner and nothing ever starts.
    let h = Harness::new();
    let refused = h
        .post(
            "projects/p1/instances",
            json!({ "id": "i1", "spec": { "node": "nodes/node-a" } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.node");

    // …and the same on a change, where an edit could otherwise re-spell a
    // field that was right when it was created.
    let name = h.instance("p1", "i2", json!({ "node": "node-a" })).await;
    let refused = h
        .patch(&name, json!({ "spec": { "node": "nodes/node-a" } }))
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.node");

    // The other direction: a reference something has to follow needs the whole
    // name, because a bare id under an unstated parent finds nothing.
    let refused = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "a1", "spec": { "node": "node-a", "volume": "vol-a", "instance": "projects/p1/instances/i2" } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.volume");
}

// ---- attachments ---------------------------------------------------------

#[tokio::test]
async fn an_attachment_takes_its_node_from_the_instance() {
    // The model says the node is "copied from the instance so the agent's
    // watch filter is a single field". Copying it here is what makes that
    // sentence true — and it means an attachment whose node disagrees with its
    // instance's cannot be written down at all.
    let h = Harness::new();
    h.disk("p1", "v1").await;
    h.instance("p1", "i1", json!({ "vcpus": 2, "node": "node-a" }))
        .await;
    let created = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "a1", "spec": {
                "volume": "projects/p1/volumes/v1",
                "instance": "projects/p1/instances/i1"
            }}),
        )
        .await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{:?}", created.body);

    let attachment = h.get("projects/p1/attachments/a1").await;
    assert_eq!(
        attachment.body["spec"]["node"],
        json!("node-a"),
        "the caller was made to repeat something the platform already knew"
    );
}

#[tokio::test]
async fn an_attachment_may_not_name_a_node_the_instance_is_not_on() {
    // Refused rather than corrected: silently rewriting the field would change
    // what the object says without the caller asking, and they may have meant
    // the instance rather than the node.
    let h = Harness::new();
    h.disk("p1", "v1").await;
    h.instance("p1", "i1", json!({ "vcpus": 2, "node": "node-a" }))
        .await;
    let refused = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "a1", "spec": {
                "volume": "projects/p1/volumes/v1",
                "instance": "projects/p1/instances/i1",
                "node": "node-b"
            }}),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.node");
    let message = refused.body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("node-a") && message.contains("node-b"),
        "{message}"
    );
}

#[tokio::test]
async fn an_unplaced_instance_has_no_node_to_lend() {
    // The honest answer, rather than an attachment carrying an empty node that
    // no agent's watch will ever match.
    let h = Harness::new();
    h.disk("p1", "v1").await;
    h.instance("p1", "i1", json!({ "vcpus": 2 })).await;
    let refused = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "a1", "spec": {
                "volume": "projects/p1/volumes/v1",
                "instance": "projects/p1/instances/i1"
            }}),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert_eq!(refused.field(), "spec.node");
}

#[tokio::test]
async fn an_attachment_may_follow_a_migration_but_not_wander_off() {
    let h = Harness::new();
    h.disk("p1", "v1").await;
    let instance = h
        .instance("p1", "i1", json!({ "vcpus": 2, "node": "node-a" }))
        .await;
    h.post(
        "projects/p1/attachments",
        json!({ "id": "a1", "spec": {
            "volume": "projects/p1/volumes/v1",
            "instance": "projects/p1/instances/i1"
        }}),
    )
    .await;

    // Away from the instance: refused, for the life of the object and not only
    // at its birth.
    let refused = h
        .patch(
            "projects/p1/attachments/a1",
            json!({ "spec": { "node": "node-b" } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.node");

    // The guest moves — a deliberate act on the instance — and only then may
    // the attachment follow it.
    h.patch(&instance, json!({ "spec": { "node": "node-b" } }))
        .await;
    let followed = h
        .patch(
            "projects/p1/attachments/a1",
            json!({ "spec": { "node": "node-b" } }),
        )
        .await;
    assert_eq!(followed.status, StatusCode::OK, "{:?}", followed.body);
    assert_eq!(followed.body["spec"]["node"], json!("node-b"));
}

// ---- the console ---------------------------------------------------------

#[tokio::test]
async fn the_console_is_served_without_a_token_and_survives_a_deep_link() {
    // The page is markup with no data in it, and it carries the sign-in form.
    // Requiring a token to fetch the form that asks for one would be a locked
    // door with the key inside.
    let h = Harness::new();
    for path in ["/", "/instances", "/projects/p1/instances/i1"] {
        let request = Request::builder()
            .method("GET")
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let response = h.router.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "{path} did not serve the console"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 22)
            .await
            .unwrap();
        let page = String::from_utf8_lossy(&bytes);
        assert!(
            page.starts_with("<!doctype html"),
            "{path} answered with something else"
        );
    }

    // …and the API behind it is still shut.
    let request = Request::builder()
        .method("GET")
        .uri("/api/v1/projects")
        .body(Body::empty())
        .unwrap();
    let response = h.router.clone().oneshot(request).await.unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "serving the page opened the API with it"
    );
}

// ---- shapes --------------------------------------------------------------

#[tokio::test]
async fn a_body_is_always_all_three_parts_in_the_contracts_spelling() {
    let h = Harness::new();
    let name = h
        .instance("p1", "i1", json!({ "vcpus": 2, "memory_mib": 2048 }))
        .await;
    let body = h.get(&name).await.body;
    for part in ["meta", "spec", "status"] {
        assert!(body[part].is_object(), "a body arrived without {part}");
    }
    assert_eq!(body["meta"]["name"], json!("projects/p1/instances/i1"));
    assert_eq!(body["meta"]["placement"]["cell"], json!("cell-1"));
    assert!(
        body["meta"]["revision"].is_string(),
        "revision must be opaque"
    );
    assert!(body["meta"]["createdAt"].is_number());
    assert_eq!(body["meta"]["deletedAt"], Value::Null);
    assert_eq!(body["status"]["observedGeneration"], json!(0));
    // camelCase on the way in as well, or a console's own round trip breaks.
    let patched = h
        .patch(&name, json!({ "spec": { "memoryMib": 8192 } }))
        .await;
    assert_eq!(patched.body["spec"]["memoryMib"], json!(8192));
}

#[tokio::test]
async fn every_collection_the_contract_lists_is_served() {
    // The console is written from the same list. A collection that is named
    // there and missing here is a page that renders an error.
    let h = Harness::new();
    for kind in velstra_cloud_api::core::COLLECTIONS {
        // What is the cell's is at the root; everything else hangs under a
        // project, which is what makes a project the thing quota is counted on.
        let path = match velstra_cloud_model::place::of(kind).map(|k| k.place) {
            Some(velstra_cloud_model::place::Place::Cell) => kind.to_string(),
            _ => format!("projects/p1/{kind}"),
        };
        let answer = h.get(&path).await;
        assert_eq!(answer.status, StatusCode::OK, "{kind} is not served");
        assert!(
            answer.body["items"].is_array(),
            "{kind} did not answer with a list"
        );
        assert!(
            answer.revision_header.is_some(),
            "{kind} did not say where to watch from"
        );
    }
}

#[tokio::test]
async fn a_collection_nobody_serves_is_a_404_rather_than_an_empty_list() {
    // An interface that answers a typo with `[]` sends somebody looking for
    // objects that were never missing.
    let h = Harness::new();
    let answer = h.get("projects/p1/machines").await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert_eq!(answer.error_code(), "NOT_FOUND");
}

// ---- migration -----------------------------------------------------------

/// Who reads a move sees that the source still has the guest's disk, and only while it
/// says so.
#[tokio::test]
async fn a_move_says_that_its_source_still_has_the_old_disk() {
    use velstra_cloud_model::{access::Writer, meta::Timestamp, migration, resources};
    let h = Harness::new();
    two_nodes(&h).await;
    let guest = running_guest(&h).await;
    let spec = migration::MigrationSpec {
        instance: guest.clone(),
        from_node: "node-a".into(),
        to_node: "node-b".into(),
        mode: migration::MigrationMode::Reboot,
        ..Default::default()
    };
    let status = migration::MigrationStatus {
        completed_at: Some(Timestamp(1)),
        ..Default::default()
    };
    let at = ResourceName::parse("projects/p1/migrations/m1").unwrap();
    let meta = Meta::new(at, Placement::new("eu-central", "cell-1"));
    let migrations: TypedStore<migration::MigrationSpec, migration::MigrationStatus> =
        TypedStore::new(h.store.clone(), "cell-1", "migrations");
    let done = Resource::new(meta, spec, status);
    let who = Writer::controller("test");
    migrations.create(&done, &who).await.unwrap();

    let nodes: TypedStore<resources::NodeSpec, resources::NodeStatus> =
        TypedStore::new(h.store.clone(), "cell-1", "nodes");
    let other = "projects/p1/instances/other".to_string();
    for (left, is_said) in [
        (None, false),
        (Some(vec![other]), false),
        (Some(vec![guest]), true),
    ] {
        let mut source = nodes.get("nodes/node-a").await.unwrap().unwrap();
        source.status.old_disks = left.clone();
        let agent = Writer::agent("node-a");
        nodes.update(&source, &agent).await.unwrap();
        let answer = h.get("projects/p1/migrations/m1").await.body;
        let conditions = answer["status"]["conditions"].as_array().unwrap();
        let mut said = conditions.iter().filter(|c| c["kind"] == "OldDiskGone");
        assert_eq!(
            said.next().map(|c| c["reason"].clone()),
            is_said.then(|| json!("StillThere")),
            "{left:?}: {answer}"
        );
    }

    // It is a hint. A node that cannot be read takes no migration away.
    let spoiled = json!({ "meta": { "name": "nodes/node-a" }, "spec": 7 }).to_string();
    let expect = velstra_cloud_store::Expect::Any;
    let key = "/cell-1/nodes/nodes/node-a";
    h.store.put(key, spoiled.into(), expect).await.unwrap();
    let answer = h.get("projects/p1/migrations/m1").await;
    assert_eq!(answer.status, 200, "{}", answer.body);
}

/// A cell with two nodes an operator could move a guest between: one holding
/// the image and one that does not, so the picker has something to say about
/// each.
async fn two_nodes(h: &Harness) {
    for (id, memory, cached) in [("node-a", 16384u64, true), ("node-b", 16384, true)] {
        let mut node = Resource::new(
            Meta::new(
                ResourceName::parse(&format!("nodes/{id}")).unwrap(),
                Placement::new("eu-central", "cell-1"),
            ),
            NodeSpec {
                roles: vec![],
                evacuate: false,
                vcpu_overcommit: 0,
                fence_after_s: 0,
                schedulable: true,
                labels: vec![],
                cpu_baseline: None,
                gateway: false,
                wanted: None,
            },
            NodeStatus {
                // A live machine. Nothing is placed on one that has gone quiet,
                // so a fixture without a heartbeat is a fixture nothing schedules on.
                last_heartbeat: velstra_cloud_model::meta::Timestamp::now(),
                vmm: "qemu".into(),
                hypervisor: Some(velstra_cloud_model::hypervisor::NodeHypervisor {
                    version: "11.1.2".into(),
                    machine_types: vec!["pc-i440fx-11.1".into()],
                    ..Default::default()
                }),
                // The fixture's two machines share one state directory, which is
                // what makes a guest movable between them at all. Every
                // migration test in this file is about a refusal downstream of
                // that; the disk rule itself is tested in the model, where the
                // node objects are built by hand.
                shared_state: true,
                shared_state_id: "one-directory".into(),
                fetching: Vec::new(),
                pci_devices: Vec::new(),
                cpu: Some(a_cpu()),
                capacity: Capacity {
                    vcpus: 16,
                    memory_mib: memory,
                    disk_gib: 1000,
                    numa_free_mib: vec![memory],
                    hugepages_1gi: 0,
                },
                agent_version: "0.1.0".into(),
                // Which nodes hold an image is worked out from these reports, so
                // a node that has it says so itself.
                images: if cached {
                    vec![
                        "sha256-9df3b1ed942629573eb17b71a0b34f560a183be8811bf770586815c6138da5f5"
                            .into(),
                    ]
                } else {
                    vec![]
                },
                ..Default::default()
            },
        );
        velstra_cloud_model::meta::set_condition(&mut node.status.conditions, Condition::ready(1));
        h.nodes()
            .create(
                &node,
                &velstra_cloud_model::access::Writer::controller("test"),
            )
            .await
            .unwrap();
    }
    // A small node nothing will fit on, so a refusal has numbers behind it.
    let mut small = Resource::new(
        Meta::new(
            ResourceName::parse("nodes/node-tiny").unwrap(),
            Placement::new("eu-central", "cell-1"),
        ),
        NodeSpec {
            roles: vec![],
            evacuate: false,
            vcpu_overcommit: 0,
            fence_after_s: 0,
            schedulable: true,
            labels: vec![],
            cpu_baseline: None,
            gateway: false,
            wanted: None,
        },
        NodeStatus {
            // A live machine. Nothing is placed on one that has gone quiet,
            // so a fixture without a heartbeat is a fixture nothing schedules on.
            last_heartbeat: velstra_cloud_model::meta::Timestamp::now(),
            // Like the fixture's other machines: one state directory between
            // them, so what these tests are about is what they say they are
            // about — capacity, an image, a CPU — and not the disk rule.
            shared_state: true,
            shared_state_id: "one-directory".into(),
            vmm: "qemu".into(),
            hypervisor: Some(velstra_cloud_model::hypervisor::NodeHypervisor {
                version: "11.1.2".into(),
                machine_types: vec!["pc-i440fx-11.1".into()],
                ..Default::default()
            }),
            fetching: Vec::new(),
            pci_devices: Vec::new(),
            cpu: Some(a_cpu()),
            capacity: Capacity {
                vcpus: 2,
                memory_mib: 1024,
                disk_gib: 100,
                numa_free_mib: vec![1024],
                hugepages_1gi: 0,
            },
            agent_version: "0.1.0".into(),
            ..Default::default()
        },
    );
    velstra_cloud_model::meta::set_condition(&mut small.status.conditions, Condition::ready(1));
    h.nodes()
        .create(
            &small,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
}

/// An instance running on `node-a`, with its image cached on both real nodes.
async fn running_guest(h: &Harness) -> String {
    let image: TypedStore<
        velstra_cloud_model::resources::ImageSpec,
        velstra_cloud_model::resources::ImageStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "images");
    image
        .create(
            &Resource::new(
                Meta::new(
                    ResourceName::parse("projects/p1/images/sha256-abc").unwrap(),
                    Placement::new("eu-central", "cell-1"),
                ),
                velstra_cloud_model::resources::ImageSpec {
                    from: String::new(),
                    family: "debian-13".into(),
                    version: "20260815".into(),
                    source_instance: None,
                    digest:
                        "sha256:9df3b1ed942629573eb17b71a0b34f560a183be8811bf770586815c6138da5f5"
                            .into(),
                    ..Default::default()
                },
                velstra_cloud_model::resources::ImageStatus::default(),
            ),
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
    let mut verified = image
        .get("projects/p1/images/sha256-abc")
        .await
        .unwrap()
        .unwrap();
    verified.status.observed_generation = verified.meta.generation;
    verified.status.verified_digest = verified.spec.digest.clone();
    verified.status.verified_format = Some(verified.spec.format);
    verified.status.verified_source_url = verified.spec.source_url.clone();
    velstra_cloud_model::meta::set_condition(
        &mut verified.status.conditions,
        Condition::ready(verified.meta.generation),
    );
    image
        .update(
            &verified,
            &velstra_cloud_model::access::Writer::controller("image-verifier"),
        )
        .await
        .unwrap();

    let name = h
        .instance(
            "p1",
            "i1",
            json!({
                "vcpus": 2, "memoryMib": 4096, "node": "node-a",
                "image": "projects/p1/images/sha256-abc"
            }),
        )
        .await;

    // The guest is running, which only an agent may say — so it is said the way
    // an agent says it.
    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut running = instances.get(&name).await.unwrap().unwrap();
    running.status.node = Some("node-a".into());
    running.status.state = velstra_cloud_model::resources::InstanceState::Running;
    running.status.hypervisor = Some(velstra_cloud_model::hypervisor::GuestHypervisor {
        version: "11.1.2".into(),
        machine_type: "pc-i440fx-11.1".into(),
    });
    running.status.observed_generation = running.meta.generation;
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "instances", &name),
            serde_json::to_vec(&running).unwrap(),
            velstra_cloud_store::Expect::Revision(running.meta.revision),
        )
        .await
        .unwrap();
    name
}

#[tokio::test]
async fn a_running_guest_cannot_claim_a_new_nic_it_does_not_have() {
    let h = Harness::new();
    let name = running_guest(&h).await;
    let before = h.get(&name).await;
    let ports = before.body["spec"]["ports"].clone();
    assert!(ports.as_array().is_some_and(|ports| !ports.is_empty()));

    let refused = h.patch(&name, json!({ "spec": { "ports": [] } })).await;
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert_eq!(refused.body["error"]["field"], "spec.ports");
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Stop the instance")
    );
    assert_eq!(h.get(&name).await.body["spec"]["ports"], ports);

    // Restating the same interfaces does not require an outage.
    let same = h.patch(&name, json!({ "spec": { "ports": ports } })).await;
    assert_eq!(same.status, StatusCode::OK, "{:?}", same.body);
}

#[tokio::test]
async fn network_ports_wait_for_an_observed_stop_before_an_edit() {
    let h = Harness::new();
    let name = running_guest(&h).await;
    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut guest = instances.get(&name).await.unwrap().unwrap();
    guest.status.state = velstra_cloud_model::resources::InstanceState::Unknown;
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "instances", &name),
            serde_json::to_vec(&guest).unwrap(),
            velstra_cloud_store::Expect::Revision(guest.meta.revision),
        )
        .await
        .unwrap();

    // A requested start can race this edit even before the node reports
    // Running. The guest must be stopped in both spec and observation.
    let refused = h.patch(&name, json!({ "spec": { "ports": [] } })).await;
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");

    let stopped = h
        .patch(&name, json!({ "spec": { "desiredState": "Stopped" } }))
        .await;
    assert_eq!(stopped.status, StatusCode::OK, "{:?}", stopped.body);
    let still_refused = h.patch(&name, json!({ "spec": { "ports": [] } })).await;
    assert_eq!(still_refused.error_code(), "FAILED_PRECONDITION");

    let mut guest = instances.get(&name).await.unwrap().unwrap();
    guest.status.state = velstra_cloud_model::resources::InstanceState::Stopped;
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "instances", &name),
            serde_json::to_vec(&guest).unwrap(),
            velstra_cloud_store::Expect::Revision(guest.meta.revision),
        )
        .await
        .unwrap();
    let accepted = h.patch(&name, json!({ "spec": { "ports": [] } })).await;
    assert_eq!(accepted.status, StatusCode::OK, "{:?}", accepted.body);
}

#[tokio::test]
async fn explain_migration_gives_every_node_a_verdict() {
    // Placement and migration ask different questions. A scheduler picks, so
    // `:explainPlacement` answers with the one it picked; a person picks, so
    // this has to say something about each candidate — a destination missing
    // from the answer would be one a console cannot decide about.
    let h = Harness::new();
    two_nodes(&h).await;
    let name = running_guest(&h).await;

    // Asking is free, and it has to stay free: a console asks this every time
    // somebody opens the picker, and an answer that wrote something would make
    // hovering over a menu a change to the cluster.
    let before = h.store.revision().await.unwrap();
    let answer = h.get(&format!("{name}:explainMigration")).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    assert_eq!(answer.body["from"], json!("node-a"));
    assert_eq!(
        h.store.revision().await.unwrap(),
        before,
        "explaining a migration wrote to the store"
    );
    let migrations = h.get("projects/p1/migrations").await;
    assert!(
        migrations.body["items"].as_array().unwrap().is_empty(),
        "asking where a guest could go created a migration"
    );

    let destinations = answer.body["destinations"].as_array().unwrap();
    assert_eq!(
        destinations.len(),
        3,
        "a node was left out, so the picker cannot decide about it"
    );

    let by_node = |id: &str| -> Value {
        destinations
            .iter()
            .find(|d| d["node"] == json!(id))
            .cloned()
            .expect("node missing from the answer")
    };
    assert_eq!(by_node("node-b")["allowed"], json!(true));
    // The node it is already on is refused, with the reason rather than by
    // being absent.
    assert_eq!(by_node("node-a")["allowed"], json!(false));
    assert_eq!(by_node("node-a")["why"], json!("AlreadyThere"));
    let tiny = by_node("node-tiny");
    assert_eq!(tiny["allowed"], json!(false));
    assert_eq!(tiny["why"], json!("DestinationTooSmall"));
    assert!(
        tiny["detail"].as_str().unwrap().contains("4096 MiB"),
        "the numbers behind the refusal are the answer: {tiny}"
    );
}

#[tokio::test]
async fn a_silent_destination_is_not_offered_or_given_a_migration() {
    let h = Harness::new();
    two_nodes(&h).await;
    let name = running_guest(&h).await;
    let mut silent = h.nodes().get("nodes/node-b").await.unwrap().unwrap();
    silent.status.last_heartbeat = velstra_cloud_model::meta::Timestamp(
        velstra_cloud_model::meta::Timestamp::now().0
            - velstra_cloud_model::ceph::NODE_STALE_AFTER_MS
            - 1,
    );
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "nodes", "nodes/node-b"),
            serde_json::to_vec(&silent).unwrap(),
            velstra_cloud_store::Expect::Revision(silent.meta.revision),
        )
        .await
        .unwrap();

    let answer = h.get(&format!("{name}:explainMigration")).await;
    let destination = answer.body["destinations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["node"] == json!("node-b"))
        .unwrap();
    assert_eq!(destination["allowed"], json!(false));
    assert_eq!(destination["why"], json!("DestinationUnreachable"));
    assert!(
        destination["detail"]
            .as_str()
            .unwrap()
            .contains("not reported")
    );

    let refused = h
        .post(
            "projects/p1/migrations",
            json!({ "id": "m1", "spec": {
                "instance": name,
                "toNode": "node-b"
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.field(), "spec.toNode");
    assert!(refused.body.to_string().contains("has not reported"));
    assert!(
        h.get("projects/p1/migrations").await.body["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_migration_takes_its_source_from_the_instance() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;

    let created = h
        .post(
            "projects/p1/migrations",
            json!({ "id": "m1", "spec": {
                "instance": "projects/p1/instances/i1",
                "toNode": "node-b"
            }}),
        )
        .await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{:?}", created.body);

    let migration = h.get("projects/p1/migrations/m1").await;
    assert_eq!(migration.body["spec"]["fromNode"], json!("node-a"));
    assert_eq!(migration.body["spec"]["toNode"], json!("node-b"));
    // The model's defaults, not zeroes: a guest that may never pause and a
    // transfer that may never end are not what "unset" means.
    assert_eq!(migration.body["spec"]["mode"], json!("Live"));
    assert_eq!(migration.body["spec"]["downtimeMs"], json!(300));
    assert_eq!(migration.body["spec"]["timeoutS"], json!(3600));

    // Nothing about the instance has changed yet — step 1 of the dance.
    let instance = h.get("projects/p1/instances/i1").await;
    assert_eq!(instance.body["spec"]["node"], json!("node-a"));
}

#[tokio::test]
async fn a_migration_that_cannot_work_is_refused_before_it_costs_anything() {
    // Every one of these is knowable in advance, and the alternative is
    // finding out after the memory has been copied.
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;

    let too_small = h
        .post(
            "projects/p1/migrations",
            json!({ "id": "m1", "spec": {
                "instance": "projects/p1/instances/i1",
                "toNode": "node-tiny"
            }}),
        )
        .await;
    assert_eq!(too_small.status, StatusCode::BAD_REQUEST);
    assert_eq!(too_small.error_code(), "FAILED_PRECONDITION");
    assert_eq!(
        too_small.field(),
        "spec.toNode",
        "the refusal did not name the control"
    );
    assert!(
        too_small.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("1024 MiB"),
        "{:?}",
        too_small.body
    );

    // And a source that disagrees with where the guest actually is.
    let wrong_source = h
        .post(
            "projects/p1/migrations",
            json!({ "id": "m2", "spec": {
                "instance": "projects/p1/instances/i1",
                "fromNode": "node-b",
                "toNode": "node-b"
            }}),
        )
        .await;
    assert_eq!(wrong_source.status, StatusCode::BAD_REQUEST);
    assert_eq!(wrong_source.field(), "spec.fromNode");

    // And neither refusal left anything behind. An object created for a
    // migration that was refused is one an operator has to notice and delete,
    // and a list of them is indistinguishable from a list of real ones.
    let listed = h.get("projects/p1/migrations").await;
    assert!(
        listed.body["items"].as_array().unwrap().is_empty(),
        "a refused migration was created anyway: {:?}",
        listed.body
    );
}

/// Before a node is emptied, the answer says who will move and where to.
#[tokio::test]
async fn a_node_that_is_emptied_says_who_will_move() {
    let h = Harness::new();
    two_nodes(&h).await;
    let name = running_guest(&h).await;
    who_moves_off_node_a(&h, &name).await;
}

/// And a guest that was moved before is no exception. The finished migration is
/// still there.
#[tokio::test]
async fn a_guest_that_was_moved_before_is_among_those_that_will_move() {
    let h = Harness::new();
    two_nodes(&h).await;
    let name = running_guest(&h).await;
    let mut finished = Resource::new(
        Meta::new(
            ResourceName::parse("projects/p1/migrations/m1").unwrap(),
            Placement::new("eu-central", "cell-1"),
        ),
        velstra_cloud_model::migration::MigrationSpec {
            instance: name.clone(),
            from_node: "node-b".into(),
            to_node: "node-a".into(),
            ..Default::default()
        },
        velstra_cloud_model::migration::MigrationStatus::default(),
    );
    finished.status.completed_at = Some(velstra_cloud_model::meta::Timestamp::now());
    let migrations: TypedStore<
        velstra_cloud_model::migration::MigrationSpec,
        velstra_cloud_model::migration::MigrationStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "migrations");
    let who = velstra_cloud_model::access::Writer::controller("test");
    migrations.create(&finished, &who).await.unwrap();
    who_moves_off_node_a(&h, &name).await;
}

#[tokio::test]
async fn a_guest_made_on_a_node_by_name_has_a_machine_type_from_the_start() {
    let h = Harness::new();
    two_nodes(&h).await;
    for (id, spec, expected) in [
        ("on-a", json!({ "node": "node-a" }), json!("pc-i440fx-11.1")),
        (
            "older",
            json!({ "node": "node-a", "machineType": "pc-i440fx-10.0" }),
            json!("pc-i440fx-10.0"),
        ),
        // The scheduler gives this one its own, together with the node.
        ("anywhere", json!({}), Value::Null),
    ] {
        let name = h.instance("p1", id, spec).await;
        let made = h.get(&name).await;
        assert_eq!(made.body["spec"]["machineType"], expected, "{id}");
    }
}

async fn who_moves_off_node_a(h: &Harness, name: &str) {
    let emptied = h
        .patch("nodes/node-a", json!({ "spec": { "evacuate": true } }))
        .await;
    assert_eq!(emptied.status, StatusCode::OK, "{:?}", emptied.body);
    let answer = h.get("nodes/node-a:explainMaintenance").await.body;
    assert_eq!(
        answer["willMove"],
        json!([{ "instance": name, "to": "node-b" }]),
        "{answer}"
    );
    assert_eq!(answer["cannotMove"], json!([]));
}

/// Room a guest on its way will take is not offered to another one, and every
/// answer about room says so.
#[tokio::test]
async fn room_that_is_spoken_for_is_offered_to_nobody_else() {
    let h = Harness::new();
    two_nodes(&h).await;
    let name = running_guest(&h).await;
    let fits = h.get("nodes:explainCapacity").await.body["largestFit"].clone();
    assert_eq!(fits["memoryMib"], json!(16384));

    // Another project's guest, fourteen of node-b's sixteen gibibytes large.
    let migrations: TypedStore<
        velstra_cloud_model::migration::MigrationSpec,
        velstra_cloud_model::migration::MigrationStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "migrations");
    let large = h
        .instance(
            "p2",
            "large",
            json!({ "vcpus": 2, "memoryMib": 14336, "node": "node-c" }),
        )
        .await;
    let migration = Resource::new(
        Meta::new(
            ResourceName::parse("projects/p2/migrations/m1").unwrap(),
            Placement::new("eu-central", "cell-1"),
        ),
        velstra_cloud_model::migration::MigrationSpec {
            instance: large,
            from_node: "node-c".into(),
            to_node: "node-b".into(),
            ..Default::default()
        },
        Default::default(),
    );
    migrations
        .create(
            &migration,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    let answer = h.get(&format!("{name}:explainMigration")).await;
    let to = answer.body["destinations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["node"] == json!("node-b"))
        .cloned()
        .unwrap();
    assert_eq!(to["why"], json!("DestinationTooSmall"), "{to}");
    assert!(to["detail"].as_str().unwrap().contains("2048 MiB"), "{to}");

    let refused = h
        .post(
            "projects/p1/migrations",
            json!({ "id": "m1", "spec": { "instance": name, "toNode": "node-b" }}),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.toNode");
    assert!(refused.body.to_string().contains("2048 MiB"));

    let big = h
        .instance("p1", "big", json!({ "vcpus": 2, "memoryMib": 16000 }))
        .await;
    let placed = h.get(&format!("{big}:explainPlacement")).await.body;
    assert_eq!(placed["placed"], json!(null), "{placed}");
    let fits = h.get("nodes:explainCapacity").await.body["largestFit"].clone();
    // node-a carries four gibibytes of guest, whether it has said so or not.
    assert_eq!(fits["memoryMib"], json!(12288));
}

/// The `Moved` condition as a client sees it, or nothing.
fn moved(document: &Value) -> Option<Value> {
    document["status"]["conditions"]
        .as_array()?
        .iter()
        .find(|c| c["kind"] == json!("Moved"))
        .cloned()
}

fn migrations(
    h: &Harness,
) -> TypedStore<
    velstra_cloud_model::migration::MigrationSpec,
    velstra_cloud_model::migration::MigrationStatus,
> {
    TypedStore::new(h.store.clone(), "cell-1", "migrations")
}

/// A migration of `i1` to node-b, created the way a client creates one.
async fn migrate(h: &Harness) {
    let created = h
        .post(
            "projects/p1/migrations",
            json!({ "id": "m1", "spec": {
                "instance": "projects/p1/instances/i1",
                "toNode": "node-b"
            }}),
        )
        .await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{:?}", created.body);
}

#[tokio::test]
async fn a_second_migration_waits_for_the_destinations_completion_receipt() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    migrate(&h).await;
    let duplicate = h
        .post(
            "projects/p1/migrations",
            json!({"id":"m2", "spec":{
                "instance":"projects/p1/instances/i1", "toNode":"node-b"
            }}),
        )
        .await;
    assert_eq!(
        duplicate.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        duplicate.body
    );
    assert!(duplicate.body.to_string().contains("still active"));
}

/// A migration names its guest by name. So that it is never carried out on a newer
/// guest of the same name, the guest stays for as long as the migration does.
#[tokio::test]
async fn a_guest_that_is_being_moved_is_not_deleted() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    migrate(&h).await;
    let guest = "projects/p1/instances/i1";
    let refused = h.send("DELETE", guest, None, &[]).await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let said = refused.body.to_string();
    assert!(said.contains("projects/p1/migrations/m1"), "{said}");
    assert_eq!(h.get(guest).await.status, StatusCode::OK);
}

/// Until a deleted one is gone, its two nodes have not agreed where the guest
/// is, and a second one would move it on a guess.
#[tokio::test]
async fn a_migration_that_is_being_deleted_still_holds_back_the_next_one() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    migrate(&h).await;
    let store = migrations(&h);
    let mut guarded = store
        .get("projects/p1/migrations/m1")
        .await
        .unwrap()
        .unwrap();
    guarded
        .meta
        .add_finalizer(velstra_cloud_model::handover::MIGRATION_FINALIZER);
    store
        .update(&guarded, &velstra_cloud_model::Writer::controller("test"))
        .await
        .unwrap();
    h.send("DELETE", "projects/p1/migrations/m1", None, &[])
        .await;

    let next = h
        .post(
            "projects/p1/migrations",
            json!({"id":"m2", "spec":{
                "instance":"projects/p1/instances/i1", "toNode":"node-b"
            }}),
        )
        .await;
    assert_eq!(next.status, StatusCode::BAD_REQUEST, "{:?}", next.body);
    assert!(next.body.to_string().contains("being cancelled"));
}

#[tokio::test]
async fn a_post_copy_migration_is_refused() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    let refused = h
        .post(
            "projects/p1/migrations",
            json!({"id":"m1", "spec":{
                "instance":"projects/p1/instances/i1", "toNode":"node-b", "mode":"PostCopy"
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.field(), "spec.mode");
}

/// They say which node may run the guest, so setting, changing and removing one
/// is refused. Sent back as it is stored it is no change, and the rest is done.
#[tokio::test]
async fn labels_that_say_who_may_run_a_guest_are_not_a_clients_to_change() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    let name = "projects/p1/instances/i1";
    let store: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut marked = store.get(name).await.unwrap().unwrap();
    marked
        .meta
        .labels
        .insert("velstra.io/fenced-from".into(), "node-b".into());
    store
        .update(&marked, &velstra_cloud_model::Writer::controller("test"))
        .await
        .unwrap();

    for change in [
        json!({"velstra.io/fenced-from": null, "tier": "web"}),
        json!({"velstra.io/fenced-from": "node-a", "tier": "web"}),
        json!({"velstra.io/handed-over": "node-b", "tier": "web"}),
    ] {
        let refused = h.patch(name, json!({"meta":{"labels": change}})).await;
        assert_eq!(
            refused.status,
            StatusCode::BAD_REQUEST,
            "{:?}",
            refused.body
        );
        assert_eq!(refused.field(), "meta.labels");
        let labels = store.get(name).await.unwrap().unwrap().meta.labels;
        assert_eq!(labels, marked.meta.labels, "a refused change was half done");
    }
    let refused = h
        .post(
            "projects/p1/instances",
            json!({"id":"i2","meta":{"labels":{"velstra.io/fenced-from":"node-b"}},
                "spec":{"vcpus":1,"memoryMib":512}}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.field(), "meta.labels");

    let answer = h
        .patch(
            name,
            json!({"meta":{"labels":{"velstra.io/fenced-from": "node-b", "tier": "web"}}}),
        )
        .await;
    assert!(answer.status.is_success(), "{:?}", answer.body);
    let labels = store.get(name).await.unwrap().unwrap().meta.labels;
    assert_eq!(labels.get("tier").map(String::as_str), Some("web"));
    assert_eq!(
        labels.get("velstra.io/fenced-from").map(String::as_str),
        Some("node-b")
    );
    assert!(!labels.contains_key("velstra.io/handed-over"));
}

#[tokio::test]
async fn what_a_migration_is_doing_is_computed_when_it_is_read() {
    // `Moved` is a judgement over the whole dance, not a fact anybody owns —
    // the same shape as an operation's `done`. Stored, it would be a second
    // copy that can go stale; computed, it cannot disagree with the world.
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    migrate(&h).await;

    let read = h.get("projects/p1/migrations/m1").await;
    let condition = moved(&read.body).expect("a migration says what it is doing");
    assert_eq!(condition["reason"], json!("PreparingReceiver"));
    assert_eq!(condition["status"], json!("Unknown"));
    assert!(
        condition["message"]
            .as_str()
            .unwrap()
            .contains("node-b is not listening"),
        "{condition}"
    );

    // A list says the same thing as a read. A console that learns about an
    // object from a list and then polls it must not see two different answers.
    let listed = h.get("projects/p1/migrations").await;
    let from_list = moved(&listed.body["items"][0]).expect("a listed migration says it too");
    assert_eq!(from_list["reason"], json!("PreparingReceiver"));

    // And none of it was written down: what is *stored* in `status.conditions`
    // is only what the destination can say about itself.
    let stored = migrations(&h)
        .get("projects/p1/migrations/m1")
        .await
        .unwrap()
        .unwrap();
    assert!(
        stored.status.conditions.is_empty(),
        "the condition was stored, and a stored one can go stale: {:?}",
        stored.status.conditions
    );
}

#[tokio::test]
async fn a_migration_explains_when_its_destination_stops_reporting() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    migrate(&h).await;

    let mut destination = h.nodes().get("nodes/node-b").await.unwrap().unwrap();
    destination.status.last_heartbeat = velstra_cloud_model::meta::Timestamp(
        velstra_cloud_model::meta::Timestamp::now().0
            - velstra_cloud_model::ceph::NODE_STALE_AFTER_MS
            - 1,
    );
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "nodes", "nodes/node-b"),
            serde_json::to_vec(&destination).unwrap(),
            velstra_cloud_store::Expect::Revision(destination.meta.revision),
        )
        .await
        .unwrap();

    let read = h.get("projects/p1/migrations/m1").await;
    let condition = moved(&read.body).expect("a stalled migration explains why");
    assert_eq!(condition["reason"], json!("DestinationUnreachable"));
    assert_eq!(condition["status"], json!("Unknown"));
    assert!(
        condition["message"]
            .as_str()
            .unwrap()
            .contains("has not reported"),
        "{condition}"
    );
}

#[tokio::test]
async fn a_migration_that_ran_out_of_time_reports_it_with_nothing_running() {
    // The case a stored condition handles worst. Nobody is left to write
    // anything — the destination may be dead, which is often *why* it timed
    // out — and this is exactly the moment an operator needs an answer. Because
    // it is computed, the answer arrives from the process being asked.
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    migrate(&h).await;

    // Created an hour ago with a one-minute budget: a transfer that was never
    // going to converge. Backdating is a metadata write, which is a
    // controller's to make.
    let store = migrations(&h);
    let mut m = store
        .get("projects/p1/migrations/m1")
        .await
        .unwrap()
        .unwrap();
    m.meta.created_at = velstra_cloud_model::meta::Timestamp(
        velstra_cloud_model::meta::Timestamp::now().0 - 3_600_000,
    );
    m.spec.timeout_s = 60;
    m.meta.generation += 1;
    store
        .update(&m, &velstra_cloud_model::Writer::controller("test"))
        .await
        .unwrap();

    let read = h.get("projects/p1/migrations/m1").await;
    let condition = moved(&read.body).expect("it reports the outcome");
    assert_eq!(condition["status"], json!("False"));
    assert_eq!(condition["reason"], json!("Timeout"));
    assert!(
        condition["message"].as_str().unwrap().contains("node-a"),
        "the sentence did not say where the guest is: {condition}"
    );

    // The guest is exactly where it was. Under pre-copy the source still has
    // it, so a timeout is something to report and never something to repair by
    // moving anything.
    let instance = h.get("projects/p1/instances/i1").await;
    assert_eq!(instance.body["spec"]["node"], json!("node-a"));
    assert_eq!(instance.body["status"]["state"], json!("Running"));

    let stored = store
        .get("projects/p1/migrations/m1")
        .await
        .unwrap()
        .unwrap();
    assert!(
        stored.status.conditions.is_empty(),
        "reading a migration wrote to it"
    );

    // A computed condition is built fresh on every read, so its timestamp is
    // normally the moment of the read — useless for "how long has it been like
    // this". A timeout is the exception: it happened at exactly
    // `createdAt + timeoutS`, and an interface can say "gave up forty minutes
    // ago" rather than "just now".
    let gave_up_at = read.body["meta"]["createdAt"].as_u64().unwrap() + 60_000;
    assert_eq!(
        condition["lastTransition"].as_u64().unwrap(),
        gave_up_at,
        "the timeout was stamped when it was read, not when it happened"
    );
    let again = h.get("projects/p1/migrations/m1").await;
    assert_eq!(
        moved(&again.body).unwrap()["lastTransition"],
        condition["lastTransition"],
        "two reads disagreed about when it gave up"
    );
}

#[tokio::test]
async fn a_destination_error_does_not_hide_an_expired_migration() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    migrate(&h).await;

    let store = migrations(&h);
    let mut migration = store
        .get("projects/p1/migrations/m1")
        .await
        .unwrap()
        .unwrap();
    migration.meta.created_at = velstra_cloud_model::meta::Timestamp(
        velstra_cloud_model::meta::Timestamp::now().0 - 3_600_000,
    );
    migration.spec.timeout_s = 60;
    migration.status.conditions.push(Condition::new(
        "HostActions",
        velstra_cloud_model::meta::ConditionStatus::False,
        "HostError",
        "receiver TLS credentials are unavailable",
        migration.meta.generation,
    ));
    // Metadata and host status have separate writers in production; set up
    // their combined stored result directly for this read-path regression.
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "migrations", "projects/p1/migrations/m1"),
            serde_json::to_vec(&migration).unwrap(),
            velstra_cloud_store::Expect::Revision(migration.meta.revision),
        )
        .await
        .unwrap();

    for path in ["projects/p1/migrations/m1", "projects/p1/migrations"] {
        let answer = h.get(path).await;
        let migration = if path.ends_with("/m1") {
            &answer.body
        } else {
            &answer.body["items"][0]
        };
        let condition = moved(migration).unwrap();
        assert_eq!(condition["status"], "False", "{condition}");
        assert_eq!(condition["reason"], "Timeout", "{condition}");
        assert!(condition["message"].as_str().unwrap().contains("node-a"));
    }
}

#[tokio::test]
async fn a_destination_that_does_not_reach_the_disk_is_refused_with_the_sentence() {
    // The headline case for asking first. A destination that is told to share its
    // directory and has not mounted it cannot even start its receiver. The operator
    // is told now, on the control they would change.
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;

    // A node that could hold the guest in every respect but one.
    let mut bare = Resource::new(
        Meta::new(
            ResourceName::parse("nodes/node-c").unwrap(),
            Placement::new("eu-central", "cell-1"),
        ),
        NodeSpec {
            roles: vec![],
            evacuate: false,
            vcpu_overcommit: 0,
            fence_after_s: 0,
            schedulable: true,
            labels: vec![],
            cpu_baseline: None,
            gateway: false,
            wanted: None,
        },
        NodeStatus {
            // A live machine. Nothing is placed on one that has gone quiet,
            // so a fixture without a heartbeat is a fixture nothing schedules on.
            last_heartbeat: velstra_cloud_model::meta::Timestamp::now(),
            // Like the fixture's other machines: one state directory between
            // them, so what these tests are about is what they say they are
            // about — capacity, an image, a CPU — and not the disk rule.
            shared_state: true,
            shared_state_id: "a-directory-of-its-own".into(),
            vmm: "qemu".into(),
            hypervisor: Some(velstra_cloud_model::hypervisor::NodeHypervisor {
                version: "11.1.2".into(),
                machine_types: vec!["pc-i440fx-11.1".into()],
                ..Default::default()
            }),
            fetching: Vec::new(),
            pci_devices: Vec::new(),
            cpu: Some(a_cpu()),
            capacity: Capacity {
                vcpus: 16,
                memory_mib: 16384,
                disk_gib: 1000,
                numa_free_mib: vec![16384],
                hugepages_1gi: 0,
            },
            agent_version: "0.1.0".into(),
            ..Default::default()
        },
    );
    velstra_cloud_model::meta::set_condition(&mut bare.status.conditions, Condition::ready(1));
    h.nodes()
        .create(
            &bare,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    let refused = h
        .post(
            "projects/p1/migrations",
            json!({ "id": "m1", "spec": {
                "instance": "projects/p1/instances/i1",
                "toNode": "node-c"
            }}),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert_eq!(refused.field(), "spec.toNode");
    let message = refused.body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("node-c does not reach the guest's root disk"),
        "{message}"
    );

    // Nothing was written. This is the whole claim of checking first.
    assert_eq!(
        h.get("projects/p1/migrations/m1").await.status,
        StatusCode::NOT_FOUND,
        "a migration that was refused exists anyway"
    );
}

#[tokio::test]
async fn which_nodes_hold_an_image_is_added_up_from_what_each_node_reports() {
    // The field exists on the image, but nothing writes it there — and that is
    // the point. A list of nodes is an aggregate, and an aggregate is not a fact
    // anybody owns: storing it would need every node in the cell writing into
    // one field. Each node says what it holds; this is the sum, computed on
    // every read so a node that has gone away leaves the answer by itself.
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;

    let answer = h.get("projects/p1/images/sha256-abc").await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let image = &answer.body;
    let held: Vec<&str> = image["status"]["cachedOn"]
        .as_array()
        .expect("an image says where it is held")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(held.contains(&"node-a"), "{image}");
    assert!(held.contains(&"node-b"), "{image}");
    // The small node never reported holding it, so it is not in the sum — and
    // no writer had to remember to take it out.
    assert!(!held.contains(&"node-tiny"), "{image}");
}

// ---- snapshots -----------------------------------------------------------

type Volumes = TypedStore<
    velstra_cloud_model::resources::VolumeSpec,
    velstra_cloud_model::resources::VolumeStatus,
>;
type Snapshots = TypedStore<
    velstra_cloud_model::resources::SnapshotSpec,
    velstra_cloud_model::resources::SnapshotStatus,
>;

impl Harness {
    fn volumes(&self) -> Volumes {
        TypedStore::new(self.store.clone(), "cell-1", "volumes")
    }

    fn snapshots(&self) -> Snapshots {
        TypedStore::new(self.store.clone(), "cell-1", "snapshots")
    }

    /// A volume its pool has claimed and made, which is the only kind that can
    /// be copied.
    async fn volume(&self, id: &str, gib: u64) -> String {
        let created = self
            .post(
                "projects/p1/volumes",
                json!({ "id": id, "spec": { "sizeGib": gib, "pool": "pool-a" } }),
            )
            .await;
        assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.body);
        let name = created.body["target"].as_str().unwrap().to_string();

        let volumes = self.volumes();
        let mut v = volumes.get(&name).await.unwrap().unwrap();
        v.status.pool = Some("pool-a".into());
        v.status.provisioned = true;
        v.status.actual_size_gib = gib;
        v.status.observed_generation = v.meta.generation;
        volumes
            .update(&v, &velstra_cloud_model::access::Writer::agent("pool-a"))
            .await
            .expect("the pool claiming a volume assigned to it");
        name
    }

    /// The pool reporting that it has made the copy.
    async fn taken(&self, name: &str, gib: u64) {
        let snapshots = self.snapshots();
        let mut s = snapshots.get(name).await.unwrap().unwrap();
        s.status.pool = Some("pool-a".into());
        s.status.taken = true;
        s.status.size_gib = gib;
        s.status.observed_generation = s.meta.generation;
        snapshots
            .update(&s, &velstra_cloud_model::access::Writer::agent("pool-a"))
            .await
            .expect("the pool claiming a snapshot assigned to it");
    }
}

#[tokio::test]
async fn a_snapshot_is_created_under_the_volume_it_copies() {
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;

    let created = h
        .post(&format!("{volume}/snapshots"), json!({ "id": "nightly" }))
        .await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{}", created.body);
    let name = created.body["target"].as_str().unwrap();
    assert_eq!(name, "projects/p1/volumes/data-1/snapshots/nightly");

    // The pool is derived from the volume: a copy is made where the bytes
    // already are, and nobody is asked for a fact the platform holds.
    let snapshot = h.get(name).await;
    assert_eq!(snapshot.body["spec"]["pool"], json!("pool-a"));
    assert_eq!(snapshot.body["status"]["taken"], json!(false));

    // It is in the volume's subtree and in the project's, because a name is a
    // path and both of those are prefixes of it.
    let under_volume = h.get(&format!("{volume}/snapshots")).await;
    assert_eq!(under_volume.body["items"].as_array().unwrap().len(), 1);
    let under_project = h.get("projects/p1/snapshots").await;
    assert_eq!(under_project.body["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_snapshot_that_is_not_under_a_volume_is_refused() {
    // The source lives in the name, so a name that does not carry one is a
    // copy of nothing — and it would sit there being reconciled forever.
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    h.volume("data-1", 100).await;
    let refused = h
        .post("projects/p1/snapshots", json!({ "id": "nightly" }))
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "meta.name");
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("volumes/<volume>/snapshots"),
        "the refusal did not show the shape that works: {}",
        refused.body
    );
}

#[tokio::test]
async fn snapshot_schedule_ownership_is_output_only_and_cannot_be_reassigned() {
    use velstra_cloud_model::resources::Snapshot;
    let h = Harness::new();
    h.pool("pool-a").await;
    let volume = h.volume("data-1", 100).await;
    let collection = format!("{volume}/snapshots");
    let refused = h
        .post(
            &collection,
            json!({
                "id": "forged", "spec": {"scheduleUid": "some-schedule"}
            }),
        )
        .await;
    assert_eq!(refused.error_code(), "INVALID_ARGUMENT");
    assert_eq!(refused.field(), "spec.scheduleUid");
    assert!(
        h.get(&collection).await.body["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let created = h.post(&collection, json!({"id": "scheduled"})).await;
    assert_eq!(created.status, StatusCode::ACCEPTED);
    let name = created.body["target"].as_str().unwrap();
    let snapshots = h.snapshots();
    let mut snapshot: Snapshot = snapshots.get(name).await.unwrap().unwrap();
    snapshot.spec.schedule_uid = Some("actual-owner".into());
    snapshot.meta.generation += 1;
    snapshots
        .update(&snapshot, &Writer::controller("snapshot-schedule"))
        .await
        .unwrap();
    for changed in [json!("other-owner"), Value::Null, json!("")] {
        let refused = h
            .patch(name, json!({"spec": {"scheduleUid": changed}}))
            .await;
        assert_eq!(refused.error_code(), "INVALID_ARGUMENT", "{}", refused.body);
        assert_eq!(refused.field(), "spec.scheduleUid");
        assert_eq!(
            h.get(name).await.body["spec"]["scheduleUid"],
            "actual-owner"
        );
    }
    let echo = h
        .patch(name, json!({"spec": {"scheduleUid": "actual-owner"}}))
        .await;
    assert_eq!(echo.status, StatusCode::OK, "{}", echo.body);
    let metadata = h
        .patch(name, json!({"meta": {"labels": {"note": "keep"}}}))
        .await;
    assert_eq!(metadata.status, StatusCode::OK, "{}", metadata.body);
    assert_eq!(
        h.get(name).await.body["spec"]["scheduleUid"],
        "actual-owner"
    );
}

/// A schedule expires the copies that carry its uid, so nobody hands it one: not on a
/// new copy, not on one that is there, and an operator no more than anybody else.
#[tokio::test]
async fn the_schedule_uid_of_a_backup_is_output_only_and_cannot_be_reassigned() {
    use velstra_cloud_model::backup::{BackupSpec, BackupStatus};
    let h = Harness::new();
    h.pool("pool-a").await;
    let volume = h.volume("data-1", 100).await;
    let collection = "projects/p1/backups";
    let spec = json!({
        "volume": volume, "target": "backup-targets/nightly", "scheduleUid": "some-schedule"
    });
    let refused = h.post(collection, json!({"id": "forged", "spec": spec}));
    let refused = refused.await;
    assert_eq!(refused.error_code(), "INVALID_ARGUMENT", "{}", refused.body);
    assert_eq!(refused.field(), "spec.scheduleUid");

    let backups: TypedStore<BackupSpec, BackupStatus> =
        TypedStore::new(h.store.clone(), "cell-1", "backups");
    for (id, uid) in [("scheduled", Some("actual-owner")), ("older", None)] {
        let name = format!("projects/p1/backups/{id}");
        let meta = Meta::new(
            ResourceName::parse(&name).unwrap(),
            Placement::new("eu-central", "cell-1"),
        );
        let spec = BackupSpec {
            volume: volume.clone(),
            target: "backup-targets/nightly".into(),
            pool: "pool-a".into(),
            schedule: Some("projects/p1/backup-schedules/nightly".into()),
            schedule_uid: uid.map(str::to_string),
        };
        let copy = Resource::new(meta, spec, BackupStatus::default());
        let writer = Writer::controller("backup-schedule");
        backups.create(&copy, &writer).await.unwrap();
        for changed in [json!("other-owner"), json!("")] {
            let refused = h
                .patch(&name, json!({"spec": {"scheduleUid": changed}}))
                .await;
            assert_eq!(refused.error_code(), "INVALID_ARGUMENT", "{}", refused.body);
            assert_eq!(refused.field(), "spec.scheduleUid");
        }
        let cleared = h.patch(&name, json!({"spec": {"scheduleUid": null}})).await;
        assert_eq!(
            cleared.status.is_success(),
            uid.is_none(),
            "{}",
            cleared.body
        );
        // Sent back as it was read.
        let echo = h.patch(&name, json!({"spec": {"scheduleUid": uid}})).await;
        assert_eq!(echo.status, StatusCode::OK, "{}", echo.body);
        let stored = backups.get(&name).await.unwrap().unwrap();
        assert_eq!(stored.spec.schedule_uid.as_deref(), uid);
    }
}

#[tokio::test]
async fn a_copy_is_refused_of_a_volume_that_has_nothing_in_it_yet() {
    // Knowable before anything is written. Otherwise the object exists, the
    // pool fails on it, and an operator reads a backend error instead of a
    // sentence.
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let created = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data-1", "spec": { "sizeGib": 100, "pool": "pool-a" } }),
        )
        .await;
    let volume = created.body["target"].as_str().unwrap().to_string();

    let refused = h
        .post(&format!("{volume}/snapshots"), json!({ "id": "nightly" }))
        .await;
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("nothing to copy"),
        "{}",
        refused.body
    );
    assert_eq!(
        h.get(&format!("{volume}/snapshots")).await.body["items"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "a refused copy was created anyway"
    );
}

#[tokio::test]
async fn a_copy_is_refused_of_a_volume_on_its_way_out() {
    // It would put a guard on an object nobody would ever release it from.
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;

    // Guarded by its pool, as every provisioned volume is, so that the delete
    // is the two-phase one an operator actually sees.
    let volumes = h.volumes();
    let mut held = volumes.get(&volume).await.unwrap().unwrap();
    held.meta
        .add_finalizer(velstra_cloud_model::resources::POOL_RELEASE_FINALIZER);
    volumes
        .update(
            &held,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();
    h.send("DELETE", &volume, None, &[]).await;

    let refused = h
        .post(&format!("{volume}/snapshots"), json!({ "id": "nightly" }))
        .await;
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("being deleted"),
        "{}",
        refused.body
    );
}

#[tokio::test]
async fn a_snapshot_may_not_name_a_pool_the_volume_is_not_in() {
    // Stated and wrong is refused rather than corrected, exactly as an
    // attachment's node is: rewriting what somebody typed changes what the
    // object says without them asking.
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;
    let refused = h
        .post(
            &format!("{volume}/snapshots"),
            json!({ "id": "nightly", "spec": { "pool": "pool-b" } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.pool");
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("pool-a"),
        "{}",
        refused.body
    );
}

#[tokio::test]
async fn a_volume_made_from_a_snapshot_takes_its_size_and_pool_from_it() {
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;
    let created = h
        .post(&format!("{volume}/snapshots"), json!({ "id": "nightly" }))
        .await;
    let snapshot = created.body["target"].as_str().unwrap().to_string();
    h.taken(&snapshot, 100).await;

    let restored = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data-2", "spec": { "sourceSnapshot": snapshot } }),
        )
        .await;
    assert_eq!(restored.status, StatusCode::ACCEPTED, "{}", restored.body);
    let body = h.get(restored.body["target"].as_str().unwrap()).await.body;
    assert_eq!(body["spec"]["sizeGib"], json!(100));
    assert_eq!(body["spec"]["pool"], json!("pool-a"));
    assert_eq!(body["spec"]["sourceSnapshot"], json!(snapshot));

    // Bigger is ordinary — a volume is grown.
    let bigger = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data-3", "spec": { "sizeGib": 200, "sourceSnapshot": snapshot } }),
        )
        .await;
    assert_eq!(bigger.status, StatusCode::ACCEPTED, "{}", bigger.body);

    // Smaller is the clone not fitting in what it is written into.
    let smaller = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data-4", "spec": { "sizeGib": 50, "sourceSnapshot": snapshot } }),
        )
        .await;
    assert_eq!(smaller.error_code(), "FAILED_PRECONDITION");
    assert_eq!(smaller.field(), "spec.sizeGib");
    assert!(
        smaller.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("at least as big"),
        "{}",
        smaller.body
    );
}

#[tokio::test]
async fn a_volume_comes_from_one_place() {
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;
    let created = h
        .post(&format!("{volume}/snapshots"), json!({ "id": "nightly" }))
        .await;
    let snapshot = created.body["target"].as_str().unwrap().to_string();

    // Not taken yet: there is nothing to clone, and the pool would fail on it
    // one pass later.
    let early = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data-2", "spec": { "sizeGib": 100, "sourceSnapshot": snapshot } }),
        )
        .await;
    assert_eq!(early.error_code(), "FAILED_PRECONDITION");
    assert_eq!(early.field(), "spec.sourceSnapshot");

    h.taken(&snapshot, 100).await;
    let both = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data-3", "spec": {
                "sizeGib": 100,
                "sourceSnapshot": snapshot,
                "sourceImage": "projects/p1/images/sha256-abc",
            } }),
        )
        .await;
    assert_eq!(both.error_code(), "FAILED_PRECONDITION");
    assert!(
        both.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("not from both"),
        "{}",
        both.body
    );
}

#[tokio::test]
async fn a_volume_is_not_restored_in_place() {
    // What an operator reaches for when they mean "restore this". It is
    // refused, and the refusal says what to do instead — because an in-place
    // restore would be a command sitting in a spec, carried out again on every
    // resync, undoing whatever the guest wrote in between.
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;
    let created = h
        .post(&format!("{volume}/snapshots"), json!({ "id": "nightly" }))
        .await;
    let snapshot = created.body["target"].as_str().unwrap().to_string();
    h.taken(&snapshot, 100).await;

    let refused = h
        .patch(&volume, json!({ "spec": { "sourceSnapshot": snapshot } }))
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(refused.field(), "spec.sourceSnapshot");
    let sentence = refused.body["error"]["message"].as_str().unwrap();
    assert!(sentence.contains("in place"), "{sentence}");
    assert!(
        sentence.contains("Create a volume"),
        "the refusal did not say what to do instead: {sentence}"
    );

    // Nothing was written: the volume still says where it came from, which is
    // nowhere.
    assert_eq!(
        h.get(&volume).await.body["spec"]["sourceSnapshot"],
        Value::Null
    );
}

/// Re-pointing a volume at another pool moves no bytes, and what it used to
/// produce was worse than a refusal: the pool holding it stopped matching its
/// own watch filter and let go, the named pool saw a volume another pool still
/// had claimed and declined it, and the volume sat converging on nothing — with
/// no condition, no event and no log line, because every component had done
/// exactly the right thing.
/// A volume a pool cannot hold is refused before it exists.
///
/// Found on a real cell: the pool was an LVM group the operating system had
/// filled, the volume was accepted, and `lvcreate: insufficient free space`
/// repeated for ever in a journal on another machine — an answer, in a place
/// nobody was looking.
#[tokio::test]
async fn a_volume_a_pool_cannot_hold_is_refused_at_the_door() {
    let h = Harness::new();
    h.pool("tight").await;
    // The pool has spoken: 10 GiB of room, 8 already promised.
    let mut p = h.pools().get("pools/tight").await.unwrap().unwrap();
    p.status.backend = "lvm".into();
    p.status.capacity_gib = 10;
    p.status.allocated_gib = 8;
    h.pools()
        .update(&p, &velstra_cloud_model::access::Writer::agent("tight"))
        .await
        .unwrap();

    let refused = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "zu-gross", "spec": { "pool": "tight", "sizeGib": 5 } }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let why = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(why.contains("2 GiB left") && why.contains("5 GiB"), "{why}");
    assert_eq!(refused.body["error"]["field"], "spec.sizeGib");

    // What fits, fits.
    let fits = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "passt", "spec": { "pool": "tight", "sizeGib": 2 } }),
        )
        .await;
    assert_eq!(fits.status, StatusCode::ACCEPTED, "{:?}", fits.body);

    // A pool whose agent has not spoken yet refuses nothing: its zero is
    // "nothing is known", not "no room", and a freshly registered pool must
    // not be unusable until its first heartbeat.
    h.pool("neu").await;
    let unknown = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "blind", "spec": { "pool": "neu", "sizeGib": 100 } }),
        )
        .await;
    assert_eq!(unknown.status, StatusCode::ACCEPTED, "{:?}", unknown.body);
}

#[tokio::test]
async fn a_volume_is_not_moved_between_pools_by_editing_its_pool() {
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;

    let refused = h
        .patch(&volume, json!({ "spec": { "pool": "spinning-rust" } }))
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
    assert_eq!(refused.field(), "spec.pool");
    let sentence = refused.body["error"]["message"].as_str().unwrap();
    assert!(sentence.contains("moves none of them"), "{sentence}");
    assert!(
        sentence.contains("sourceBackup"),
        "the refusal did not say what to do instead: {sentence}"
    );

    // And nothing moved, including the record of where it is.
    assert_ne!(
        h.get(&volume).await.body["spec"]["pool"],
        json!("spinning-rust")
    );
}

/// Writing back the pool it already has is not a change. A client that read an
/// object and is sending part of it back must never be refused for a field it
/// did not touch.
#[tokio::test]
async fn sending_back_the_pool_a_volume_already_has_is_not_a_move() {
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;
    let same = h.get(&volume).await.body["spec"]["pool"]
        .as_str()
        .unwrap()
        .to_string();

    let accepted = h
        .patch(&volume, json!({ "spec": { "pool": same, "sizeGib": 200 } }))
        .await;
    assert_eq!(accepted.status, StatusCode::OK, "{}", accepted.body);
}

#[tokio::test]
async fn a_volume_cannot_be_shrunk_after_it_has_grown() {
    let h = Harness::new();
    h.pool("pool-a").await;
    let volume = h.volume("data-1", 100).await;
    let grown = h
        .patch(&volume, json!({ "spec": { "sizeGib": 200 } }))
        .await;
    assert_eq!(grown.status, StatusCode::OK);

    let refused = h
        .patch(&volume, json!({ "spec": { "sizeGib": 100 } }))
        .await;
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert_eq!(refused.field(), "spec.sizeGib");
    assert_eq!(h.get(&volume).await.body["spec"]["sizeGib"], 200);
}

#[tokio::test]
async fn where_a_volume_came_from_is_history_rather_than_a_control() {
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let created = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data-1", "spec": {
                "sizeGib": 20,
                "pool": "pool-a",
                "sourceImage": "projects/p1/images/sha256-abc",
            } }),
        )
        .await;
    let volume = created.body["target"].as_str().unwrap().to_string();

    let refused = h
        .patch(
            &volume,
            json!({ "spec": { "sourceImage": "projects/p1/images/sha256-def" } }),
        )
        .await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.sourceImage");

    // Sending back what is already there is not a change: a client that read
    // an object and is writing part of it back must not be refused for
    // carrying a field it did not touch.
    let unchanged = h
        .patch(
            &volume,
            json!({ "spec": {
                "sizeGib": 40,
                "sourceImage": "projects/p1/images/sha256-abc",
            } }),
        )
        .await;
    assert_eq!(unchanged.status, StatusCode::OK, "{}", unchanged.body);
    assert_eq!(unchanged.body["spec"]["sizeGib"], json!(40));
}

#[tokio::test]
async fn deleting_a_snapshot_waits_for_the_pool_like_a_volume_does() {
    let h = Harness::new();
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("data-1", 100).await;
    let created = h
        .post(&format!("{volume}/snapshots"), json!({ "id": "nightly" }))
        .await;
    let snapshot = created.body["target"].as_str().unwrap().to_string();

    // The guard a controller puts on before the pool is asked for anything.
    let snapshots = h.snapshots();
    let mut held = snapshots.get(&snapshot).await.unwrap().unwrap();
    held.meta
        .add_finalizer(velstra_cloud_model::resources::POOL_RELEASE_FINALIZER);
    snapshots
        .update(
            &held,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    let deleted = h.send("DELETE", &snapshot, None, &[]).await;
    assert_eq!(deleted.status, StatusCode::ACCEPTED);
    assert_eq!(
        h.get(&snapshot).await.status,
        StatusCode::OK,
        "a deleting copy stopped being readable while the pool still held it"
    );
}

// ---- security groups -----------------------------------------------------

#[tokio::test]
async fn a_security_group_is_an_ordinary_collection() {
    let h = Harness::new();
    let made = h
        .post(
            "projects/p1/security-groups",
            json!({
                "id": "web",
                "spec": { "rules": [{
                    "direction": "ingress",
                    "protocol": "tcp",
                    "ports": { "from": 443, "to": 443 },
                    "remote": { "cidr": "0.0.0.0/0" }
                }] }
            }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);

    let read = h.get("projects/p1/security-groups/web").await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body["spec"]["rules"][0]["protocol"], "tcp");
}

#[tokio::test]
async fn a_rule_that_cannot_mean_what_it_says_is_refused_with_its_index() {
    let h = Harness::new();
    let refused = h
        .post(
            "projects/p1/security-groups",
            json!({
                "id": "bad",
                "spec": { "rules": [
                    {
                        "direction": "ingress",
                        "protocol": "tcp",
                        "ports": { "from": 22, "to": 22 },
                        "remote": { "cidr": "0.0.0.0/0" }
                    },
                    {
                        // A port range on a protocol that has none. Accepting
                        // this would show the operator a narrower rule than the
                        // one in force.
                        "direction": "ingress",
                        "protocol": "icmp",
                        "ports": { "from": 0, "to": 65535 },
                        "remote": { "cidr": "0.0.0.0/0" }
                    }
                ] }
            }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.field(), "spec.rules[1]", "{:?}", refused.body);
}

#[tokio::test]
async fn whether_a_group_is_in_force_is_answered_from_the_ports_that_use_it() {
    let h = Harness::new();
    h.post(
        "projects/p1/security-groups",
        json!({ "id": "web", "spec": { "rules": [] } }),
    )
    .await;

    // Nothing references it yet: vacuously in force, and it says so rather than
    // sitting at "unknown" for ever.
    let alone = h.get("projects/p1/security-groups/web").await;
    assert_eq!(condition(&alone.body, "Applied")["status"], "True");
    assert_eq!(condition(&alone.body, "Applied")["reason"], "InForce");

    // A port names it, and no node carries that port. Not an alarm: nobody is
    // expected to have programmed anything, and saying "pending" here would be
    // an alarm about nothing.
    h.post(
        "projects/p1/ports",
        json!({
            "id": "port-a",
            "spec": {
                "network": "projects/p1/networks/n1",
                "subnet": "projects/p1/subnets/s1",
                "securityGroups": ["projects/p1/security-groups/web"]
            }
        }),
    )
    .await;
    let spare = h.get("projects/p1/security-groups/web").await;
    let applied = condition(&spare.body, "Applied");
    assert_eq!(applied["status"], "True", "{:?}", spare.body);
    assert!(
        applied["message"]
            .as_str()
            .unwrap_or_default()
            .contains("none of them carried"),
        "{applied:?}"
    );

    // A node picks the port up and has not programmed it yet. Two writes, in
    // this order and no other: the port controller assigns it — a node cannot
    // claim what nothing has assigned to it, which is the whole point of the
    // access rule — and only then may the node report on it.
    let ports: TypedStore<PortSpec, PortStatus> =
        TypedStore::new(h.store.clone(), "cell-1", "ports");
    let mut port = ports
        .get("projects/p1/ports/port-a")
        .await
        .unwrap()
        .expect("the port was created above");
    port.spec.node = Some("node-a".into());
    port.meta.generation += 1;
    ports
        .update(&port, &Writer::controller("port"))
        .await
        .unwrap();
    let mut port = ports
        .get("projects/p1/ports/port-a")
        .await
        .unwrap()
        .unwrap();
    port.status.node = Some("node-a".into());
    ports.update(&port, &Writer::agent("node-a")).await.unwrap();

    let pending = h.get("projects/p1/security-groups/web").await;
    let applied = condition(&pending.body, "Applied");
    assert_eq!(applied["status"], "False", "{:?}", pending.body);
    assert_eq!(applied["reason"], "PortsPending");
    assert!(
        applied["message"]
            .as_str()
            .unwrap_or_default()
            .contains("projects/p1/ports/port-a"),
        "the message does not say which port: {applied:?}"
    );
}

#[tokio::test]
async fn a_group_is_status_like_everything_else_and_cannot_be_patched() {
    let h = Harness::new();
    h.post(
        "projects/p1/security-groups",
        json!({ "id": "web", "spec": { "rules": [] } }),
    )
    .await;
    let refused = h
        .patch(
            "projects/p1/security-groups/web",
            json!({ "status": { "observedGeneration": 9 } }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
}

/// One condition out of a document, or `Value::Null` if it is not there.
fn condition(document: &Value, kind: &str) -> Value {
    document["status"]["conditions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|c| c["kind"] == kind)
        .cloned()
        .unwrap_or(Value::Null)
}

// ---- paging ---------------------------------------------------------------

/// The query parameters a client actually sends, spelled the way AIP-158 spells
/// them. The behaviour is proved in `paging.rs`; what is proved here is that the
/// REST surface reaches it, and reaches it under the names a client will use.
#[tokio::test]
async fn a_rest_list_pages_under_the_names_a_client_expects() {
    let both = Harness::new();
    for i in 0..5 {
        both.instance(
            "p1",
            &format!("i{i}"),
            json!({"vcpus": 1, "memoryMib": 512}),
        )
        .await;
    }

    let first = both.get("projects/p1/instances?pageSize=2").await;
    assert_eq!(first.status, StatusCode::OK, "{:?}", first.body);
    assert_eq!(first.body["items"].as_array().unwrap().len(), 2);
    let token = first.body["nextPageToken"]
        .as_str()
        .expect("a short page did not offer a token")
        .to_string();

    let mut seen = 2;
    let mut token = Some(token);
    while let Some(t) = token.take() {
        let next = both
            .get(&format!("projects/p1/instances?pageSize=2&pageToken={t}"))
            .await;
        assert_eq!(next.status, StatusCode::OK, "{:?}", next.body);
        seen += next.body["items"].as_array().unwrap().len();
        token = next.body["nextPageToken"].as_str().map(str::to_string);
    }
    assert_eq!(seen, 5, "the walk lost or repeated objects");
}

#[tokio::test]
async fn a_rest_list_without_paging_is_unchanged() {
    // The contract every client written before paging relies on. A field that
    // appeared on every answer — even empty — would also be a change, so the
    // token is absent rather than "".
    let both = Harness::new();
    both.instance("p1", "i1", json!({"vcpus": 1, "memoryMib": 512}))
        .await;
    let listed = both.get("projects/p1/instances").await;
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.body["items"].as_array().unwrap().len(), 1);
    assert!(
        listed.body.get("nextPageToken").is_none(),
        "an unpaged answer grew a field: {:?}",
        listed.body
    );
}

#[tokio::test]
async fn a_page_size_that_is_not_a_number_is_refused_rather_than_ignored() {
    // Ignoring it hands back the whole cell to a client that believes it asked
    // for twenty — the shape where a load test passes and production does not.
    let both = Harness::new();
    let answer = both.get("projects/p1/instances?pageSize=twenty").await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{:?}", answer.body);
    assert!(
        answer.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("pageSize"),
        "the refusal did not name the parameter: {:?}",
        answer.body
    );
}

#[tokio::test]
async fn a_forged_page_token_is_refused() {
    let both = Harness::new();
    let answer = both
        .get("projects/p1/instances?pageSize=2&pageToken=obviously-not-one")
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{:?}", answer.body);
}

// ---- ceph ----------------------------------------------------------------

/// A cluster naming a disk the node will not give up is refused, with the
/// reason and the field.
///
/// Nothing stands between this disk and being erased *anyway* — the console
/// only offers disks the model accepts, and the deployment refuses again
/// against the node's live inventory before any command runs. What this stands
/// between is an operator and a silence: a hand-written spec naming the wrong
/// disk would otherwise be accepted, and the only sign of the mistake would be
/// a cluster that quietly never finishes.
#[tokio::test]
async fn a_ceph_cluster_naming_a_disk_that_is_not_free_is_refused_with_the_reason() {
    use velstra_cloud_model::ceph::{BlockDevice, DeviceUse};

    let h = Harness::new();
    let node = Resource::new(
        Meta::new(
            ResourceName::parse("nodes/hv-1").unwrap(),
            Placement::new("eu-central", "cell-1"),
        ),
        NodeSpec {
            roles: vec![],
            evacuate: false,
            vcpu_overcommit: 0,
            fence_after_s: 0,
            schedulable: true,
            labels: vec![],
            cpu_baseline: None,
            gateway: false,
            wanted: None,
        },
        NodeStatus {
            // A live machine. Nothing is placed on one that has gone quiet,
            // so a fixture without a heartbeat is a fixture nothing schedules on.
            last_heartbeat: velstra_cloud_model::meta::Timestamp::now(),
            // Like the fixture's other machines: one state directory between
            // them, so what these tests are about is what they say they are
            // about — capacity, an image, a CPU — and not the disk rule.
            shared_state: true,
            shared_state_id: "one-directory".into(),
            vmm: "qemu".into(),
            hypervisor: Some(velstra_cloud_model::hypervisor::NodeHypervisor {
                version: "11.1.2".into(),
                machine_types: vec!["pc-i440fx-11.1".into()],
                ..Default::default()
            }),
            fetching: Vec::new(),
            devices: vec![
                BlockDevice {
                    path: "/dev/sdb".into(),
                    kernel_name: "sdb".into(),
                    size_gib: 512,
                    rotational: false,
                    state: DeviceUse::Filesystem {
                        fstype: "ext4".into(),
                    },
                    ..Default::default()
                },
                BlockDevice {
                    path: "/dev/sdc".into(),
                    kernel_name: "sdc".into(),
                    size_gib: 512,
                    rotational: false,
                    state: DeviceUse::Free,
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    h.nodes()
        .create(
            &node,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .unwrap();

    let answer = h
        .post(
            "ceph-clusters",
            json!({
                "id": "ceph",
                "spec": {
                    "publicNetwork": "10.0.0.0/24",
                    "monitors": ["hv-1"],
                    "osds": [{ "node": "hv-1", "device": "/dev/sdb" }],
                }
            }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{:?}", answer.body);
    // The reason, in the words an operator can act on — "it has an ext4
    // filesystem on it" is the whole of the help. And the field, so a console
    // can point at the row rather than at the form.
    let message = answer.body["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("ext4"), "{message}");
    assert_eq!(answer.field(), "spec.osds[0].device");

    // The empty one is accepted, so the refusal is about the disk and not about
    // the shape of the request.
    let answer = h
        .post(
            "ceph-clusters",
            json!({
                "id": "ceph",
                "spec": {
                    "publicNetwork": "10.0.0.0/24",
                    "monitors": ["hv-1"],
                    "osds": [{ "node": "hv-1", "device": "/dev/sdc" }],
                }
            }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);
}

/// A monitor holds the key to the cluster. So one that runs stays until a new one
/// does, or nobody is left who could add the new ones.
#[tokio::test]
async fn the_monitors_are_not_all_exchanged_at_once() {
    use velstra_cloud_model::{
        ceph::{NODE_STALE_AFTER_MS, NodeCeph},
        meta::Timestamp,
    };

    let long_ago = Timestamp(Timestamp::now().0 - NODE_STALE_AFTER_MS - 1);
    for (running, last_heartbeat, monitors, is_taken) in [
        // Nothing is there yet: the first monitor may be chosen again.
        (&[][..], Timestamp::now(), &["hv-2"][..], true),
        (&["hv-1"], Timestamp::now(), &["hv-2"], false),
        (&["hv-1"], Timestamp::now(), &["hv-1", "hv-2"], true),
        (&["hv-1"], Timestamp::now(), &["hv-2", "hv-3"], false),
        (&["hv-1", "hv-2"], Timestamp::now(), &["hv-2"], true),
        // It is one of the cluster by its own word only.
        (&["hv-9"], Timestamp::now(), &["hv-2"], true),
        // It is gone and will not add anybody.
        (&["hv-1"], long_ago, &["hv-2"], true),
    ] {
        let h = Harness::new();
        let spec = json!({ "publicNetwork": "10.0.0.0/24", "monitors": ["hv-1"] });
        let body = json!({ "id": "ceph", "spec": spec });
        let made = h.post("ceph-clusters", body).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
        for node in running {
            let ceph = NodeCeph {
                installed: true,
                monitor: true,
                ..Default::default()
            };
            let name = ResourceName::parse(&format!("nodes/{node}")).unwrap();
            let node = Resource::new(
                Meta::new(name, Placement::new("eu-central", "cell-1")),
                NodeSpec::default(),
                NodeStatus {
                    last_heartbeat,
                    ceph: Some(ceph),
                    ..Default::default()
                },
            );
            let writer = velstra_cloud_model::access::Writer::controller("test");
            h.nodes().create(&node, &writer).await.unwrap();
        }
        let change = json!({ "spec": { "monitors": monitors } });
        let answer = h.patch("ceph-clusters/ceph", change).await;
        let case = format!("{running:?} to {monitors:?}: {:?}", answer.body);
        assert_eq!(answer.status.is_success(), is_taken, "{case}");
        if !is_taken {
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{case}");
            assert_eq!(answer.field(), "spec.monitors", "{case}");
            let message = answer.body["error"]["message"].as_str().unwrap();
            assert!(message.contains("hv-1"), "{case}");
        }
        // What does not touch them is no matter of theirs.
        let change = json!({ "spec": { "paused": true } });
        let answer = h.patch("ceph-clusters/ceph", change).await;
        assert!(answer.status.is_success(), "{:?}", answer.body);
    }
}

/// A disk on a machine that has not reported yet is not refused.
///
/// "I cannot see it" is not "it is not free". Refusing a cluster because a node
/// is still booting would be wrong about the one thing this check is for, and
/// would make the platform's answer depend on the order somebody did things in.
#[tokio::test]
async fn a_disk_on_a_node_that_has_not_reported_is_not_refused() {
    let h = Harness::new();
    let answer = h
        .post(
            "ceph-clusters",
            json!({
                "id": "ceph",
                "spec": {
                    "publicNetwork": "10.0.0.0/24",
                    "monitors": ["hv-1"],
                    "osds": [{ "node": "hv-1", "device": "/dev/sdb" }],
                }
            }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);
}

// ---- images --------------------------------------------------------------

/// An image carrying a signature on a project that trusts no keys is refused.
///
/// The field was once refused outright, because nothing read it while the
/// console showed a column headed *Signed* — so anybody could paste anything
/// and the platform reported at a glance that the image was signed. It is
/// verified now, and this is the remaining case where it cannot be: a project
/// that names no publishers has nothing to check against, and an unverifiable
/// claim is the state the field was refused for.

#[tokio::test]
async fn an_image_carrying_a_signature_nothing_can_check_is_refused() {
    let h = Harness::new();
    let answer = h
        .post(
            "projects/p1/images",
            json!({
                "id": "sha256-abc",
                "spec": {
                    "digest": "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                    "format": "Raw",
                    "sizeBytes": 1024,
                    "sourceUrl": "https://example.invalid/alpine.img",
                    "signature": "MEUCIQD-not-checked-by-anything"
                }
            }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{:?}", answer.body);
    assert_eq!(answer.field(), "spec.signature");
    let message = answer.body["error"]["message"].as_str().unwrap_or_default();
    // This harness names no signing key, so the refusal is the "cannot be
    // checked here" one; `tests/signatures.rs` covers a cell that has keys.
    assert!(
        message.contains("--image-signing-key"),
        "the refusal did not say why: {message}"
    );

    // The same image without one is accepted, so the refusal is about the
    // claim and not about the shape of the request.
    let answer = h
        .post(
            "projects/p1/images",
            json!({
                "id": "sha256-abc",
                "spec": {
                    "digest": "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                    "format": "Raw",
                    "sizeBytes": 1024,
                    "sourceUrl": "https://example.invalid/alpine.img"
                }
            }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);

    // And an explicitly empty one is not a claim: a client echoing back an
    // object it read must not be told off for a field it did not touch.
    let answer = h
        .post(
            "projects/p1/images",
            json!({
                "id": "sha256-def",
                "spec": {
                    "digest": "sha256:cb8379ac2098aa165029e3938a51da0bcecfc008fd6795f401178647f96c5b34",
                    "format": "Raw",
                    "sizeBytes": 1024,
                    "sourceUrl": "https://example.invalid/other.img",
                    "signature": ""
                }
            }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);
}

/// Keeping a group apart can be a rule or a wish, and so can keeping it
/// together. Both are right answers to different questions.
#[tokio::test]
async fn a_guest_can_ask_to_be_near_its_group_and_be_told_where_the_group_is() {
    let h = Harness::new();
    two_nodes(&h).await;

    // One guest of the group, already placed by the fixture's own scheduler
    // path — read back rather than assumed.
    let first = h
        .instance(
            "p1",
            "web-1",
            json!({ "vcpus": 1, "memory_mib": 512,
                    "placement_policy": { "affinity_group": "checkout" } }),
        )
        .await;
    let placed = h.get(&first).await;
    assert_eq!(placed.status, StatusCode::OK, "{:?}", placed.body);

    // A second, too large for any machine, asking to be with the first. The
    // rejection names where the group is rather than answering "no valid host".
    let second = h
        .instance(
            "p1",
            "cache-1",
            json!({ "vcpus": 1, "memory_mib": 99999,
                    "placement_policy": { "affinity_group": "checkout" } }),
        )
        .await;
    let why = h.get(&format!("{second}:explainPlacement")).await;
    assert_eq!(why.status, StatusCode::OK, "{:?}", why.body);
    let rejected = why.body["rejected"].as_array().unwrap();
    assert!(!rejected.is_empty(), "nothing was even considered");

    // A wish rather than a rule places it anyway, given room.
    let loose = h
        .instance(
            "p1",
            "cache-2",
            json!({ "vcpus": 1, "memory_mib": 512,
                    "placement_policy": {
                        "affinity_group": "checkout",
                        "affinity": "Preferred",
                    } }),
        )
        .await;
    let answer = h.get(&format!("{loose}:explainPlacement")).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    assert!(
        !answer.body["placed"].is_null(),
        "a preferred affinity refused a placement it should have taken: {:?}",
        answer.body
    );

    // And an unreadable strength is not invented: it reads as `Required`,
    // which is the value the field has when nobody set it.
    let typo = h
        .post(
            "projects/p1/instances",
            json!({ "id": "cache-3", "spec": { "vcpus": 1, "memory_mib": 512,
                    "placement_policy": { "affinity_group": "checkout", "affinity": "prefered" } } }),
        )
        .await;
    assert_ne!(
        typo.status,
        StatusCode::ACCEPTED,
        "a misspelled strength was accepted and silently read as something: {:?}",
        typo.body
    );
}

/// The address the guest actually holds, end to end through the API: which
/// network it may come from, who may declare one, who announces it, and what
/// the guest is told to configure.
#[tokio::test]
async fn a_routed_public_address_is_the_guests_own_and_says_where_it_is_announced() {
    let h = Harness::new();
    two_nodes(&h).await;

    // A tenant range, and a real one. The difference is a flag only an
    // operator may set.
    for (id, external, vni) in [("tenant", false, 5001u32), ("public", true, 5002)] {
        let made = h
            .post(
                "projects/p1/networks",
                json!({ "id": id, "spec": { "vni": vni, "mtu": 1450, "external": external }}),
            )
            .await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    }
    h.post(
        "projects/p1/subnets",
        json!({ "id": "tenant", "spec": {
            "network": "projects/p1/networks/tenant",
            "cidr": "10.20.0.0/24", "gateway": "10.20.0.1", "dns": [], "reserved": [],
        }}),
    )
    .await;
    h.post(
        "projects/p1/subnets",
        json!({ "id": "public", "spec": {
            "network": "projects/p1/networks/public",
            "cidr": "203.0.113.0/24", "gateway": "203.0.113.1", "dns": [], "reserved": [],
        }}),
    )
    .await;

    // A routed address from a tenant range is refused, in words that say why
    // it could never work.
    let inside = h
        .post(
            "projects/p1/floatingips",
            json!({ "id": "wrong", "spec": {
                "subnet": "projects/p1/subnets/tenant", "delivery": "Routed",
            }}),
        )
        .await;
    assert_eq!(inside.status, StatusCode::BAD_REQUEST, "{:?}", inside.body);
    let said = inside.body["error"]["message"].as_str().unwrap_or_default();
    assert!(said.contains("real nowhere"), "{said}");

    // From the external one, announced from the host holding the guest.
    let made = h
        .post(
            "projects/p1/floatingips",
            json!({ "id": "web", "spec": {
                "subnet": "projects/p1/subnets/public",
                "delivery": "Routed", "announce": "FromHost",
                "address": "203.0.113.7",
            }}),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);

    let reach = h.get("projects/p1/floatingips/web:explainReach").await;
    assert_eq!(reach.status, StatusCode::OK, "{:?}", reach.body);
    assert_eq!(reach.body["delivery"], json!("Routed"));
    assert_eq!(reach.body["external"], json!(true));
    // Bound to nothing yet, which is a held address and not a fault — and the
    // answer says which of the four reasons it is.
    assert_eq!(reach.body["announced"]["from"], json!(null));
    assert!(
        reach.body["announced"]["why"]
            .as_str()
            .unwrap_or_default()
            .contains("held for later"),
        "{:?}",
        reach.body["announced"]
    );

    // What the guest must have: a host route through a next hop in no subnet,
    // and the default route through it.
    let guest = &reach.body["guest"];
    assert_eq!(guest["address"], json!("203.0.113.7/32"));
    assert_eq!(guest["via"], json!("169.254.1.1"));
    assert_eq!(guest["onLink"], json!(true));
    assert_eq!(guest["defaultRoute"], json!(true));
}

/// Announcing from a gateway in a cell that has none is refused where it is
/// asked for, and the refusal names both ways out.
#[tokio::test]
async fn a_gateway_announcement_in_a_cell_with_no_gateway_is_refused() {
    let h = Harness::new();
    two_nodes(&h).await;
    h.post(
        "projects/p1/networks",
        json!({ "id": "public", "spec": { "vni": 5002, "mtu": 1450, "external": true }}),
    )
    .await;
    h.post(
        "projects/p1/subnets",
        json!({ "id": "public", "spec": {
            "network": "projects/p1/networks/public",
            "cidr": "203.0.113.0/24", "gateway": "203.0.113.1", "dns": [], "reserved": [],
        }}),
    )
    .await;
    let port = h
        .post(
            "projects/p1/ports",
            json!({ "id": "pt1", "spec": {
                "network": "projects/p1/networks/public",
                "subnet": "projects/p1/subnets/public",
            }}),
        )
        .await;
    assert_eq!(port.status, StatusCode::ACCEPTED, "{:?}", port.body);

    let asked = h
        .post(
            "projects/p1/floatingips",
            json!({ "id": "web", "spec": {
                "subnet": "projects/p1/subnets/public",
                "port": "projects/p1/ports/pt1",
                "delivery": "Routed", "announce": "FromGateway",
            }}),
        )
        .await;
    assert_eq!(asked.status, StatusCode::BAD_REQUEST, "{:?}", asked.body);
    let said = asked.body["error"]["message"].as_str().unwrap_or_default();
    assert!(said.contains("Mark one"), "{said}");
    assert!(said.contains("peer with the network above"), "{said}");
}

/// A place copies are kept, created the way an operator creates one — and the
/// spelling of `kind`, which is the one thing about this object somebody typing
/// JSON gets wrong.
///
/// `directory`, lowercase. It reads as an odd exception beside `Running` and
/// `Stopped`, and it is: the enum is kebab-cased, and a contract that is silent
/// about which convention a field follows is one people guess at. The refusal
/// at least says both spellings.
#[tokio::test]
async fn a_backup_target_is_created_with_the_fields_the_contract_names() {
    let h = Harness::new();
    let answer = h
        .post(
            "backup-targets",
            json!({ "id": "archive", "spec": {
                "kind": "directory", "path": "/srv/archive", "accepting": true,
            }}),
        )
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);

    // And the guess, refused in a sentence that names what was expected.
    let wrong = h
        .post(
            "backup-targets",
            json!({ "id": "other", "spec": { "kind": "Directory", "path": "/srv/other" }}),
        )
        .await;
    assert_eq!(wrong.status, StatusCode::BAD_REQUEST, "{:?}", wrong.body);
    let said = wrong.body["error"]["message"].as_str().unwrap_or_default();
    assert!(said.contains("expected `directory`"), "{said}");
}

/// One tenant in a loop does not take the write path from everybody else — and
/// the refusal says exactly how long to wait, so a client that reads it stops
/// spinning.
#[tokio::test]
async fn a_caller_writing_in_a_loop_is_slowed_down_and_told_for_how_long() {
    let h = Harness::with_write_rate(velstra_cloud_model::limit::Rate {
        per_second: 2,
        burst: 4,
    });
    h.post("projects", json!({ "id": "p1", "spec": { "quota": {} } }))
        .await;

    // The burst is real work somebody may legitimately do at once, minus the
    // project above.
    let mut refused = None;
    for i in 0..12 {
        let answer = h
            .post(
                "projects/p1/instances",
                json!({ "id": format!("i{i}"), "spec": { "vcpus": 1, "memory_mib": 512 } }),
            )
            .await;
        if answer.status == StatusCode::TOO_MANY_REQUESTS {
            refused = Some(answer);
            break;
        }
    }
    let refused = refused.expect("a caller writing as fast as it could was never slowed down");
    assert_eq!(
        refused.error_code(),
        "RESOURCE_EXHAUSTED",
        "{:?}",
        refused.body
    );
    let said = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(said.contains("Try again in"), "{said}");
    // The header, because that is what a client library reads — and at least
    // one second, so a client that obeys it to the letter is never turned away
    // twice for the same reason.
    let after = refused
        .header("retry-after")
        .expect("a rate limit says when to come back");
    assert!(after.parse::<u64>().is_ok_and(|s| s >= 1), "{after}");

    // Reads are not counted. A caller reading in a loop is only slowing
    // themselves down, and a limiter that refused them would make a console
    // that polls look broken.
    for _ in 0..20 {
        let read = h.get("projects/p1/instances").await;
        assert_eq!(read.status, StatusCode::OK, "a read was rate limited");
    }
}

/// Sharing a processor is a trade an operator makes on purpose; sharing memory
/// is not that trade, and there is deliberately no ratio for it.
#[tokio::test]
async fn a_node_can_be_told_to_share_its_cores_but_never_its_memory() {
    let h = Harness::new();
    two_nodes(&h).await;

    let ok = h
        .patch("nodes/node-a", json!({ "spec": { "vcpuOvercommit": 4 } }))
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);

    // The cell now offers more processor than it has silicon, and says both
    // numbers: one without the other reads as though it had grown a processor.
    let room = h.get("nodes:explainCapacity").await;
    assert_eq!(room.status, StatusCode::OK, "{:?}", room.body);
    let cores = room.body["total"]["vcpus"].as_u64().unwrap();
    let offered = room.body["offeredVcpus"].as_u64().unwrap();
    assert!(
        offered > cores,
        "the ratio did not reach the capacity report: {offered} of {cores}"
    );

    // And a ratio past the point where it stops being a trade is refused with
    // the reason, rather than accepted as a way of hiding that a cell is full.
    let absurd = h
        .patch("nodes/node-a", json!({ "spec": { "vcpuOvercommit": 500 } }))
        .await;
    assert_eq!(absurd.status, StatusCode::BAD_REQUEST, "{:?}", absurd.body);
    let said = absurd.body["error"]["message"].as_str().unwrap_or_default();
    assert!(said.contains("hiding that the cell is full"), "{said}");

    // There is no memory ratio to set, and a body inventing one is refused as
    // an unknown field rather than quietly ignored.
    let memory = h
        .patch("nodes/node-a", json!({ "spec": { "memoryOvercommit": 2 } }))
        .await;
    assert_ne!(
        memory.status,
        StatusCode::OK,
        "a memory ratio was accepted: {:?}",
        memory.body
    );
}

/// "What has happened to this guest" — the question every console user has and
/// no listing answered.
#[tokio::test]
async fn the_records_about_one_object_can_be_asked_for_without_reading_the_cell() {
    let h = Harness::new();
    let one = h.instance("p1", "i1", json!({ "vcpus": 2 })).await;
    let other = h.instance("p1", "i2", json!({ "vcpus": 2 })).await;

    let all = h.get("projects/p1/operations").await;
    assert_eq!(all.status, StatusCode::OK, "{:?}", all.body);
    assert!(
        all.body["items"].as_array().unwrap().len() >= 2,
        "the fixture produced no operations to narrow"
    );

    let mine = h.get(&format!("projects/p1/operations?target={one}")).await;
    assert_eq!(mine.status, StatusCode::OK, "{:?}", mine.body);
    let items = mine.body["items"].as_array().unwrap();
    assert!(
        !items.is_empty(),
        "the object's own history came back empty"
    );
    assert!(
        items.iter().all(|o| o["spec"]["target"] == json!(one)),
        "somebody else's history came back: {items:?}"
    );
    assert!(
        !items.iter().any(|o| o["spec"]["target"] == json!(other)),
        "the filter let another object's records through"
    );

    // A selector that matches nothing is an empty list, not an error: "nothing
    // has happened to it" is an answer.
    let none = h
        .get("projects/p1/operations?target=projects/p1/instances/never")
        .await;
    assert_eq!(none.status, StatusCode::OK, "{:?}", none.body);
    assert_eq!(none.body["items"], json!([]));

    // And a collection that carries no target says so, rather than answering
    // with the whole cell as though the filter had been applied.
    let wrong = h.get(&format!("projects/p1/instances?target={one}")).await;
    assert_eq!(wrong.status, StatusCode::BAD_REQUEST, "{:?}", wrong.body);
}

/// What a project has left and what it can actually start — and which of the
/// two is standing in the way, which is the whole reason both halves are in one
/// answer.
#[tokio::test]
async fn a_projects_allowance_says_whether_the_quota_or_the_cell_is_in_the_way() {
    let h = Harness::new();
    two_nodes(&h).await;
    let created = h
        .post(
            "projects",
            json!({ "id": "p1", "spec": { "quota": { "instances": 10, "vcpus": 40 } } }),
        )
        .await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{:?}", created.body);

    let answer = h.get("projects/p1:explainQuota").await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);

    // Every dimension, in a fixed order, whether or not it is in use: a page
    // that showed only the interesting ones would rearrange itself between two
    // reads of the same screen.
    let dims = answer.body["dimensions"].as_array().unwrap();
    assert_eq!(dims.len(), 12, "{dims:?}");
    assert_eq!(dims[0]["name"], json!("instances"));
    for expected in [
        "devices",
        "snapshots",
        "snapshotGib",
        "backups",
        "backupGib",
    ] {
        assert!(
            dims.iter().any(|d| d["name"] == json!(expected)),
            "{expected} is not on the allowance"
        );
    }

    // Nobody set a memory quota, so `left` is null rather than zero — the two
    // are different answers and a screen must not render one as the other.
    let memory = dims
        .iter()
        .find(|d| d["name"] == json!("memoryMib"))
        .unwrap();
    assert_eq!(memory["unlimited"], json!(true), "{memory:?}");
    assert_eq!(memory["left"], json!(null), "{memory:?}");
    assert_eq!(memory["exhausted"], json!(false), "{memory:?}");

    // The fixture's nodes are 16 GiB each and nothing caps memory, so the
    // machines are what is in the way — and the answer says so rather than
    // sending this tenant to ask for allowance they already have without bound.
    let most = &answer.body["largestStartable"];
    assert_eq!(most["memoryLimitedBy"], json!("cell"), "{most:?}");
    assert_eq!(most["none"], json!(false), "{most:?}");

    // And a machine out of service does not lend its memory to that promise.
    let now = velstra_cloud_model::meta::Timestamp::now().0;
    for id in ["node-a", "node-b", "node-tiny"] {
        let answer = h
            .post(
                "maintenance-windows",
                json!({ "id": format!("out-{id}"), "spec": {
                    "node": id, "startsAt": now - 60_000, "minutes": 60, "drain": false,
                }}),
            )
            .await;
        assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);
    }
    let answer = h.get("projects/p1:explainQuota").await;
    let most = &answer.body["largestStartable"];
    assert_eq!(
        most["none"],
        json!(true),
        "a cell with every machine out of service still promised a guest: {most:?}"
    );
}

/// A window is a declaration, and the four ways of declaring a meaningless one
/// are refused at the door — because all four are knowable then, and the
/// alternative is finding out at three in the morning.
#[tokio::test]
async fn a_maintenance_window_that_could_never_take_effect_is_refused() {
    let h = Harness::new();
    two_nodes(&h).await;
    let hour = 3_600_000u64;
    let now = velstra_cloud_model::meta::Timestamp::now().0;

    let declare = |id: &str, node: &str, starts: u64, minutes: u64| {
        json!({ "id": id, "spec": {
            "node": node, "startsAt": starts, "minutes": minutes, "drain": false,
        }})
    };

    // Zero minutes: it would sit in the list looking like a plan.
    let answer = h
        .post(
            "maintenance-windows",
            declare("nothing", "node-a", now + hour, 0),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{:?}", answer.body);

    // Already over. Declared for last night by somebody in the wrong timezone.
    let answer = h
        .post(
            "maintenance-windows",
            declare("gone", "node-a", now - 2 * hour, 30),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{:?}", answer.body);

    // A start in the past is *accepted*: work that has already begun is a true
    // thing to declare, and refusing it teaches people to lie about the time.
    let answer = h
        .post(
            "maintenance-windows",
            declare("started", "node-a", now - 600_000, 60),
        )
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);

    // And a second window over the same node and the same hour is two answers
    // to one question, so it is refused by name.
    let answer = h
        .post("maintenance-windows", declare("again", "node-a", now, 60))
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{:?}", answer.body);
    let said = answer.body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        said.contains("started"),
        "the refusal did not name which one: {said}"
    );

    // The same hour on another machine is the ordinary case, not a conflict.
    let answer = h
        .post(
            "maintenance-windows",
            declare("elsewhere", "node-b", now, 60),
        )
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);
}

/// What an open window costs, answered before anybody commits to it — and the
/// node stops being a candidate for new work while it is open.
#[tokio::test]
async fn a_node_in_an_open_window_is_explained_and_no_longer_placed_on() {
    let h = Harness::new();
    two_nodes(&h).await;
    let now = velstra_cloud_model::meta::Timestamp::now().0;

    // node-b is out for the next hour, with the operator's own words on it.
    let answer = h
        .post(
            "maintenance-windows",
            json!({ "id": "dimm-swap", "spec": {
                "node": "node-b",
                "startsAt": now - 600_000,
                "minutes": 60,
                "drain": false,
                "note": "swapping the failed DIMM in slot 3",
            }}),
        )
        .await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{:?}", answer.body);

    let answer = h.get("nodes/node-b:explainMaintenance").await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    assert_eq!(
        answer.body["open"]["window"],
        json!("maintenance-windows/dimm-swap")
    );
    assert_eq!(answer.body["open"]["drain"], json!(false));
    // Nothing is being asked to leave: that is what `drain: false` means, and
    // a console reading this must not warn about a fleet that is staying put.
    assert_eq!(answer.body["draining"], json!(false));
    assert_eq!(answer.body["willMove"], json!([]));

    // A machine nobody scheduled anything for says so plainly rather than
    // answering with an error.
    let answer = h.get("nodes/node-a:explainMaintenance").await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    assert_eq!(answer.body["open"], json!(null));
    assert_eq!(answer.body["next"], json!(null));

    // And placement now refuses it, in the operator's own words rather than
    // as "no valid host". Sized past node-a on purpose: a guest that fits
    // somewhere is simply placed, and the rejection chain is only written when
    // nothing took it.
    let name = h
        .instance("p1", "big", json!({ "vcpus": 2, "memory_mib": 99999 }))
        .await;
    let answer = h.get(&format!("{name}:explainPlacement")).await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    let rejected = answer.body["rejected"].as_array().unwrap();
    let out = rejected
        .iter()
        .find(|r| r["node"] == json!("node-b"))
        .unwrap_or_else(|| panic!("node-b was not even considered: {rejected:?}"));
    assert_eq!(out["why"], json!("InMaintenance"));
    let detail = out["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("DIMM"), "{detail}");
    // Relative, because this is read hours after it was written.
    assert!(detail.contains("another"), "{detail}");
}

/// The fleet's CPU report, against the scenario it exists for: a cell that was
/// baselined, then had a machine added that stands outside the aggregate.
#[tokio::test]
async fn the_cpu_report_names_the_stray_node_and_says_whether_it_can_join() {
    let h = Harness::new();
    two_nodes(&h).await;

    // node-a and node-b are the fixture's identical machines. Give them a
    // declared baseline, and add a third that presents its own processor.
    for id in ["node-a", "node-b"] {
        let key = velstra_cloud_store::key_for("cell-1", "nodes", &format!("nodes/{id}"));
        let raw = h.store.get(&key).await.unwrap().unwrap();
        let mut node: velstra_cloud_model::resources::Node =
            serde_json::from_slice(&raw.value).unwrap();
        node.spec.cpu_baseline = Some(velstra_cloud_model::cpu::CpuLevel::V2);
        let cpu = node.status.cpu.as_mut().unwrap();
        cpu.presents = "x86-64-v2".into();
        cpu.presented_flags = velstra_cloud_model::cpu::CpuLevel::V2.flags();
        h.store
            .put(
                &key,
                serde_json::to_vec(&node).unwrap(),
                velstra_cloud_store::Expect::Revision(raw.revision),
            )
            .await
            .unwrap();
    }

    let answer = h.get("nodes:explainCpu").await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);

    // Two identical baselined machines: one domain, and it can be baselined.
    let domains = answer.body["domains"].as_array().unwrap();
    assert_eq!(domains.len(), 1, "{domains:?}");
    assert_eq!(domains[0]["level"], json!("x86-64-v2"));
    assert_eq!(domains[0]["canBaseline"], json!(true));

    // Nothing is pending: no guest has been started against the new baseline
    // and none is running with a different one.
    assert_eq!(answer.body["pendingAdoption"], json!([]));

    // And a uniform fleet says so rather than answering with silence, which
    // reads the same as a broken report.
    let advice = answer.body["advice"].as_array().unwrap();
    assert!(
        advice.iter().any(|a| a["kind"] == "AlreadyUniform"),
        "{advice:?}"
    );
}

/// Declaring a baseline a machine cannot reach is refused at the door, with
/// the shortfall named.
#[tokio::test]
async fn a_baseline_a_node_cannot_reach_is_refused_before_it_is_declared() {
    let h = Harness::new();
    two_nodes(&h).await;

    // The fixture's nodes are x86-64-v2. Ask for v3.
    let answer = h
        .patch(
            "nodes/node-a",
            json!({ "spec": { "cpuBaseline": "x86-64-v3" } }),
        )
        .await;
    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{:?}", answer.body);
    let message = answer.body["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("cannot present x86-64-v3") && message.contains("avx2"),
        "the refusal does not name what the machine is short of: {message}"
    );
    assert_eq!(answer.body["error"]["field"], json!("spec.cpuBaseline"));

    // The level it *can* reach is accepted.
    let ok = h
        .patch(
            "nodes/node-a",
            json!({ "spec": { "cpuBaseline": "x86-64-v2" } }),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);
}

/// A backup into the volume's own pool is refused, and the reason says why it
/// would not have been a backup.
///
/// The one rule the collection exists for. A copy beside the original is lost
/// with the pool it is in — which is the single failure anybody buys a backup
/// to survive — so a platform that accepted it would be selling a promise it
/// does not keep, and the operator would find out at the worst moment there is.
#[tokio::test]
async fn a_backup_into_the_volumes_own_pool_is_refused_with_the_reason() {
    for declared_directory in [false, true] {
        let h = Harness::new();

        // A pool, a volume in it, and a target pointed at that same pool's path.
        // The pool publishes where it is, which is how the API can tell — a flag on
        // the target would be a claim, and this has to be a fact.
        let mut pool: velstra_cloud_model::resources::Pool = Resource::new(
            Meta::new(
                ResourceName::parse("pools/fast").unwrap(),
                Placement::new("eu-central", "cell-1"),
            ),
            velstra_cloud_model::resources::PoolSpec {
                scope: Default::default(),
                backend: Default::default(),
                backend_target: String::new(),
                thin_pool: String::new(),
                accepting: true,
                node: String::new(),
                labels: vec![],
                projects: vec![],
                volume_ceiling: Default::default(),
            },
            velstra_cloud_model::resources::PoolStatus {
                backend: "directory".into(),
                ..Default::default()
            },
        );
        if declared_directory {
            pool.spec.backend = velstra_cloud_model::resources::PoolBackend::Directory;
            pool.spec.scope = velstra_cloud_model::resources::PoolScope::Machine;
            pool.spec.node = "node-a".into();
            pool.spec.backend_target = "/srv/pool-fast".into();
        } else {
            velstra_cloud_model::meta::set_condition(
                &mut pool.status.conditions,
                velstra_cloud_model::meta::Condition::new(
                    "Located",
                    velstra_cloud_model::meta::ConditionStatus::True,
                    "PathIs",
                    "/srv/pool-fast",
                    1,
                ),
            );
        }
        h.pools().create(&pool, &writer()).await.unwrap();

        let volume: velstra_cloud_model::resources::Volume = Resource::new(
            Meta::new(
                ResourceName::parse("projects/p1/volumes/data-1").unwrap(),
                Placement::new("eu-central", "cell-1"),
            ),
            velstra_cloud_model::resources::VolumeSpec {
                source_backup: None,
                size_gib: 40,
                pool: "fast".into(),
                encryption_key: None,
                source_image: None,
                source_snapshot: None,
                limits: Default::default(),
            },
            Default::default(),
        );
        h.volumes().create(&volume, &writer()).await.unwrap();

        for (id, path) in [
            ("same-pool", "/srv/pool-fast"),
            ("nested-pool", "/srv/pool-fast/backups"),
            ("alias-pool", "/srv/staging/../pool-fast/copies"),
            ("elsewhere", "/srv/backups"),
        ] {
            let t: velstra_cloud_model::resources::BackupTarget = Resource::new(
                Meta::new(
                    ResourceName::parse(&format!("backup-targets/{id}")).unwrap(),
                    Placement::new("eu-central", "cell-1"),
                ),
                velstra_cloud_model::backup::BackupTargetSpec {
                    kind: velstra_cloud_model::backup::TargetKind::Directory,
                    path: path.into(),
                    accepting: true,
                    agent: String::new(),
                    verify_every_hours: 0,
                },
                velstra_cloud_model::backup::BackupTargetStatus {
                    writable: Some(true),
                    ..Default::default()
                },
            );
            h.backup_targets().create(&t, &writer()).await.unwrap();
        }

        let refused = h
            .post(
                "projects/p1/backups",
                json!({ "meta": { "name": "projects/p1/backups/b1" },
                    "spec": { "volume": "projects/p1/volumes/data-1",
                              "target": "backup-targets/same-pool" } }),
            )
            .await;
        assert_eq!(
            refused.status,
            StatusCode::BAD_REQUEST,
            "{:?}",
            refused.body
        );
        let message = refused.body["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("lost with the pool"),
            "the refusal does not say why it would not be a backup: {message}"
        );
        assert_eq!(refused.body["error"]["field"], json!("spec.target"));

        for target in ["nested-pool", "alias-pool"] {
            let refused = h.post("projects/p1/backups", json!({
                "id": target, "spec": {"volume": "projects/p1/volumes/data-1", "target": format!("backup-targets/{target}")}
            })).await;
            assert_eq!(
                refused.status,
                StatusCode::BAD_REQUEST,
                "{:?}",
                refused.body
            );
        }

        let unsafe_schedule = h
            .post(
                "projects/p1/backup-schedules",
                json!({"id": "daily", "spec": {
                    "volume": "projects/p1/volumes/data-1", "target": "backup-targets/same-pool"
                }}),
            )
            .await;
        assert_eq!(unsafe_schedule.error_code(), "FAILED_PRECONDITION");
        let automatic = h
            .post(
                "projects/p1/backup-schedules",
                json!({"id": "safe", "spec": {
                    "volume": "projects/p1/volumes/data-1"
                }}),
            )
            .await;
        assert_eq!(
            automatic.status,
            StatusCode::ACCEPTED,
            "{:?}",
            automatic.body
        );
        assert_eq!(
            h.get("projects/p1/backup-schedules/safe").await.body["spec"]["target"],
            "backup-targets/elsewhere"
        );

        // A target somewhere else is the ordinary case, and the pool holding the
        // source is filled in — without it the object is assigned to nobody and no
        // agent could ever claim it.
        let made = h
            .post(
                "projects/p1/backups",
                json!({ "meta": { "name": "projects/p1/backups/b2" },
                    "spec": { "volume": "projects/p1/volumes/data-1",
                              "target": "backup-targets/elsewhere" } }),
            )
            .await;
        // Accepted, with an operation naming what it will become — this API's
        // shape for every create.
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
        let target = made.body["target"].as_str().unwrap();

        let read = h.get(target).await;
        assert_eq!(read.status, StatusCode::OK, "{:?}", read.body);
        assert_eq!(
            read.body["spec"]["pool"],
            json!("fast"),
            "the pool holding the source was not filled in, so no agent could ever claim this copy"
        );
    }
}

/// A list can be narrowed by label, and clearing the filter shows everything
/// again.
///
/// The second half is the one worth pinning: an empty selector that matched
/// nothing would make a cleared filter box read as "nothing here" instead of
/// "no filter", which is how somebody concludes their guests are gone.
#[tokio::test]
async fn a_list_is_narrowed_by_label_and_an_empty_selector_narrows_nothing() {
    let h = Harness::new();

    for (id, env) in [("web-1", "prod"), ("web-2", "prod"), ("db-1", "staging")] {
        let made = h
            .post(
                "projects/p1/networks",
                json!({ "meta": { "name": format!("projects/p1/networks/{id}"),
                                  "labels": { "env": env } },
                        "spec": { "mtu": 1500 } }),
            )
            .await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    }

    let ids = |answer: &Answer| -> Vec<String> {
        let mut out: Vec<String> = answer.body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                i["meta"]["name"]
                    .as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect();
        out.sort();
        out
    };

    let all = h.get("projects/p1/networks").await;
    assert_eq!(ids(&all), ["db-1", "web-1", "web-2"]);

    let prod = h.get("projects/p1/networks?labels=env=prod").await;
    assert_eq!(ids(&prod), ["web-1", "web-2"]);

    // A bare key asks whether the label is there at all.
    let tagged = h.get("projects/p1/networks?labels=env").await;
    assert_eq!(ids(&tagged), ["db-1", "web-1", "web-2"]);

    // Nothing matching is an empty list, not an error: "no networks are tagged
    // that" is an answer, and refusing would make a typo look like a broken
    // endpoint.
    let none = h.get("projects/p1/networks?labels=env=nowhere").await;
    assert_eq!(none.status, StatusCode::OK);
    assert!(ids(&none).is_empty());

    // And cleared shows everything again.
    let cleared = h.get("projects/p1/networks?labels=").await;
    assert_eq!(ids(&cleared), ["db-1", "web-1", "web-2"]);
}

/// Resizing a running guest is said out loud instead of reading as applied.
///
/// The failure this pins is one this platform shipped, and it is the shape that
/// costs most: everything agreed. The spec said eight vCPUs, the agent had
/// genuinely handled the change so `observedGeneration` caught up, `Ready` was
/// true — and the guest went on running on two. There was no screen anywhere
/// that disagreed, which is why nobody found it by looking.
#[tokio::test]
async fn a_running_guest_says_what_it_will_only_get_when_it_restarts() {
    let h = Harness::new();
    two_nodes(&h).await;
    let name = running_guest(&h).await;

    // An agent reports what the guest is actually running on — the half that
    // already existed.
    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut running = instances.get(&name).await.unwrap().unwrap();
    running.status.running_size = Some(velstra_cloud_model::resources::RunningSize {
        vcpus: 2,
        memory_mib: 4096,
        root_disk_gib: running.spec.root_disk_gib,
    });
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "instances", &name),
            serde_json::to_vec(&running).unwrap(),
            velstra_cloud_store::Expect::Revision(running.meta.revision),
        )
        .await
        .unwrap();

    // Nothing pending yet: what it runs on is what was asked for, and a field
    // that is always there is one a reader has to inspect to learn nothing.
    let settled = h.get(&name).await;
    assert!(
        settled.body["status"]["pendingChanges"].is_null(),
        "{}",
        settled.body["status"]
    );

    // Now somebody resizes it while it runs.
    let asked = h.patch(&name, json!({ "spec": { "vcpus": 8 } })).await;
    assert_eq!(asked.status, StatusCode::OK, "{}", asked.body);

    let after = h.get(&name).await;
    let pending = &after.body["status"]["pendingChanges"];
    assert!(
        !pending.is_null(),
        "the resize reads as applied: {}",
        after.body["status"]
    );
    assert_eq!(pending[0]["field"], json!("vcpus"));
    assert_eq!(pending[0]["from"], json!("2"), "{pending}");
    assert_eq!(pending[0]["to"], json!("8"), "{pending}");

    // Computed, never stored: a third copy of a comparison between a spec and a
    // status could disagree with both, and asking must not be a write.
    let before = h.store.revision().await.unwrap();
    let _ = h.get(&name).await;
    assert_eq!(
        h.store.revision().await.unwrap(),
        before,
        "reading wrote something"
    );

    // And a listing says the same thing a read does — a console that learns
    // about an object from a list must not see a different object.
    let listed = h.get("projects/p1/instances").await;
    let one = &listed.body["items"][0]["status"]["pendingChanges"];
    assert_eq!(one[0]["to"], json!("8"), "{}", listed.body);
}

/// A guest that is not running has nothing to differ from.
#[tokio::test]
async fn a_stopped_guest_has_nothing_pending() {
    let h = Harness::new();
    two_nodes(&h).await;
    let name = running_guest(&h).await;
    h.patch(&name, json!({ "spec": { "vcpus": 8 } })).await;

    // `runningSize` is cleared when a guest stops — the field describes a
    // running machine — so there is nothing to compare and nothing to say.
    let after = h.get(&name).await;
    assert!(
        after.body["status"]["pendingChanges"].is_null(),
        "a stopped guest claimed something was pending: {}",
        after.body["status"]
    );
}

/// A node says what else comes with each device it can pass through.
///
/// Passing one takes its whole IOMMU group — the hardware cannot isolate less —
/// and an operator who learns that afterwards learns it from an outage.
/// `pci::offerable` already stops an unsafe *assignment*; this is the sentence
/// before the decision, which did not exist.
#[tokio::test]
async fn a_nodes_devices_say_what_comes_with_them() {
    use velstra_cloud_model::pci::{DeviceKind, DeviceUse, PciDevice};

    let h = Harness::new();
    two_nodes(&h).await;
    let nodes = h.nodes();
    let mut node = nodes.get("nodes/node-a").await.unwrap().unwrap();
    let device = |address: &str, group: Option<u32>| PciDevice {
        address: address.into(),
        vendor_device: "10de:2204".into(),
        description: "NVIDIA GA102".into(),
        kind: DeviceKind::Gpu,
        iommu_group: group,
        state: DeviceUse::Free,
    };
    node.status.pci_devices = vec![
        // A GPU and its audio function: one group, and taking the card takes
        // both whether anybody wanted the audio device or not.
        device("0000:41:00.0", Some(17)),
        device("0000:41:00.1", Some(17)),
        // A different group entirely.
        device("0000:42:00.0", Some(18)),
        // No IOMMU at all. This is the case a client-side grouping gets
        // backwards: it is not in a group *with* the others, it is in no group
        // and can never be passed through.
        device("0000:43:00.0", None),
    ];
    nodes
        .update(&node, &velstra_cloud_model::access::Writer::agent("node-a"))
        .await
        .unwrap();

    let answer = h.get("nodes/node-a").await;
    let devices = answer.body["status"]["pciDevices"].as_array().unwrap();
    assert_eq!(
        devices[0]["groupWith"],
        json!(["0000:41:00.0", "0000:41:00.1"]),
        "{}",
        answer.body["status"]["pciDevices"]
    );
    // Both members answer the same list, in the same order, so a console does
    // not have to care which one an operator clicked.
    assert_eq!(devices[1]["groupWith"], devices[0]["groupWith"]);
    assert_eq!(devices[2]["groupWith"], json!(["0000:42:00.0"]));
    // The one that matters: alone, not lumped in with every other device that
    // also has no group.
    assert_eq!(devices[3]["groupWith"], json!(["0000:43:00.0"]));

    // Computed, never stored: asking must not be a write.
    let before = h.store.revision().await.unwrap();
    let _ = h.get("nodes/node-a").await;
    assert_eq!(
        h.store.revision().await.unwrap(),
        before,
        "reading wrote something"
    );
}

/// A person creating their first machine should not have to invent an
/// identifier first.
///
/// The API used to refuse a create with no id, and the refusal was defensible —
/// a create without one cannot be retried safely. But it put the platform's
/// naming scheme in front of every first use of it: a console cannot offer
/// "create a machine" without first teaching what a resource id is, and a
/// tenant with no interest in the scheme has to invent one anyway.
///
/// So: minted when absent, readable, and returned. A caller that needs its
/// create to be idempotent still sends the id, which is what every controller
/// here does.
#[tokio::test]
async fn a_create_with_no_id_is_given_a_readable_one() {
    let h = Harness::new();

    let created = h
        .post(
            "projects/p1/instances",
            json!({ "spec": { "vcpus": 1, "memoryMib": 512 } }),
        )
        .await;
    assert_eq!(created.status, StatusCode::ACCEPTED, "{:?}", created.body);
    let name = created.body["target"].as_str().unwrap();
    assert!(
        name.starts_with("projects/p1/instances/instance-"),
        "an id nobody chose still has to say what it is: {name}"
    );

    // And it is a real object at that name, not only a string in an answer.
    let read = h.get(name).await;
    assert_eq!(read.status, StatusCode::OK, "{:?}", read.body);

    // Two creates are two machines, which is exactly the trade being made here:
    // no id means no idempotency.
    let again = h
        .post(
            "projects/p1/instances",
            json!({ "spec": { "vcpus": 1, "memoryMib": 512 } }),
        )
        .await;
    assert_ne!(again.body["target"].as_str().unwrap(), name);
}

/// An object this build cannot read must still be removable.
///
/// The ordinary delete reads first — for the revision, for the finalizers — so
/// an object whose stored shape no longer deserialises could not be deleted.
/// And because a list deserialises every object it walks, that one object
/// answered 500 for **every** list of its collection, for every caller, until
/// somebody reached past the API into the store. A cell that can be put into a
/// corner it cannot be got out of is the wrong shape.
///
/// Found by putting one there: a spec was written under one field spelling and
/// read back under another, and consoles stopped working cell-wide.
#[tokio::test]
async fn an_object_this_build_cannot_read_can_still_be_taken_away() {
    let h = Harness::new();

    // Straight into the store, because the API is exactly what cannot produce
    // this: a document that is a valid resource envelope and an invalid spec.
    let key = "/cell-1/instances/projects/p1/instances/broken";
    h.store
        .put(
            key,
            serde_json::to_vec(&json!({
                "meta": {
                    "name": "projects/p1/instances/broken",
                    "uid": "u1",
                    "placement": { "region": "eu-central", "cell": "cell-1" },
                    "generation": 1,
                    "createdAt": 1,
                    "deletedAt": null,
                    "finalizers": [],
                    "labels": {}
                },
                "spec": { "vcpus": "not a number", "user_data": "a password", "node": "node-7" },
                "status": {}
            }))
            .unwrap(),
            velstra_cloud_store::Expect::Absent,
        )
        .await
        .expect("a broken object");

    // The collection still answers. It used not to: one object nobody could
    // read answered 500 for every list of that kind, for every caller — every
    // screen showing them, every agent reading its share, and the reference
    // check a delete runs before it will remove anything.
    let listed = h.get("projects/p1/instances").await;
    assert_eq!(
        listed.status,
        StatusCode::OK,
        "one unreadable object took the collection down: {:?}",
        listed.body
    );
    // The object itself is not in it, which is the cost of the fix and is said
    // out loud in the log rather than hidden: something nothing can read is
    // something nothing will act on.
    let items = listed.body["items"].as_array().expect("a list");
    assert!(
        !items
            .iter()
            .any(|i| i["meta"]["name"] == "projects/p1/instances/broken"),
        "an object that cannot be deserialised was handed to a caller"
    );

    // But whoever reads the list is told that something is missing from it, and
    // what it holds — not what else is in it.
    assert_eq!(
        listed.body["unreadable"],
        json!([{ "name": "projects/p1/instances/broken", "spec": { "node": "node-7" } }])
    );
    let elsewhere = h.get("projects/p1/ports").await;
    assert!(
        elsewhere.body.get("unreadable").is_none(),
        "{:?}",
        elsewhere.body
    );

    // And it can be taken away, which is the part that used to be impossible:
    // the ordinary delete reads first, so the one thing that would have fixed
    // the cell was also the thing that could not be done.
    let deleted = h
        .send("DELETE", "projects/p1/instances/broken", None, &[])
        .await;
    assert!(
        deleted.status.is_success(),
        "an unreadable object could not be deleted: {:?}",
        deleted.body
    );

    // And it is gone from the store, not merely stamped for deletion: nothing
    // can run a finalizer for an object it cannot read, so there is no second
    // phase to wait for.
    assert!(
        h.store.get(key).await.expect("the store answers").is_none(),
        "the object is still there"
    );
}

/// What an object holds is held whether or not this build can read the object.
#[tokio::test]
async fn what_an_unreadable_object_names_is_not_deleted_from_under_it() {
    let h = Harness::new();
    h.post("projects", json!({ "id": "p1", "spec": {} })).await;
    for id in ["held", "free"] {
        let made = h
            .post("projects/p1/networks", json!({ "id": id, "spec": {} }))
            .await;
        assert!(made.status.is_success(), "{:?}", made.body);
    }
    let port = json!({
        "meta": { "name": "projects/p1/ports/broken" },
        "spec": { "network": "projects/p1/networks/held", "subnet": "", "mtu": "large",
                  "address": 7 },
    });
    h.store
        .put(
            "/cell-1/ports/projects/p1/ports/broken",
            serde_json::to_vec(&port).unwrap(),
            velstra_cloud_store::Expect::Absent,
        )
        .await
        .unwrap();
    for held in ["projects/p1/networks/held", "projects/p1"] {
        let refused = h.send("DELETE", held, None, &[]).await;
        assert!(refused.status.is_client_error(), "{held} was deleted");
        let said = refused.body.to_string();
        assert!(said.contains("projects/p1/ports/broken"), "{said}");
    }
    let free = h
        .send("DELETE", "projects/p1/networks/free", None, &[])
        .await;
    assert!(free.status.is_success(), "{:?}", free.body);
}

/// The scheduler places nothing on a node whose window cannot be read, and the
/// API says the same of it: whoever plans with the capacity, and whoever waits
/// for that node to be emptied, is told which window it is.
#[tokio::test]
async fn a_node_whose_window_cannot_be_read_is_reported_as_closed() {
    let h = Harness::new();
    two_nodes(&h).await;
    let usable = async || {
        let room = h.get("nodes:explainCapacity").await;
        room.body["usableNodes"].as_u64().unwrap()
    };
    let before = usable().await;
    let window = json!({
        "meta": { "name": "maintenance-windows/w" },
        "spec": { "node": "node-a", "starts_at": 1, "minutes": "long", "drain": true },
    });
    h.store
        .put(
            "/cell-1/maintenance-windows/maintenance-windows/w",
            window.to_string().into_bytes(),
            velstra_cloud_store::Expect::Absent,
        )
        .await
        .unwrap();
    assert_eq!(usable().await, before - 1);

    let told = h.get("nodes/node-a:explainMaintenance").await.body;
    assert_eq!(told["open"]["window"], "maintenance-windows/w", "{told}");
    // Not "it does not drain": nobody can say, and until then nothing moves.
    assert_eq!(told["open"]["drain"], Value::Null, "{told}");
    assert_eq!(told["draining"], false);
    assert_eq!(told["unreadableWindows"], json!(["maintenance-windows/w"]));
    let other = h.get("nodes/node-b:explainMaintenance").await.body;
    assert_eq!(other["unreadableWindows"], json!([]), "{other}");
}

/// Beside a window that cannot be read, one that can be and asks for a drain
/// still moves the guests, and the answer says so.
#[tokio::test]
async fn a_drain_is_reported_beside_a_window_that_cannot_be_read() {
    let h = Harness::new();
    two_nodes(&h).await;
    let now = velstra_cloud_model::meta::Timestamp::now().0;
    let drain = json!({ "id": "d", "spec": {
        "node": "node-a", "startsAt": now, "minutes": 60, "drain": true,
    }});
    let made = h.post("maintenance-windows", drain).await;
    assert!(made.status.is_success(), "{:?}", made.body);
    let unreadable = json!({
        "meta": { "name": "maintenance-windows/w" },
        "spec": { "node": "node-a", "starts_at": now - 60_000, "minutes": 60, "note": 7 },
    });
    h.store
        .put(
            "/cell-1/maintenance-windows/maintenance-windows/w",
            unreadable.to_string().into_bytes(),
            velstra_cloud_store::Expect::Absent,
        )
        .await
        .unwrap();
    let told = h.get("nodes/node-a:explainMaintenance").await.body;
    assert_eq!(told["open"]["window"], "maintenance-windows/w", "{told}");
    assert_eq!(told["draining"], true, "{told}");
}

/// The drain waits for a guest that is being moved, and one that does not go on
/// says there what it waits for.
#[tokio::test]
async fn a_drain_names_what_a_guest_on_its_way_waits_for() {
    let h = Harness::new();
    two_nodes(&h).await;
    let name = running_guest(&h).await;
    let now = velstra_cloud_model::meta::Timestamp::now().0;
    let drain = json!({ "id": "d", "spec": {
        "node": "node-a", "startsAt": now, "minutes": 60, "drain": true,
    }});
    let made = h.post("maintenance-windows", drain).await;
    assert!(made.status.is_success(), "{:?}", made.body);
    // As a destination from before `receiverState` answers.
    let mut migration = velstra_cloud_model::resources::Resource::new(
        velstra_cloud_model::meta::Meta::new(
            "projects/p1/migrations/m1".parse().unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        velstra_cloud_model::migration::MigrationSpec {
            instance: name.clone(),
            from_node: "node-a".into(),
            to_node: "node-b".into(),
            timeout_s: 300,
            ..Default::default()
        },
        velstra_cloud_model::migration::MigrationStatus {
            node: Some("node-b".into()),
            receiver_ready: true,
            ..Default::default()
        },
    );
    migration.meta.created_at = velstra_cloud_model::meta::Timestamp::now();
    TypedStore::new(h.store.clone(), "cell-1", "migrations")
        .create(&migration, &writer())
        .await
        .unwrap();
    let told = h.get("nodes/node-a:explainMaintenance").await.body;
    assert_eq!(told["willMove"], json!([]), "{told}");
    let moving = &told["moving"][0];
    assert_eq!(moving["instance"], name, "{told}");
    assert_eq!(moving["to"], "node-b");
    assert_eq!(moving["state"], "DestinationTooOld", "{told}");
    assert!(moving["detail"].as_str().unwrap().contains("Upgrade"));

    // Gone from here and not reported there: it is not on this node any more, and
    // the machine is still not done with it.
    let instances = TypedStore::<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    >::new(h.store.clone(), "cell-1", "instances");
    let agent = velstra_cloud_model::access::Writer::agent("node-a");
    for (state, node) in [("Stopped", Some("node-a")), ("Unknown", None)] {
        let mut guest = instances.get(&name).await.unwrap().unwrap();
        guest.status.state = serde_json::from_value(json!(state)).unwrap();
        guest.status.node = node.map(str::to_string);
        instances.update(&guest, &agent).await.unwrap();
        let told = h.get("nodes/node-a:explainMaintenance").await.body;
        assert_eq!(told["moving"][0]["instance"], name, "{state}: {told}");
    }
}

/// Why a move was given up is said on it and for the machine the guest stays on, and
/// what the controllers decide that by is not a client's to write.
#[tokio::test]
async fn a_move_that_was_given_up_says_why() {
    use velstra_cloud_model::{
        giving_up::{DISK_CANNOT_FOLLOW, GIVEN_UP_LABEL, NOT_SHARING_LABEL},
        meta::{Meta, Placement, ResourceName, Timestamp},
        migration::{MigrationMode, MigrationSpec},
        resources::Resource,
    };
    let h = Harness::new();
    two_nodes(&h).await;
    let guest = running_guest(&h).await;
    let spec = MigrationSpec {
        instance: guest.clone(),
        from_node: "node-a".into(),
        to_node: "node-b".into(),
        mode: MigrationMode::Reboot,
        ..Default::default()
    };
    let name = ResourceName::parse("projects/p1/migrations/m1").unwrap();
    let mut ended = Resource::new(
        Meta::new(name, Placement::new("eu-central", "cell-1")),
        spec,
        Default::default(),
    );
    ended.meta.deleted_at = Some(Timestamp(1));
    ended.meta.labels.insert(GIVEN_UP_LABEL.into(), "1".into());
    migrations(&h).create(&ended, &writer()).await.unwrap();

    let said = moved(&h.get("projects/p1/migrations/m1").await.body).unwrap();
    assert_eq!(said["status"], "False", "{said}");
    assert_eq!(said["reason"], "GivenUp", "{said}");
    assert!(
        said["message"].as_str().unwrap().contains("stays"),
        "{said}"
    );

    h.patch("nodes/node-a", json!({ "spec": { "evacuate": true } }))
        .await;
    let told = h.get("nodes/node-a:explainMaintenance").await.body;
    assert_eq!(told["moving"][0]["state"], "GivenUp", "{told}");
    let why = told["moving"][0]["detail"].as_str().unwrap();
    assert!(why.contains("node-b stopped answering"), "{told}");
    assert_eq!(told["willMove"][0]["instance"], guest, "{told}");

    for of in [guest.as_str(), "projects/p1/migrations/m1"] {
        for label in [GIVEN_UP_LABEL, NOT_SHARING_LABEL] {
            let labels = json!({ label: "2" });
            let answer = h.patch(of, json!({ "meta": { "labels": labels } })).await;
            assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{}", answer.body);
            assert_eq!(answer.field(), "meta.labels");
        }
    }

    // And for the disk, with what to set.
    let ended = migrations(&h).get("projects/p1/migrations/m1").await;
    let mut ended = ended.unwrap().unwrap();
    let label = NOT_SHARING_LABEL.to_string();
    ended.meta.labels.insert(label, "node-a".into());
    migrations(&h).update(&ended, &writer()).await.unwrap();
    let said = moved(&h.get("projects/p1/migrations/m1").await.body).unwrap();
    assert_eq!(said["reason"], DISK_CANNOT_FOLLOW, "{said}");
    let why = said["message"].as_str().unwrap();
    assert!(why.contains("VELSTRA_SHARED_STATE=1"), "{said}");
}

/// A pool with a node is on that machine alone. The other one may have a file of the same
/// name, so nothing begins that would open it there, by any of the three ways to ask.
#[tokio::test]
async fn a_guest_is_moved_only_where_every_one_of_its_volumes_is() {
    let h = Harness::new();
    two_nodes(&h).await;
    let guest = running_guest(&h).await;
    let volume = "projects/p1/volumes/data";
    for (pool, node) in [("local", "node-a"), ("shared", "")] {
        let made = h
            .post("pools", json!({ "id": pool, "spec": { "node": node } }))
            .await;
        assert!(made.status.is_success(), "{:?}", made.body);
    }
    let made = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data", "spec": { "sizeGib": 1, "pool": "local" } }),
        )
        .await;
    assert!(made.status.is_success(), "{:?}", made.body);
    let attached = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "by-hand", "spec": { "volume": volume, "instance": guest } }),
        )
        .await;
    assert!(attached.status.is_success(), "{:?}", attached.body);
    let now = velstra_cloud_model::meta::Timestamp::now().0;
    let drain = json!({ "id": "d", "spec": {
        "node": "node-a", "startsAt": now, "minutes": 60, "drain": true,
    }});
    let made = h.post("maintenance-windows", drain).await;
    assert!(made.status.is_success(), "{:?}", made.body);

    for mode in ["Live", "Reboot"] {
        let asked = json!({ "id": "m1", "spec": {
            "instance": guest, "toNode": "node-b", "mode": mode,
        }});
        let refused = h.post("projects/p1/migrations", asked).await;
        assert_eq!(refused.error_code(), "FAILED_PRECONDITION", "{mode}");
        assert_eq!(refused.body["error"]["field"], "spec.toNode");
        let why = refused.body["error"]["message"].as_str().unwrap();
        for name in [volume, "pools/local", "node-a", "node-b"] {
            assert!(why.contains(name), "{why}");
        }
    }
    let answer = h.get(&format!("{guest}:explainMigration")).await.body;
    let there = answer["destinations"].as_array().unwrap();
    let there = there.iter().find(|d| d["node"] == "node-b").unwrap();
    assert_eq!(there["why"], "VolumeOutOfReach", "{answer}");
    let told = h.get("nodes/node-a:explainMaintenance").await.body;
    assert_eq!(told["willMove"], json!([]), "{told}");

    // In a pool that both reach it is no reason to stay.
    let volumes = TypedStore::<
        velstra_cloud_model::resources::VolumeSpec,
        velstra_cloud_model::resources::VolumeStatus,
    >::new(h.store.clone(), "cell-1", "volumes");
    let mut data = volumes.get(volume).await.unwrap().unwrap();
    data.spec.pool = "shared".into();
    data.meta.generation += 1;
    volumes.update(&data, &writer()).await.unwrap();
    let told = h.get("nodes/node-a:explainMaintenance").await.body;
    assert_eq!(told["willMove"][0]["instance"], guest, "{told}");
    let asked = json!({ "id": "m1", "spec": { "instance": guest, "toNode": "node-b" }});
    let made = h.post("projects/p1/migrations", asked).await;
    assert!(made.status.is_success(), "{:?}", made.body);
}

/// Placement and recovery go by the same: where the guest would have to be, and that it
/// waits when it cannot be there.
#[tokio::test]
async fn a_guest_is_placed_and_recovered_only_where_every_one_of_its_volumes_is() {
    let h = Harness::new();
    two_nodes(&h).await;
    let volume = "projects/p1/volumes/data";
    let local = json!({ "id": "local", "spec": { "node": "node-a" } });
    let data = json!({ "id": "data", "spec": { "sizeGib": 1, "pool": "local" } });
    for (kind, body) in [("pools", local), ("projects/p1/volumes", data)] {
        let made = h.post(kind, body).await;
        assert!(made.status.is_success(), "{:?}", made.body);
    }
    // Too big for the one that has the volume, so that both say why.
    let asks = json!({ "vcpus": 2, "memory_mib": 99999, "volumes": [volume] });
    let guest = h.instance("p1", "big", asks).await;
    let answer = h.get(&format!("{guest}:explainPlacement")).await.body;
    assert_eq!(answer["placed"], json!(null), "{answer}");
    let rejected = answer["rejected"].as_array().unwrap();
    let why = |node: &str| rejected.iter().find(|r| r["node"] == node).unwrap();
    assert_eq!(why("node-a")["why"], "InsufficientMemory", "{answer}");
    assert_eq!(why("node-b")["why"], "VolumeOutOfReach", "{answer}");
    let expected = format!("{volume} is in pools/local, which only node-a reaches");
    assert_eq!(why("node-b")["detail"], expected);

    // The node is lost, and an operator has said that it is off.
    let nodes = TypedStore::<
        velstra_cloud_model::resources::NodeSpec,
        velstra_cloud_model::resources::NodeStatus,
    >::new(h.store.clone(), "cell-1", "nodes");
    let mut lost = nodes.get("nodes/node-a").await.unwrap().unwrap();
    let heard = velstra_cloud_model::meta::Timestamp::now().0 - 3_600_000;
    lost.status.last_heartbeat = velstra_cloud_model::meta::Timestamp(heard);
    nodes
        .update(&lost, &velstra_cloud_model::access::Writer::agent("node-a"))
        .await
        .unwrap();
    let mut lost = nodes.get("nodes/node-a").await.unwrap().unwrap();
    lost.spec.fence_after_s = 60;
    lost.meta.generation += 1;
    let confirmed = velstra_cloud_model::ha::FENCED_HEARTBEAT_LABEL.to_string();
    lost.meta.labels.insert(confirmed, heard.to_string());
    nodes.update(&lost, &writer()).await.unwrap();
    let instances = TypedStore::<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    >::new(h.store.clone(), "cell-1", "instances");
    let mut ran = instances.get(&guest).await.unwrap().unwrap();
    ran.spec.node = Some("node-a".into());
    ran.spec.on_node_loss = velstra_cloud_model::ha::OnNodeLoss::Restart;
    ran.meta.generation += 1;
    instances.update(&ran, &writer()).await.unwrap();
    let mut ran = instances.get(&guest).await.unwrap().unwrap();
    ran.status.node = Some("node-a".into());
    ran.status.state = velstra_cloud_model::resources::InstanceState::Running;
    let agent = velstra_cloud_model::access::Writer::agent("node-a");
    instances.update(&ran, &agent).await.unwrap();

    let answer = h.get(&format!("{guest}:explainRecovery")).await.body;
    assert_eq!(answer["recoverable"], false, "{answer}");
    assert_eq!(answer["why"], "VolumeOutOfReach", "{answer}");
    let detail = answer["detail"].as_str().unwrap();
    assert!(detail.starts_with(&expected), "{detail}");

    let pools = TypedStore::<
        velstra_cloud_model::resources::PoolSpec,
        velstra_cloud_model::resources::PoolStatus,
    >::new(h.store.clone(), "cell-1", "pools");
    let mut shared = pools.get("pools/local").await.unwrap().unwrap();
    shared.spec.node = String::new();
    shared.meta.generation += 1;
    pools.update(&shared, &writer()).await.unwrap();
    let answer = h.get(&format!("{guest}:explainRecovery")).await.body;
    assert_eq!(answer["recoverable"], true, "{answer}");
}

/// A port is one guest's NIC, and the API is where that is said.
///
/// Nothing used to say it, and the failure was silent and total: two instances
/// naming one port claim one MAC on one tap, so the node — correctly — answers
/// DHCP for **neither**, and *both* guests come up with no address, no
/// metadata, no user and no SSH key. The node writes one line in its journal
/// and there is nothing on either object to explain it.
///
/// Found on a real machine, by leaving an old test instance behind: a guest
/// that had worked stopped getting an address, and the reason was a second
/// object nobody was looking at.
#[tokio::test]
async fn a_port_is_one_guests_and_the_second_asker_is_told_whose() {
    let h = Harness::new();
    let spec = json!({ "vcpus": 1, "memory_mib": 512, "ports": ["projects/p1/ports/nic0"] });

    let first = h
        .post(
            "projects/p1/instances",
            json!({ "id": "one", "spec": spec }),
        )
        .await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{:?}", first.body);

    let second = h
        .post(
            "projects/p1/instances",
            json!({ "id": "two", "spec": spec }),
        )
        .await;
    assert_eq!(
        second.status,
        StatusCode::BAD_REQUEST,
        "a second guest was given a port that already had one: {:?}",
        second.body
    );
    assert_eq!(second.error_code(), "FAILED_PRECONDITION");
    let message = second.body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("projects/p1/instances/one"),
        "the refusal has to name the guest that already holds it: {message}"
    );
    assert_eq!(second.body["error"]["field"], json!("spec.ports"));

    // Nor by an edit, which is the same failure arriving later.
    let bare = h
        .post(
            "projects/p1/instances",
            json!({ "id": "three", "spec": { "vcpus": 1, "memory_mib": 512 } }),
        )
        .await;
    assert_eq!(bare.status, StatusCode::ACCEPTED, "{:?}", bare.body);
    let stolen = h
        .patch(
            "projects/p1/instances/three",
            json!({ "spec": { "ports": ["projects/p1/ports/nic0"] } }),
        )
        .await;
    assert_eq!(
        stolen.status,
        StatusCode::BAD_REQUEST,
        "a port was moved to a second guest by an edit: {:?}",
        stolen.body
    );

    // And an instance keeping its own port is not a clash with itself.
    let kept = h
        .patch(
            "projects/p1/instances/one",
            json!({ "spec": { "vcpus": 2 } }),
        )
        .await;
    assert_eq!(kept.status, StatusCode::OK, "{:?}", kept.body);
    let same = h
        .patch(
            "projects/p1/instances/one",
            json!({ "spec": { "ports": ["projects/p1/ports/nic0"] } }),
        )
        .await;
    assert_eq!(
        same.status,
        StatusCode::OK,
        "an instance was refused its own port: {:?}",
        same.body
    );
}

/// A console session outlives the ticket it carried, and something has to take
/// it away.
///
/// The ticket is dead after a minute; the object is the record of who opened a
/// console into which guest, which is worth keeping for as long as somebody
/// might ask and not worth keeping for ever. Without a sweep, every click on
/// Console leaves a row behind and a cell that has run a year holds a collection
/// nothing reads.
#[tokio::test]
async fn a_spent_console_session_is_kept_for_a_day_and_then_taken_away() {
    let h = Harness::new();
    // A guest a node has already claimed, written the way a claimed guest
    // exists: the status belongs to whoever runs the object, so it is created
    // with the owner already on it rather than taken over afterwards.
    let name = "projects/p1/instances/i1".to_string();
    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut instance = velstra_cloud_model::resources::Instance::new(
        velstra_cloud_model::meta::Meta::new(
            name.parse().unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        Default::default(),
        velstra_cloud_model::resources::InstanceStatus {
            node: Some("node-a".into()),
            ..Default::default()
        },
    );
    instance.meta.generation = 1;
    instances
        .create(
            &instance,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .expect("a claimed guest");

    let opened = h.post(&format!("{name}:console"), json!({})).await;
    assert_eq!(opened.status, StatusCode::OK, "{:?}", opened.body);
    let session = opened.body["session"]
        .as_str()
        .expect("a session")
        .to_string();
    let expires = opened.body["expiresAt"].as_u64().expect("an expiry");

    // A minute later the ticket is dead and the record is not: somebody asking
    // "who was on that machine" is asking now, not tomorrow.
    let swept = h
        .api
        .sweep_spent_consoles(velstra_cloud_model::meta::Timestamp(expires + 1_000))
        .await
        .expect("the sweep runs");
    assert_eq!(
        swept, 0,
        "a record was taken away while it was still useful"
    );
    assert_eq!(h.get(&session).await.status, StatusCode::OK);

    // A day later it is nobody's business any more.
    let swept = h
        .api
        .sweep_spent_consoles(velstra_cloud_model::meta::Timestamp(
            expires + 25 * 60 * 60 * 1000,
        ))
        .await
        .expect("the sweep runs");
    assert_eq!(swept, 1, "the record outlived its day");
    assert_eq!(h.get(&session).await.status, StatusCode::NOT_FOUND);
}

/// A session nobody attached to records no visit. It is not kept for a day, or a
/// page that asks for a console again and again leaves a day of them behind.
#[tokio::test]
async fn a_console_session_nobody_used_is_gone_minutes_after_its_ticket() {
    use velstra_cloud_model::{
        console::{ConsoleSessionSpec, ConsoleSessionStatus},
        meta::Timestamp,
        resources::ConsoleSession,
    };
    const EXPIRED_AT: u64 = 1_000_000_000_000;
    let h = Harness::new();
    let sessions: TypedStore<ConsoleSessionSpec, ConsoleSessionStatus> =
        TypedStore::new(h.store.clone(), "cell-1", "console-sessions");
    for (id, attached_at) in [("used", Some(Timestamp(EXPIRED_AT - 1))), ("unused", None)] {
        let session = ConsoleSession::new(
            Meta::new(
                format!("projects/p1/console-sessions/{id}")
                    .parse()
                    .unwrap(),
                Placement::new("eu-central", "cell-1"),
            ),
            ConsoleSessionSpec {
                expires_at: Timestamp(EXPIRED_AT),
                ..Default::default()
            },
            ConsoleSessionStatus {
                attached_at,
                ..Default::default()
            },
        );
        sessions
            .create(&session, &Writer::controller("test"))
            .await
            .unwrap();
    }
    let minutes = |n: u64| Timestamp(EXPIRED_AT + n * 60_000);
    assert_eq!(h.api.sweep_spent_consoles(minutes(5)).await.unwrap(), 0);
    assert_eq!(h.api.sweep_spent_consoles(minutes(11)).await.unwrap(), 1);
    let left = sessions.list().await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].meta.name.id(), "used");
}

/// A volume named a pool nothing holds and waited for ever.
///
/// A pool agent watches for volumes naming **its** id. A volume naming
/// something else — `pools/local` instead of `local`, or a pool that was never
/// created — is claimed by nobody: it sits with an empty status and
/// `provisioned: false`, and there is nothing on the object, in any log, or in
/// any answer to say why. It is the quietest way this platform can fail.
///
/// Found live: a volume created with the pool's full resource name sat
/// unprovisioned while an identical one beside it, created with the bare id,
/// worked.
#[tokio::test]
async fn a_volume_naming_a_pool_that_is_not_there_is_refused_while_somebody_is_asking() {
    let h = Harness::new();
    h.pools()
        .create(
            &velstra_cloud_model::resources::Resource::new(
                velstra_cloud_model::meta::Meta::new(
                    "pools/local".parse().unwrap(),
                    velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
                ),
                velstra_cloud_model::resources::PoolSpec {
                    scope: Default::default(),
                    backend: Default::default(),
                    backend_target: String::new(),
                    thin_pool: String::new(),
                    accepting: true,
                    ..Default::default()
                },
                Default::default(),
            ),
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .expect("a pool");

    // The spelling that used to be accepted and then did nothing for ever.
    let refused = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "v1", "spec": { "sizeGib": 1, "pool": "pools/local" } }),
        )
        .await;
    assert!(
        refused.status.is_client_error(),
        "a volume naming a pool by its resource name was accepted: {:?}",
        refused.body
    );

    // A pool that simply is not there, said with the list that ends the
    // guessing.
    let refused = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "v2", "spec": { "sizeGib": 1, "pool": "nvme" } }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let message = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("`local`"),
        "the refusal has to say which pools there are: {message}"
    );

    // And the spelling that works, still works.
    let ok = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "v3", "spec": { "sizeGib": 1, "pool": "local" } }),
        )
        .await;
    assert_eq!(ok.status, StatusCode::ACCEPTED, "{:?}", ok.body);
}

/// A bill nobody can write is the only kind worth having.
///
/// Usage records are readings the platform takes, and the controller writes
/// them straight to the store. If the same door a customer comes in could also
/// create, edit or delete one, the whole point of recording them would be gone:
/// a number somebody can change after the fact is not evidence of anything.
///
/// Found live: the API accepted a POST of a fabricated record with a timestamp
/// of 1.
#[tokio::test]
async fn a_usage_record_cannot_be_written_edited_or_deleted_through_the_api() {
    let h = Harness::new();

    let forged = h
        .post(
            "projects/p1/usage",
            json!({ "id": "0000000000001",
                    "spec": { "project": "projects/p1", "at": 1, "used": {} } }),
        )
        .await;
    assert!(
        forged.status.is_client_error(),
        "a usage record was accepted from a client: {:?}",
        forged.body
    );
    let message = forged.body["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("readings"),
        "the refusal has to say what these are: {message}"
    );

    // One the controller wrote, past the API, as it really does.
    let store: TypedStore<
        velstra_cloud_model::usage::UsageRecordSpec,
        velstra_cloud_model::usage::UsageRecordStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "usage");
    let at = velstra_cloud_model::meta::Timestamp(1_787_824_800_000);
    let record = velstra_cloud_model::resources::Resource::new(
        velstra_cloud_model::meta::Meta::new(
            format!(
                "projects/p1/usage/{}",
                velstra_cloud_model::usage::id_for(at)
            )
            .parse()
            .unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        velstra_cloud_model::usage::UsageRecordSpec {
            project: "projects/p1".into(),
            at,
            used: Default::default(),
            traffic: Default::default(),
        },
        Default::default(),
    );
    store
        .create(
            &record,
            &velstra_cloud_model::access::Writer::controller("quota"),
        )
        .await
        .expect("the controller writes one");

    let name = record.meta.name.to_string();
    // Readable, which is the whole reason it is a resource.
    assert_eq!(h.get(&name).await.status, StatusCode::OK);

    // And not changeable.
    let edited = h
        .patch(&name, json!({ "spec": { "used": { "vcpus": 9999 } } }))
        .await;
    assert!(
        edited.status.is_client_error(),
        "a usage record was edited: {:?}",
        edited.body
    );
    let removed = h.send("DELETE", &name, None, &[]).await;
    assert!(
        removed.status.is_client_error(),
        "a usage record was deleted: {:?}",
        removed.body
    );

    // Still there, unchanged.
    let read = h.get(&name).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(read.body["spec"]["used"]["vcpus"], json!(0));
}

/// A guest a node has already claimed, which is what a console needs: the
/// session names the node, and only the machine with the guest has the socket.
async fn a_claimed_guest(h: &Harness) -> String {
    // A guest a node has already claimed, written the way a claimed guest
    // exists: the status belongs to whoever runs the object, so it is created
    // with the owner already on it rather than taken over afterwards.
    let name = "projects/p1/instances/i1".to_string();
    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut instance = velstra_cloud_model::resources::Instance::new(
        velstra_cloud_model::meta::Meta::new(
            name.parse().unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        Default::default(),
        velstra_cloud_model::resources::InstanceStatus {
            node: Some("node-a".into()),
            ..Default::default()
        },
    );
    instance.meta.generation = 1;
    instances
        .create(
            &instance,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .expect("a claimed guest");
    name
}

#[tokio::test]
async fn a_console_stream_is_opened_with_the_ticket_because_a_browser_has_no_header() {
    // The bug this pins shipped whole and passed every test, because every test
    // client sends the header a browser cannot: `new WebSocket(url)` takes a URL
    // and nothing else. The grant succeeded, the stream came back "HTTP
    // Authentication failed; no valid credentials available", and the console
    // was unusable from the only place it is ever used.
    let h = Harness::new();
    let name = a_claimed_guest(&h).await;

    let opened = h.post(&format!("{name}:console"), json!({})).await;
    assert_eq!(opened.status, StatusCode::OK, "{:?}", opened.body);
    let session = opened.body["session"].as_str().expect("a session");
    let ticket = opened.body["ticket"].as_str().expect("a ticket");

    let path = format!(
        "{name}:consoleStream?session={}&ticket={}",
        urlencode(session),
        urlencode(ticket)
    );
    let answered = h.send_bare(&path).await;
    assert_ne!(
        answered.status,
        StatusCode::UNAUTHORIZED,
        "the ticket was not accepted as the credential it is: {:?}",
        answered.body
    );
    // It gets as far as the handler and is turned away there for the one reason
    // a test client cannot avoid: this is not a real upgrade. That is the proof
    // it passed the door.
    assert_eq!(
        answered.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        answered.body
    );
    assert!(
        answered.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("upgrade"),
        "{:?}",
        answered.body
    );

    // A guessed ticket is still nobody.
    let guessed = format!(
        "{name}:consoleStream?session={}&ticket=00000000-0000-0000-0000-000000000000",
        urlencode(session)
    );
    assert_eq!(
        h.send_bare(&guessed).await.status,
        StatusCode::UNAUTHORIZED,
        "a guessed ticket opened a console"
    );

    // A ticket for one guest does not open another. This is the check that
    // replaced "can this person read it": the person may well be able to, and
    // the ticket still may not, because it was minted against one machine.
    let elsewhere_guest = a_second_claimed_guest(&h).await;
    let wrong_guest = format!(
        "{elsewhere_guest}:consoleStream?session={}&ticket={}",
        urlencode(session),
        urlencode(ticket)
    );
    assert_eq!(
        h.send_bare(&wrong_guest).await.status,
        StatusCode::FORBIDDEN,
        "a ticket opened a guest it was not minted for"
    );

    // And the exemption is exactly this one verb: nothing else opens without a
    // header just because it carries a ticket in its query.
    let elsewhere = format!(
        "{name}?session={}&ticket={}",
        urlencode(session),
        urlencode(ticket)
    );
    assert_eq!(
        h.send_bare(&elsewhere).await.status,
        StatusCode::UNAUTHORIZED,
        "a ticket in the query opened an ordinary read"
    );
}

fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// A second claimed guest, for the question "does this ticket open that one".
async fn a_second_claimed_guest(h: &Harness) -> String {
    let name = "projects/p1/instances/i2".to_string();
    let instances: TypedStore<
        velstra_cloud_model::resources::InstanceSpec,
        velstra_cloud_model::resources::InstanceStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "instances");
    let mut instance = velstra_cloud_model::resources::Instance::new(
        velstra_cloud_model::meta::Meta::new(
            name.parse().unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        Default::default(),
        velstra_cloud_model::resources::InstanceStatus {
            node: Some("node-a".into()),
            ..Default::default()
        },
    );
    instance.meta.generation = 1;
    instances
        .create(
            &instance,
            &velstra_cloud_model::access::Writer::controller("test"),
        )
        .await
        .expect("a second claimed guest");
    name
}

#[tokio::test]
async fn an_image_is_called_what_a_person_would_call_it() {
    // Two failures, in opposite directions, one week apart on the same cell.
    //
    // First an image published as `images/debian13` was accepted and its guest
    // failed at boot — "carries no sha256 digest in its name, so this node
    // cannot verify it" — because the node parsed the digest out of the name.
    //
    // Then the fix that made the name *be* the digest worked and was worse:
    // every list an operator reads offered
    // `sha256-d2af37c5246b899b63ed999281b927e2f241ee0340d26d2a74558b7636136d76`
    // as the thing to pick an operating system from.
    //
    // The name is for people. The digest is in the spec, where the node reads
    // it, and it addresses the bytes on disk.
    let h = Harness::new();
    let digest = "sha256:d2af37c5246b899b63ed999281b927e2f241ee0340d26d2a74558b7636136d76";
    let spec = json!({
        "digest": digest,
        "format": "Qcow2",
        "sourceUrl": "http://example.invalid/d.qcow2",
        "family": "debian-13"
    });

    let named = h
        .post("images", json!({ "id": "debian-13", "spec": spec }))
        .await;
    assert_eq!(named.status, StatusCode::ACCEPTED, "{:?}", named.body);
    assert_eq!(named.body["target"], json!("images/debian-13"));

    // And with no id at all, something a person can say: the family and enough
    // digest to tell two builds apart.
    let minted = h.post("images", json!({ "spec": spec })).await;
    assert_eq!(minted.status, StatusCode::ACCEPTED, "{:?}", minted.body);
    assert_eq!(minted.body["target"], json!("images/debian-13-d2af37c5"));
}

/// A guest is where a capture came from, and no place to fetch bytes from.
#[tokio::test]
async fn an_image_names_the_place_its_bytes_are_fetched_from() {
    let h = Harness::new();
    let spec = json!({
        "digest": format!("sha256:{}", "a".repeat(64)),
        "sourceInstance": "projects/p1/instances/golden",
    });
    let refused = h.post("images", json!({ "id": "a", "spec": spec })).await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.field(), "spec.sourceUrl");
}

#[tokio::test]
async fn a_port_no_guest_uses_is_not_waiting_for_anybody() {
    // Found by signing in to a real cell: the first two entries on the attention
    // list were a port nobody was using and the operation that had created it.
    // Nothing programs a port until a guest that names it runs on a node, so a
    // free port sits at `observedGeneration: 0` with no conditions for ever —
    // and every reader that treats that as "waiting" is permanently wrong about
    // it. It is the same argument a security group already makes about itself:
    // an alarm about nothing is the kind that teaches people to ignore the real
    // one.
    let h = Harness::new();
    let made = h
        .post(
            "projects/p1/ports",
            json!({ "id": "spare", "spec": {
                "network": "projects/p1/networks/n1",
                "subnet": "projects/p1/subnets/s1",
                "securityGroups": []
            }}),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);

    let port = h.get("projects/p1/ports/spare").await;
    assert_eq!(port.status, StatusCode::OK, "{:?}", port.body);
    let ready = port.body["status"]["conditions"]
        .as_array()
        .and_then(|c| c.iter().find(|c| c["kind"] == "Ready"))
        .cloned()
        .expect("a port says whether it is waiting");
    assert_eq!(ready["status"], json!("True"), "{ready}");
    assert_eq!(ready["reason"], json!("Unused"), "{ready}");
    // And it has been seen by everybody who is ever going to see it, which is
    // what stops the console reading it as "nothing has looked at this".
    assert_eq!(
        port.body["status"]["observedGeneration"], port.body["meta"]["generation"],
        "{:?}",
        port.body["status"]
    );
}

#[tokio::test]
async fn a_volume_with_no_pool_named_is_put_somewhere_rather_than_nowhere() {
    // Found by walking the platform as a customer. A tenant cannot list pools —
    // they are the cell's own — yet the volume form required naming one: a form
    // no customer could fill in. And leaving it empty was worse than either
    // answer, because an empty pool slipped past the wrong-pool guard, matched
    // no pool agent's filter, and the volume sat unprovisioned for ever with an
    // empty status. The quietest failure this platform has, reachable by
    // leaving a field blank.
    let h = Harness::new();
    let writer = writer();
    // Two accepting pools with different room, and one that is not accepting.
    for (id, free, accepting) in [
        ("small", 50u64, true),
        ("roomy", 500, true),
        ("closed", 900, false),
    ] {
        let mut pool = velstra_cloud_model::resources::Pool::new(
            velstra_cloud_model::meta::Meta::new(
                format!("pools/{id}").parse().unwrap(),
                velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
            ),
            velstra_cloud_model::resources::PoolSpec {
                scope: Default::default(),
                backend: Default::default(),
                backend_target: String::new(),
                thin_pool: String::new(),
                accepting,
                node: String::new(),
                labels: Vec::new(),
                projects: Vec::new(),
                volume_ceiling: Default::default(),
            },
            velstra_cloud_model::resources::PoolStatus {
                capacity_gib: 1000,
                allocated_gib: 1000 - free,
                ..Default::default()
            },
        );
        pool.meta.generation = 1;
        h.pools().create(&pool, &writer).await.unwrap();
    }

    let made = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "auto", "spec": { "sizeGib": 5 } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);

    let stored = h.get("projects/p1/volumes/auto").await;
    // The accepting pool with the most room, written down — never the closed
    // one, however large, and never the empty string that provisions nothing.
    assert_eq!(
        stored.body["spec"]["pool"],
        json!("roomy"),
        "{:?}",
        stored.body["spec"]
    );
}

#[tokio::test]
async fn a_network_needs_no_number_from_the_person_asking_for_one() {
    // A tenant clicking "new network" was asked for a **VXLAN network
    // identifier**: a number whose only correct value is "one nothing else in
    // this cell uses", which a tenant cannot know and has no business knowing.
    // The model's own comment already said it is "assigned by the controller
    // from the cell's range, never chosen by a tenant" — the form asked anyway.
    let h = Harness::new();
    let first = h
        .post("projects/p1/networks", json!({ "id": "a", "spec": {} }))
        .await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{:?}", first.body);
    let second = h
        .post("projects/p1/networks", json!({ "id": "b", "spec": {} }))
        .await;
    assert_eq!(second.status, StatusCode::ACCEPTED, "{:?}", second.body);

    let a = h.get("projects/p1/networks/a").await;
    let b = h.get("projects/p1/networks/b").await;
    let (va, vb) = (
        a.body["spec"]["vni"].as_u64().unwrap(),
        b.body["spec"]["vni"].as_u64().unwrap(),
    );
    assert!(va >= 5000 && vb >= 5000, "{va} {vb}");
    assert_ne!(va, vb, "two networks were given the same VNI");
    // And an MTU that fits inside a VXLAN header rather than the wire's own,
    // which black-holes every large packet in a way that reads as an
    // application bug for a week.
    assert_eq!(a.body["spec"]["mtu"], json!(1450), "{:?}", a.body["spec"]);

    // An operator who does want a specific number still gets it.
    let pinned = h
        .post(
            "projects/p1/networks",
            json!({ "id": "c", "spec": { "vni": 9001, "mtu": 9000 } }),
        )
        .await;
    assert_eq!(pinned.status, StatusCode::ACCEPTED, "{:?}", pinned.body);
    let c = h.get("projects/p1/networks/c").await;
    assert_eq!(c.body["spec"]["vni"], json!(9001));
    assert_eq!(c.body["spec"]["mtu"], json!(9000));
}

#[tokio::test]
async fn a_subnet_requires_an_existing_network_in_its_project() {
    let h = Harness::new();
    let spec = json!({
        "network": "projects/p2/networks/missing",
        "cidr": "10.251.9.0/24",
        "gateway": "10.251.9.1"
    });
    let refused = h
        .post(
            "projects/p2/subnets",
            json!({ "id": "orphan", "spec": spec }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert_eq!(refused.body["error"]["field"], json!("spec.network"));
    assert_eq!(
        h.get("projects/p2/subnets/orphan").await.status,
        StatusCode::NOT_FOUND
    );

    for network in [
        "projects/p1/networks/other",
        "projects/p2/subnets/not-a-network",
    ] {
        let refused = h
            .post(
                "projects/p2/subnets",
                json!({ "id": "wrong-parent", "spec": {
            "network": network,
            "cidr": "10.251.8.0/24",
            "gateway": "10.251.8.1"
        } }),
            )
            .await;
        assert_eq!(
            refused.status,
            StatusCode::BAD_REQUEST,
            "{:?}",
            refused.body
        );
        assert_eq!(refused.body["error"]["field"], json!("spec.network"));
    }

    let network = h
        .post(
            "projects/p2/networks",
            json!({ "id": "present", "spec": {} }),
        )
        .await;
    assert_eq!(network.status, StatusCode::ACCEPTED, "{:?}", network.body);
    let made = h
        .post(
            "projects/p2/subnets",
            json!({ "id": "attached", "spec": {
        "network": "projects/p2/networks/present",
        "cidr": "10.251.9.0/24",
        "gateway": "10.251.9.1"
    } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);

    let changed = h
        .patch(
            "projects/p2/subnets/attached",
            json!({ "spec": {
        "network": "projects/p2/networks/missing"
    } }),
        )
        .await;
    assert_eq!(
        changed.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        changed.body
    );
    assert_eq!(changed.body["error"]["field"], json!("spec.network"));
    assert_eq!(
        h.get("projects/p2/subnets/attached").await.body["spec"]["network"],
        json!("projects/p2/networks/present")
    );
}

#[tokio::test]
async fn one_machine_is_one_request() {
    // The largest gap between this and a platform somebody would buy. A customer
    // who wanted one machine had to create a network, then a subnet on it, then
    // a port on that, in that order, and only then the guest — four objects and
    // a dependency order, none of which they asked about, and each of which
    // asked for something like a VXLAN identifier.
    let h = Harness::new();
    let made = h
        .post(
            "projects/p2/instances",
            json!({ "id": "erste", "spec": {
                "image": "projects/p2/images/sha256-abc",
                "vcpus": 1, "memoryMib": 512, "rootDiskGib": 2
            }}),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);

    let guest = h.get("projects/p2/instances/erste").await;
    let ports = guest.body["spec"]["ports"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        ports.len(),
        1,
        "a guest was created with no wire: {:?}",
        guest.body["spec"]
    );

    // On this project's own default network, made for it — with an address
    // range nobody typed.
    let net = h.get("projects/p2/networks/default").await;
    assert_eq!(net.status, StatusCode::OK, "{:?}", net.body);
    let subnet = h.get("projects/p2/subnets/default").await;
    assert_eq!(subnet.status, StatusCode::OK, "{:?}", subnet.body);
    assert!(
        subnet.body["spec"]["cidr"]
            .as_str()
            .unwrap_or_default()
            .starts_with("10."),
        "{:?}",
        subnet.body["spec"]
    );

    // A second guest joins the first one's network rather than getting another,
    // which is what lets two machines in a project talk without anybody
    // configuring anything.
    let second = h
        .post(
            "projects/p2/instances",
            json!({ "id": "zweite", "spec": {
                "image": "projects/p2/images/sha256-abc",
                "vcpus": 1, "memoryMib": 512, "rootDiskGib": 2
            }}),
        )
        .await;
    assert_eq!(second.status, StatusCode::ACCEPTED, "{:?}", second.body);
    let nets = h.get("projects/p2/networks").await;
    assert_eq!(
        nets.body["items"].as_array().map(Vec::len),
        Some(1),
        "a second guest made a second network"
    );

    // And a guest that genuinely wants none says so.
    let alone = h
        .post(
            "projects/p2/instances",
            json!({ "id": "allein", "spec": {
                "image": "projects/p2/images/sha256-abc",
                "vcpus": 1, "memoryMib": 512, "rootDiskGib": 2,
                // Saying nothing and saying "none" are different requests.
                "ports": []
            }}),
        )
        .await;
    assert_eq!(alone.status, StatusCode::ACCEPTED, "{:?}", alone.body);
    let g = h.get("projects/p2/instances/allein").await;
    assert!(
        g.body["spec"]["ports"]
            .as_array()
            .is_none_or(|p| p.is_empty()),
        "{:?}",
        g.body["spec"]
    );
}

/// Naming a subnet is naming a network more precisely, and with two subnets it
/// is the only complete answer.
///
/// A network with one subnet is what most people mean by "put it on my network".
/// With two, the network no longer says which range the address comes out of —
/// and this used to take whichever came first by name, silently. That is the
/// same thing the create refuses when both `networks` and `ports` are named:
/// picking one of two answers on somebody's behalf.
#[tokio::test]
async fn a_guest_is_put_on_a_network_or_on_one_of_its_subnets() {
    let h = Harness::new();
    h.post(
        "projects/p2/networks",
        json!({ "id": "twin", "spec": { "mtu": 1450 }}),
    )
    .await;
    for (id, cidr) in [("front", "10.60.0.0/24"), ("back", "10.61.0.0/24")] {
        let made = h
            .post(
                "projects/p2/subnets",
                json!({ "id": id, "spec": {
                    "network": "projects/p2/networks/twin",
                    "cidr": cidr, "gateway": cidr.replace(".0/24", ".1"),
                    "dns": [], "reserved": []
                }}),
            )
            .await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    }

    // The network alone is no longer an answer, and the refusal lists what to
    // choose from rather than saying only that it cannot.
    let vague = h
        .post(
            "projects/p2/instances",
            json!({ "id": "vage", "spec": {
                "image": "projects/p2/images/sha256-abc",
                "vcpus": 1, "memoryMib": 512, "rootDiskGib": 2,
                "networks": ["projects/p2/networks/twin"]
            }}),
        )
        .await;
    assert_eq!(vague.status, StatusCode::BAD_REQUEST, "{:?}", vague.body);
    let why = vague.body["error"]["message"].as_str().unwrap_or_default();
    assert!(why.contains("more than one subnet"), "{why}");
    assert!(why.contains("front") && why.contains("back"), "{why}");
    assert!(
        why.contains("10.60.0.0/24"),
        "the ranges are not named: {why}"
    );
    assert_eq!(vague.body["error"]["field"], "spec.networks");

    // The subnet is. Its network is the subnet's own — nobody names both.
    let precise = h
        .post(
            "projects/p2/instances",
            json!({ "id": "genau", "spec": {
                "image": "projects/p2/images/sha256-abc",
                "vcpus": 1, "memoryMib": 512, "rootDiskGib": 2,
                "networks": ["projects/p2/subnets/back"]
            }}),
        )
        .await;
    assert_eq!(precise.status, StatusCode::ACCEPTED, "{:?}", precise.body);
    let guest = h.get("projects/p2/instances/genau").await;
    let port = guest.body["spec"]["ports"][0]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!port.is_empty(), "{:?}", guest.body["spec"]);
    let p = h.get(&port).await;
    assert_eq!(p.body["spec"]["subnet"], "projects/p2/subnets/back");
    assert_eq!(p.body["spec"]["network"], "projects/p2/networks/twin");

    // And a subnet nobody made is refused by name, not by silence.
    let ghost = h
        .post(
            "projects/p2/instances",
            json!({ "id": "geist", "spec": {
                "image": "projects/p2/images/sha256-abc",
                "vcpus": 1, "memoryMib": 512, "rootDiskGib": 2,
                "networks": ["projects/p2/subnets/gibtsnicht"]
            }}),
        )
        .await;
    assert_eq!(ghost.status, StatusCode::BAD_REQUEST, "{:?}", ghost.body);
    assert!(
        ghost.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("no subnet called"),
        "{:?}",
        ghost.body
    );
}

/// A backup asked for the way a customer asks: no target named.
///
/// A target is the cell's infrastructure, invisible to a tenant by design —
/// so requiring its name made tenant backups impossible by construction: the
/// form's picker was empty and the refusal named an object they may not list.
/// Left empty, the cell's most roomy accepting target answers.
#[tokio::test]
async fn a_backup_without_a_target_goes_to_the_cells_most_roomy_one() {
    let h = Harness::new();
    h.pool("nvme").await;
    // Two targets, reported by their agent: the roomier one wins.
    for (id, free) in [("small", 5u64), ("big", 500u64)] {
        h.post(
            "backup-targets",
            json!({ "id": id, "spec": { "kind": "directory", "path": format!("/srv/{id}"), "accepting": true, "agent": "nvme" } }),
        )
        .await;
        let mut t = h
            .backup_targets()
            .get(&format!("backup-targets/{id}"))
            .await
            .unwrap()
            .unwrap();
        t.status.writable = Some(true);
        t.status.free_gib = free;
        h.backup_targets()
            .update(&t, &velstra_cloud_model::access::Writer::agent("nvme"))
            .await
            .unwrap();
    }
    let vol = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data", "spec": { "pool": "nvme", "sizeGib": 1 } }),
        )
        .await;
    assert_eq!(vol.status, StatusCode::ACCEPTED, "{:?}", vol.body);

    let made = h
        .post(
            "projects/p1/backups",
            json!({ "id": "b1", "spec": { "volume": "projects/p1/volumes/data" } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    let stored = h.get("projects/p1/backups/b1").await;
    assert_eq!(
        stored.body["spec"]["target"], "backup-targets/big",
        "{:?}",
        stored.body["spec"]
    );

    let scheduled = h
        .post(
            "projects/p1/backup-schedules",
            json!({"id": "daily", "spec": {
                "volume": "projects/p1/volumes/data"
            }}),
        )
        .await;
    assert_eq!(
        scheduled.status,
        StatusCode::ACCEPTED,
        "{:?}",
        scheduled.body
    );
    let stored = h.get("projects/p1/backup-schedules/daily").await;
    assert_eq!(stored.body["spec"]["target"], "backup-targets/big");
    assert!(
        stored.body["spec"].get("pool").is_none(),
        "schedule must not pin the source pool"
    );
    let chosen = h
        .patch(
            "projects/p1/backup-schedules/daily",
            json!({"spec": {
                "target": "backup-targets/small"
            }}),
        )
        .await;
    assert_eq!(chosen.status, StatusCode::OK, "{:?}", chosen.body);
    let reset = h
        .patch(
            "projects/p1/backup-schedules/daily",
            json!({"spec": {"target": ""}}),
        )
        .await;
    assert_eq!(reset.status, StatusCode::OK, "{:?}", reset.body);
    let stored = h.get("projects/p1/backup-schedules/daily").await;
    assert_eq!(stored.body["spec"]["target"], "backup-targets/big");
    let invalid = h
        .patch(
            "projects/p1/backup-schedules/daily",
            json!({"spec": {"target": 7}}),
        )
        .await;
    assert_eq!(invalid.status, StatusCode::BAD_REQUEST);
    let wrong_kind = h
        .patch(
            "projects/p1/backup-schedules/daily",
            json!({"spec": {
                "target": "projects/p1/volumes/data"
            }}),
        )
        .await;
    assert_eq!(wrong_kind.status, StatusCode::BAD_REQUEST);

    // A cell with nowhere to put a copy says so, with what an operator must do.
    let h2 = Harness::new();
    h2.pool("nvme").await;
    h2.post(
        "projects/p1/volumes",
        json!({ "id": "data", "spec": { "pool": "nvme", "sizeGib": 1 } }),
    )
    .await;
    let refused = h2
        .post(
            "projects/p1/backups",
            json!({ "id": "b1", "spec": { "volume": "projects/p1/volumes/data" } }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("No backup destination is available."),
        "{:?}",
        refused.body
    );
    let unschedulable = h2
        .post(
            "projects/p1/backup-schedules",
            json!({"id": "daily", "spec": {
                "volume": "projects/p1/volumes/data"
            }}),
        )
        .await;
    assert_eq!(unschedulable.error_code(), "FAILED_PRECONDITION");
}

#[test]
fn a_full_store_is_a_precondition_and_not_an_internal_error() {
    // Found live. An afternoon of ordinary use filled etcd's 2 GiB default and
    // every write in the cell answered
    //
    //     INTERNAL: the store refused: grpc request error: code: 'Some resource
    //     has been exhausted', message: "etcdserver: mvcc: database space
    //     exceeded"
    //
    // Users need a clear operational refusal, without privileged commands or
    // internal state-service implementation details.
    let refusal: velstra_cloud_api::ApiError = velstra_cloud_store::StoreError::Backend(
        "grpc request error: code: 'Some resource has been exhausted', message: \
         \"etcdserver: mvcc: database space exceeded\""
            .to_string(),
    )
    .into();
    assert_eq!(refusal.code, velstra_cloud_api::Code::FailedPrecondition);
    let said = refusal.to_string();
    assert!(said.contains("full"), "{said}");
    assert!(said.contains("cloud administrator"), "{said}");
    assert!(!said.contains("etcdctl"), "{said}");

    // Anything else is still what it was: a backend that answered something
    // nobody anticipated is an internal error, and dressing it up as advice
    // would be worse than saying so.
    let other: velstra_cloud_api::ApiError =
        velstra_cloud_store::StoreError::Backend("connection reset".into()).into();
    assert_eq!(other.code, velstra_cloud_api::Code::Internal);
    assert!(other.message.contains("Retry shortly"));
    assert!(!other.message.contains("connection reset"));
}

#[tokio::test]
async fn a_store_that_is_away_is_unavailable_and_says_what_became_of_the_request() {
    for (may_be_done, says) in [(true, "may have been made"), (false, "was not carried out")] {
        let failed = async {
            velstra_cloud_api::ApiError::from(velstra_cloud_store::StoreError::Unavailable {
                may_be_done,
                why: "connect to https://private-store.example:2379: refused".into(),
            })
        };
        let error = velstra_cloud_api::noting(failed).await;
        assert_eq!(error.code, velstra_cloud_api::Code::Unavailable);
        assert!(error.message.contains(says), "{}", error.message);
        assert!(
            !error.message.contains("private-store"),
            "{}",
            error.message
        );
        use axum::response::IntoResponse;
        assert_eq!(
            error.into_response().status(),
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        );
    }
}

#[tokio::test]
async fn backend_diagnostics_do_not_escape_through_rest_or_grpc() {
    use axum::response::IntoResponse;
    let error: velstra_cloud_api::ApiError = velstra_cloud_store::StoreError::Backend(
        "grpc transport error at https://private-store.example:2379 using /private/client.key"
            .into(),
    )
    .into();
    let grpc: tonic::Status = error.clone().into();
    assert_eq!(grpc.code(), tonic::Code::Internal);
    let response = error.into_response();
    assert_eq!(
        response.status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["error"]["code"], "INTERNAL");
    assert_eq!(body["error"]["message"], grpc.message());
    assert!(!grpc.message().contains("private-store"));
    assert!(!grpc.message().contains("client.key"));
    assert!(grpc.message().contains("Retry shortly"));
}

/// A field nobody has is refused wherever it sits, not only at the top.
///
/// The guard walked one flat map, so everything *inside* a known field was
/// accepted and dropped. The contract's own volume example was the live case:
///
///     PATCH …/volumes/logs { "spec": { "limits": { "readMbps": 200 } } }
///
/// answered 200 — `limits` is a field a volume has, `readMbps` is not a field
/// of `Limits` — and the volume kept the pool's ceiling. An operator who was
/// told 200 goes away believing a tenant is throttled.
#[tokio::test]
async fn a_field_nobody_has_is_refused_however_deep_it_sits() {
    let h = Harness::new();
    h.post("pools", json!({ "id": "nvme", "spec": {} })).await;
    h.post("projects", json!({ "id": "p1", "spec": {} })).await;
    h.post(
        "projects/p1/volumes",
        json!({ "id": "v1", "spec": { "sizeGib": 10, "pool": "nvme" } }),
    )
    .await;

    // Inside an object.
    let refused = h
        .patch(
            "projects/p1/volumes/v1",
            json!({ "spec": { "limits": { "readMbps": 200 } } }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "a field of nothing was accepted: {:?}",
        refused.body
    );
    assert_eq!(
        refused.field(),
        "spec.limits.readMbps",
        "the refusal did not name where the field sat"
    );

    // The right spelling still goes through, at the same depth.
    let allowed = h
        .patch(
            "projects/p1/volumes/v1",
            json!({ "spec": { "limits": { "readMibps": 200 } } }),
        )
        .await;
    assert_eq!(allowed.status, StatusCode::OK, "{:?}", allowed.body);

    // Inside an element of a list. A security group's rules are records, and
    // nothing looked in them at all.
    let refused = h
        .post(
            "projects/p1/security-groups",
            json!({ "id": "g1", "spec": { "rules": [
                { "direction": "ingress", "protocol": "tcp",
                  "ports": { "from": 22, "to": 22 },
                  "remote": { "cidr": "0.0.0.0/0" },
                  "prtocol": "udp" }
            ] } }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "a typo inside a rule was stored and ignored: {:?}",
        refused.body
    );
    assert_eq!(
        refused.field(),
        "spec.rules.0.prtocol",
        "{:?}",
        refused.body
    );
}

#[tokio::test]
async fn a_value_the_field_does_not_take_says_so_about_the_value() {
    // Found live, following the console's own advice. The Overview said
    // "Setting x86-64-v1 on horst, peter would put them in one domain", and
    //
    //   PATCH /nodes/horst { "spec": { "cpuBaseline": "V1" } }
    //
    // answered "there is no field called cpu_baseline on a nodes; nothing would
    // have been done with it". The field exists. `V1` is simply not how a level
    // is spelled — `x86-64-v1` is. Somebody reading that refusal goes looking
    // for a missing field, finds it in the model, and concludes the API is
    // broken.
    let h = Harness::new();
    two_nodes(&h).await;

    let refused = h
        .patch("nodes/node-a", json!({ "spec": { "cpuBaseline": "V1" }}))
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let message = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("does not take that value"),
        "the refusal still blames the field: {message}"
    );
    // The wire's own spelling. `error.field` names a wire path — a console
    // lands the refusal on the control whose key it matches — so it leaves the
    // API camelCase like every other field name on this surface, whatever the
    // model calls it inside.
    assert_eq!(refused.body["error"]["field"], json!("spec.cpuBaseline"));

    // The spelling the platform itself uses is accepted.
    let ok = h
        .patch(
            "nodes/node-a",
            json!({ "spec": { "cpuBaseline": "x86-64-v2" }}),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);

    // And a field that really is not there still says that, which is the
    // distinction this is about.
    let missing = h
        .patch("nodes/node-a", json!({ "spec": { "gibtEsNicht": 3 }}))
        .await;
    let message = missing.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("no field called"),
        "an unknown field stopped saying so: {message}"
    );
}

/// The key was in the model, in the OpenAPI and on both consoles' forms, and
/// every storage backend answered "there is no KMS for this pool to ask" —
/// after the volume had been accepted. A tenant who filled it in got a volume
/// that never provisioned and a sentence only visible in an agent's log.
#[tokio::test]
async fn a_volume_that_asks_to_be_encrypted_is_refused_where_it_is_asked() {
    let h = Harness::new();
    h.pool("pool-a").await;

    let refused = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "secret", "spec": { "sizeGib": 1, "encryptionKey": "projects/p1/keys/k" } }),
        )
        .await;
    assert_eq!(refused.error_code(), "FAILED_PRECONDITION");
    assert_eq!(refused.field(), "spec.encryptionKey");
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no key manager"),
        "the refusal does not say why: {}",
        refused.body
    );

    // And the refusal is about the key and nothing else: the same request
    // without one gets past this check and is judged on its own merits.
    let plain = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "plain", "spec": { "sizeGib": 1 } }),
        )
        .await;
    assert_ne!(plain.field(), "spec.encryptionKey", "{}", plain.body);
}

/// A node is given the guests it holds and nothing else, deliberately — so a
/// resolver built on that named the machines on one hypervisor and no others.
/// This is the narrow view it answers from instead: a name, a subnet and an
/// address, which every guest on a subnet can already learn by scanning it.
#[tokio::test]
async fn the_directory_is_names_and_addresses_and_nothing_else() {
    let h = Harness::new();
    let listed = h.get("directory").await;
    assert_eq!(listed.status, 200, "{}", listed.body);
    let items = listed.body["items"].as_array().expect("a list");
    for row in items {
        let fields: Vec<&String> = row.as_object().expect("an object").keys().collect();
        assert_eq!(
            fields.len(),
            3,
            "the directory carries more than a resolver needs: {row}"
        );
        assert!(row["hostname"].is_string() && row["subnet"].is_string());
        // The address, without its prefix: a resolver answers with an address.
        let address = row["address"].as_str().unwrap();
        assert!(
            !address.contains('/'),
            "an address carries a prefix: {address}"
        );
    }
}

/// The audit read by time range finds exactly what walking the whole log
/// finds.
///
/// The range is served by seeking into the store's keys rather than scanning —
/// an audit id carries the minute it was written in, so the log is its own
/// index. The risk of an optimisation like that is that it *misses* something:
/// a kind it forgot to seek over, a minute boundary it lands one past. So the
/// answer is compared against the plain walk, which is the thing it replaces.
#[tokio::test]
async fn a_time_range_over_the_audit_finds_what_the_whole_walk_finds() {
    let h = Harness::new();
    // Something to write records about. Creating and deleting are two kinds
    // of change, so the log has more than one shape of id in it.
    for id in ["ra", "rb", "rc"] {
        let made = h.post("projects", json!({ "id": id, "spec": {} })).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    }

    let names = |answer: &Answer| -> Vec<String> {
        answer.body["items"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|i| i["meta"]["name"].as_str().map(str::to_string))
            .collect()
    };

    let whole = h.get_query("audit", &[("pageSize", "1000")]).await;
    let ranged = h
        .get_query("audit", &[("pageSize", "1000"), ("since", "1h")])
        .await;
    assert_eq!(ranged.status, StatusCode::OK, "{:?}", ranged.body);
    let mut expected = names(&whole);
    let mut found = names(&ranged);
    expected.sort();
    found.sort();
    assert!(!expected.is_empty(), "the fixture wrote no audit records");
    assert_eq!(found, expected, "the range missed records the walk found");

    // And a range that ends before anything happened finds nothing — so the
    // seek is a range and not a way of returning the whole log quickly.
    let none = h
        .get_query("audit", &[("pageSize", "1000"), ("until", "1h")])
        .await;
    assert!(names(&none).is_empty(), "{:?}", none.body);
}

/// **Page two of a ranged audit is the same walk, not a fresh scan.**
///
/// The seek used to apply only when there was no page token: a resumed walk
/// carried a key, the key named its kind, and that was taken as enough. It is
/// not — the cursor lands correctly inside the kind it stopped in and then
/// enters every *later* kind at its very front, reading through every record
/// ever written under it. The filter that exists to avoid a scan of the log
/// did one on every page after the first.
///
/// Checked the way the first page is: against the plain walk. Paged through
/// two at a time, the range must deliver the whole log, in the same order, with
/// nothing repeated.
#[tokio::test]
async fn a_ranged_audit_pages_through_the_whole_log() {
    let h = Harness::new();
    for id in ["pa", "pb", "pc", "pd", "pe"] {
        let made = h.post("projects", json!({ "id": id, "spec": {} })).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    }
    // A refusal and a sign-in too, so the log holds more than one kind and the
    // walk has to cross a boundary to finish.
    let _ = h.get("projects/nope").await;

    let names = |answer: &Answer| -> Vec<String> {
        answer.body["items"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(|i| i["meta"]["name"].as_str().map(str::to_string))
            .collect()
    };

    let whole = names(&h.get_query("audit", &[("pageSize", "1000")]).await);
    assert!(whole.len() > 4, "the fixture wrote too little to page");

    let mut paged: Vec<String> = Vec::new();
    let mut token: Option<String> = None;
    for _ in 0..50 {
        let mut query: Vec<(&str, &str)> = vec![("pageSize", "2"), ("since", "1h")];
        if let Some(t) = &token {
            query.push(("pageToken", t));
        }
        let page = h.get_query("audit", &query).await;
        assert_eq!(page.status, StatusCode::OK, "{:?}", page.body);
        paged.extend(names(&page));
        match page.body["nextPageToken"].as_str() {
            Some(next) if !next.is_empty() => token = Some(next.to_string()),
            _ => {
                token = None;
                break;
            }
        }
    }
    assert!(token.is_none(), "the paged range never finished");

    let mut unique = paged.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), paged.len(), "a record came back on two pages");
    let (mut want, mut got) = (whole, paged);
    want.sort();
    got.sort();
    assert_eq!(got, want, "paging the range lost or invented records");
}

/// An ordered listing is the first page of the *whole* sorted order, not a
/// sorted page.
///
/// The distinction is the entire reason `orderBy` is shaped the way it is: a
/// page is a slice of the store's own key order, so sorting one page gives a
/// list that is ordered inside each page and unordered across them. Here there
/// are more projects than the page holds, and the newest has to come back
/// first regardless of where its key sorts.
#[tokio::test]
async fn an_ordered_listing_is_the_top_of_the_whole_order() {
    let h = Harness::new();
    // Named so that the store's key order and the creation order disagree:
    // `zz` is made first and sorts last.
    for id in ["zz", "yy", "xx", "ww", "vv"] {
        let made = h.post("projects", json!({ "id": id, "spec": {} })).await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    }

    let answer = h
        .get_query(
            "projects",
            &[("pageSize", "2"), ("orderBy", "createdAt desc")],
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    let items = answer.body["items"].as_array().cloned().unwrap_or_default();
    assert_eq!(items.len(), 2, "{:?}", answer.body);
    // The two most recently created, which are the last two made — and not the
    // two that happen to sort first.
    let names: Vec<&str> = items
        .iter()
        .filter_map(|i| i["meta"]["name"].as_str())
        .collect();
    assert_eq!(
        names,
        vec!["projects/vv", "projects/ww"],
        "{:?}",
        answer.body
    );

    // No page token, because there is no next page of a sorted order — and a
    // flag saying the answer was cut, so nobody reads two as "there were two".
    assert!(answer.body["nextPageToken"].is_null(), "{:?}", answer.body);
    assert_eq!(answer.body["truncated"], json!(true), "{:?}", answer.body);

    // Following a token while ordering is refused rather than answered wrongly.
    let refused = h
        .get_query(
            "projects",
            &[("orderBy", "name"), ("pageToken", "whatever")],
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
}

/// A ceiling can be taken off again.
///
/// A field that vanishes from the wire at its default is one nobody can set
/// *back* to its default: the API decides "is this a field you have" by
/// round-tripping the value, and a value that disappears on the way out is
/// indistinguishable from a field that does not exist. Found live, taking a
/// pool's volume ceiling off — `there is no field called volume_ceiling on a
/// pools`, about a field the same request had set five minutes earlier.
#[tokio::test]
async fn a_ceiling_that_was_set_can_be_taken_off_again() {
    let h = Harness::new();
    h.post("pools", json!({ "id": "rbd", "spec": {} })).await;

    let on = h
        .patch(
            "pools/rbd",
            json!({ "spec": { "volumeCeiling": { "iops": 5000, "readMibps": 200, "writeMibps": 100 } } }),
        )
        .await;
    assert_eq!(on.status, StatusCode::OK, "{:?}", on.body);
    assert_eq!(on.body["spec"]["volumeCeiling"]["iops"], 5000);

    let off = h
        .patch(
            "pools/rbd",
            json!({ "spec": { "volumeCeiling": { "iops": 0, "readMibps": 0, "writeMibps": 0 } } }),
        )
        .await;
    assert_eq!(off.status, StatusCode::OK, "{:?}", off.body);
    assert_eq!(off.body["spec"]["volumeCeiling"]["iops"], 0);
}

/// **An MTU no wire could carry is refused where somebody can still fix it.**
///
/// `mtu: 42` used to be stored and handed to every guest on the network over
/// DHCP and the metadata service. There is no door for it anywhere else: the
/// node only ever *reads* the network's MTU. Whether a legal MTU fits a
/// particular node's wire is a different question, answered on that node.
#[tokio::test]
async fn an_mtu_no_wire_could_carry_is_refused() {
    let h = Harness::new();
    h.post("projects", json!({ "id": "p1", "spec": {} })).await;
    for (id, mtu) in [("tiny", 500), ("absurd", 60000)] {
        let refused = h
            .post(
                "projects/p1/networks",
                json!({ "id": id, "spec": { "mtu": mtu } }),
            )
            .await;
        assert_eq!(
            refused.status,
            StatusCode::BAD_REQUEST,
            "{:?}",
            refused.body
        );
        assert_eq!(
            refused.body["error"]["field"], "spec.mtu",
            "{:?}",
            refused.body
        );
    }
    // The default, and a jumbo, both go through — the range is about typos.
    for (id, mtu) in [("dflt", 0), ("jumbo", 9000), ("v6min", 1280)] {
        let ok = h
            .post(
                "projects/p1/networks",
                json!({ "id": id, "spec": { "mtu": mtu } }),
            )
            .await;
        assert_eq!(ok.status, StatusCode::ACCEPTED, "{:?}", ok.body);
    }
}

// ---- storage a guest can actually reach -----------------------------------

/// A disk on one machine cannot be opened by a guest on another, and the
/// refusal names both machines.
///
/// Found on a live cell: a tenant made a volume, the platform put it in the
/// pool with the most room — a directory on one host — the scheduler put their
/// guest on the other host, and the attachment was accepted and written down.
/// The only sign of it was the node answering `Could not open
/// '/var/lib/velstra/pool/…qcow2': No such file or directory`, a sentence about
/// a path addressed to somebody who may list neither pools nor nodes.
#[tokio::test]
async fn a_disk_on_another_machine_is_refused_with_both_machines_named() {
    let h = Harness::new();
    two_nodes(&h).await;
    let writer = velstra_cloud_model::access::Writer::controller("test");
    let mut pool = velstra_cloud_model::resources::Pool::new(
        velstra_cloud_model::meta::Meta::new(
            "pools/local".parse().unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        velstra_cloud_model::resources::PoolSpec {
            scope: Default::default(),
            backend: Default::default(),
            backend_target: String::new(),
            thin_pool: String::new(),
            accepting: true,
            // The whole point of the fixture: this pool's bytes are on one host.
            node: "node-a".into(),
            labels: Vec::new(),
            projects: Vec::new(),
            volume_ceiling: Default::default(),
        },
        velstra_cloud_model::resources::PoolStatus {
            backend: "directory".into(),
            capacity_gib: 1000,
            ..Default::default()
        },
    );
    pool.meta.generation = 1;
    h.pools().create(&pool, &writer).await.unwrap();

    let made = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data", "spec": { "sizeGib": 5, "pool": "local" } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);

    // Placed on the other machine, which is the fact the refusal is about.
    // `spec.node` and not `status.node`: that is where the scheduler writes a
    // placement, and where the attachment takes its own node from.
    let guest = h
        .instance(
            "p1",
            "web",
            json!({ "vcpus": 1, "memoryMib": 512, "node": "node-b" }),
        )
        .await;

    let refused = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "mount", "spec": {
                "volume": "projects/p1/volumes/data",
                "instance": guest,
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let message = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("node-a") && message.contains("node-b"),
        "the refusal has to name both machines, not a path: {message}"
    );
}

/// A pool that has not said where it is is reachable from everywhere, because
/// that is true of shared storage and is the only safe reading for a cell
/// nobody has told.
#[tokio::test]
async fn a_disk_in_a_pool_with_no_machine_named_is_attachable_anywhere() {
    let h = Harness::new();
    two_nodes(&h).await;
    h.pool("pool-a").await;
    let volume = h.volume("data", 5).await;
    let guest = h
        .instance(
            "p1",
            "web",
            json!({ "vcpus": 1, "memoryMib": 512, "node": "node-b" }),
        )
        .await;
    let ok = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "mount", "spec": { "volume": volume, "instance": guest }}),
        )
        .await;
    assert_eq!(ok.status, StatusCode::ACCEPTED, "{:?}", ok.body);
}

// ---- a grant has to reach somebody ----------------------------------------

/// A binding naming an account nobody has is refused, and the refusal says so
/// in the spelling the person used.
///
/// The console's own field asked for an email address while this platform
/// names accounts by id, so typing exactly what the form asked for stored
/// access for nobody — silently, which is the part that mattered: the
/// administrator went away believing the customer could sign in.
#[tokio::test]
async fn a_grant_to_an_account_nobody_has_is_refused() {
    let h = Harness::new();
    let refused = h
        .post(
            "projects",
            json!({ "id": "p9", "spec": { "displayName": "Nine", "bindings": [
                { "role": "editor", "members": ["ada@example.com"] }
            ]}}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let message = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(
        message.contains("ada@example.com") && message.contains("id"),
        "say which name reached nobody, and how accounts are named here: {message}"
    );
}

/// A binding that is already stored keeps the object editable.
///
/// The panel that fixes a stale grant must not be the one thing a stale grant
/// makes impossible: a save is judged on the members it adds.
#[tokio::test]
async fn a_grant_already_stored_does_not_block_the_next_save() {
    let h = Harness::new();
    h.post("projects", json!({ "id": "p1", "spec": {} })).await;
    let projects: TypedStore<
        velstra_cloud_model::resources::ProjectSpec,
        velstra_cloud_model::resources::ProjectStatus,
    > = TypedStore::new(h.store.clone(), "cell-1", "projects");
    let mut p = projects.get("projects/p1").await.unwrap().unwrap();
    p.spec.bindings = vec![velstra_cloud_model::authz::Binding {
        role: "viewer".into(),
        members: vec!["long-gone".into()],
    }];
    p.meta.generation += 1;
    h.store
        .put(
            &velstra_cloud_store::key_for("cell-1", "projects", "projects/p1"),
            serde_json::to_vec(&p).unwrap(),
            velstra_cloud_store::Expect::Revision(p.meta.revision),
        )
        .await
        .unwrap();

    let ok = h
        .patch(
            "projects/p1",
            json!({ "spec": { "bindings": [
                { "role": "viewer", "members": ["long-gone"] }
            ]}}),
        )
        .await;
    assert_eq!(ok.status, StatusCode::OK, "{:?}", ok.body);
}

/// Who am I *and* which cell is this.
///
/// A machine being joined holds an address and a registration token and has
/// read nothing else — so the region and the cell are two answers it would
/// otherwise be told twice: once by whoever created its node object, and again,
/// identically and by hand, by whoever typed them into its seed. A wrong answer
/// there is a machine that comes up, registers nowhere, and is found weeks
/// later, so the one thing that knows says so.
#[tokio::test]
async fn whoami_names_the_cell_that_answered() {
    let h = Harness::new();
    let answer = h.get("sessions/current").await;
    assert_eq!(answer.status, StatusCode::OK, "{:?}", answer.body);
    assert_eq!(answer.body["region"], json!("eu-central"));
    assert_eq!(answer.body["cell"], json!("cell-1"));
    // And still everything it answered before, because a console reads this on
    // every sign-in to decide which buttons exist.
    assert!(answer.body["subject"].is_string(), "{:?}", answer.body);
    assert!(answer.body["projects"].is_object(), "{:?}", answer.body);
}

/// **A pool that is not taking work does not get a volume.**
///
/// `accepting` is described in the model as a drain — "nothing new is
/// provisioned into it, what exists stays" — and on the pools form as whether
/// the pool takes new work. The platform already obeyed it when *it* chose a
/// pool for a volume that named none, and ignored it the moment somebody named
/// one themselves: the same flag decided for the cell and meant nothing for
/// the customer.
#[tokio::test]
async fn a_volume_is_refused_into_a_pool_that_is_being_drained() {
    let h = Harness::new();
    let writer = velstra_cloud_model::access::Writer::controller("test");
    let draining = velstra_cloud_model::resources::Resource::new(
        velstra_cloud_model::meta::Meta::new(
            "pools/old".parse().unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        velstra_cloud_model::resources::PoolSpec {
            scope: Default::default(),
            backend: Default::default(),
            backend_target: String::new(),
            thin_pool: String::new(),
            accepting: false,
            ..Default::default()
        },
        velstra_cloud_model::resources::PoolStatus {
            backend: "directory".into(),
            capacity_gib: 1000,
            last_heartbeat: velstra_cloud_model::meta::Timestamp::now(),
            ..Default::default()
        },
    );
    h.pools().create(&draining, &writer).await.unwrap();

    let refused = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data", "spec": { "sizeGib": 1, "pool": "old" } }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let message = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("drained"), "{message}");
    assert!(message.contains("`old`"), "{message}");
}

#[tokio::test]
async fn a_pool_project_grant_is_enforced_for_named_and_automatic_placement() {
    let h = Harness::new();
    let writer = velstra_cloud_model::access::Writer::controller("test");
    let restricted = velstra_cloud_model::resources::Resource::new(
        velstra_cloud_model::meta::Meta::new(
            "pools/restricted".parse().unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        velstra_cloud_model::resources::PoolSpec {
            scope: Default::default(),
            backend: Default::default(),
            backend_target: String::new(),
            thin_pool: String::new(),
            accepting: true,
            projects: vec!["projects/p2".into()],
            ..Default::default()
        },
        velstra_cloud_model::resources::PoolStatus {
            backend: "ceph".into(),
            capacity_gib: 1000,
            ..Default::default()
        },
    );
    h.pools().create(&restricted, &writer).await.unwrap();

    let named = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "named", "spec": { "sizeGib": 1, "pool": "restricted" } }),
        )
        .await;
    assert_eq!(named.status, StatusCode::BAD_REQUEST, "{:?}", named.body);
    assert_eq!(named.body["error"]["field"], "spec.pool");
    assert!(
        named.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("does not admit")
    );

    let automatic = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "automatic", "spec": { "sizeGib": 1 } }),
        )
        .await;
    assert_eq!(
        automatic.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        automatic.body
    );
    assert!(
        automatic.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("no storage pool is accepting")
    );
}

/// **A pool nobody is watching does not get one either.**
///
/// Found on a live cell: a `pools/ceph` object left behind by an earlier
/// install, its agent not started since April, its Ready condition still
/// reading "the pool agent is running and answering" from then. A volume was
/// accepted into it on four-month-old capacity numbers, never claimed, never
/// provisioned — and then could not be deleted, because release waits for the
/// pool that never took it. The project holding it could not be deleted
/// either. The alert `pool-unwatched` had been saying so the whole time.
#[tokio::test]
async fn a_volume_is_refused_into_a_pool_no_agent_has_reported_on_lately() {
    let h = Harness::new();
    let writer = velstra_cloud_model::access::Writer::controller("test");
    let long_ago = velstra_cloud_model::meta::Timestamp(
        velstra_cloud_model::meta::Timestamp::now().0
            - (velstra_cloud_model::resources::POOL_SILENT_AFTER.as_millis() as u64 + 60_000),
    );
    let abandoned = velstra_cloud_model::resources::Resource::new(
        velstra_cloud_model::meta::Meta::new(
            "pools/ghost".parse().unwrap(),
            velstra_cloud_model::meta::Placement::new("eu-central", "cell-1"),
        ),
        velstra_cloud_model::resources::PoolSpec {
            scope: Default::default(),
            backend: Default::default(),
            backend_target: String::new(),
            thin_pool: String::new(),
            accepting: true,
            ..Default::default()
        },
        velstra_cloud_model::resources::PoolStatus {
            backend: "ceph".into(),
            capacity_gib: 1000,
            last_heartbeat: long_ago,
            ..Default::default()
        },
    );
    h.pools().create(&abandoned, &writer).await.unwrap();

    let refused = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data", "spec": { "sizeGib": 1, "pool": "ghost" } }),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let message = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("no agent has reported"), "{message}");
    assert!(message.contains("`ghost`"), "{message}");

    // And a pool that has never reported at all is still fine: that is a pool
    // being registered, not one that was abandoned. Refusing it would make a
    // cell unusable between its first pool and its first heartbeat.
    h.pool("fresh").await;
    let made = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "new", "spec": { "sizeGib": 1, "pool": "fresh" } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
}

/// A pool created without an opinion takes work.
///
/// `accepting` is a bare bool, so "not said" and "drained" were one value and a
/// pool made with an empty spec came out draining. That was harmless while
/// nothing read the flag. Now that a volume is refused into a pool that is not
/// taking work, it would mean every pool an operator creates without finding
/// the switch refuses everything, in the name of a drain nobody asked for.
#[tokio::test]
async fn a_pool_created_without_an_opinion_takes_work_and_one_with_one_keeps_it() {
    let h = Harness::new();

    let made = h.post("pools", json!({ "id": "quiet", "spec": {} })).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    let back = h.get("pools/quiet").await;
    assert_eq!(
        back.body["spec"]["accepting"],
        json!(true),
        "{:?}",
        back.body
    );

    // And saying it outright is still honoured, in both directions.
    let made = h
        .post(
            "pools",
            json!({ "id": "draining", "spec": { "accepting": false } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    let back = h.get("pools/draining").await;
    assert_eq!(
        back.body["spec"]["accepting"],
        json!(false),
        "{:?}",
        back.body
    );
}

/// **An attachment that joins nothing to nothing is refused at the door.**
///
/// Found walking the platform as a customer. An attachment naming a volume
/// that had never been created came back `202 Accepted` with an operation id,
/// and then sat there: no node can open a disk that does not exist, nothing
/// retries into existence, and no answer anywhere says why. The guest end was
/// refused already, but by accident — `settle_node` wants the guest's machine
/// and could not find one, so a mistyped name was answered with a sentence
/// about placement.
#[tokio::test]
async fn an_attachment_naming_something_that_is_not_there_is_refused() {
    let h = Harness::new();
    two_nodes(&h).await;
    h.pool("local").await;
    let guest = h
        .instance(
            "p1",
            "web",
            json!({ "vcpus": 1, "memoryMib": 512, "node": "node-a" }),
        )
        .await;
    let made = h
        .post(
            "projects/p1/volumes",
            json!({ "id": "data", "spec": { "sizeGib": 1, "pool": "local" } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);

    // The disk that is not there.
    let refused = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "m1", "spec": {
                "volume": "projects/p1/volumes/never-made",
                "instance": guest,
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let message = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("no disk called"), "{message}");
    assert_eq!(refused.body["error"]["field"], json!("spec.volume"));

    // And the guest that is not there, said as a missing guest rather than as
    // a placement that has not happened.
    let refused = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "m2", "spec": {
                "volume": "projects/p1/volumes/data",
                "instance": "projects/p1/instances/never-made",
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let message = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(message.contains("no guest called"), "{message}");
    assert_eq!(refused.body["error"]["field"], json!("spec.instance"));

    // Both ends real, and it goes through.
    let made = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "m3", "spec": {
                "volume": "projects/p1/volumes/data",
                "instance": guest,
            }}),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
}

// ---- the console this cell serves ----------------------------------------

/// A cell that shipped a built console, for the tests below.
///
/// Written to a directory rather than mocked: the thing worth testing is that
/// a tree on disk becomes the right answers over HTTP, and a fake in the
/// middle would test the fake.
fn a_built_console(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("velstra-served-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("assets")).unwrap();
    std::fs::write(
        dir.join("index.html"),
        "<!doctype html><div id=\"root\"></div>",
    )
    .unwrap();
    std::fs::write(dir.join("favicon.svg"), "<svg/>").unwrap();
    std::fs::write(dir.join("assets/index-abc.js"), "export const a = 1").unwrap();
    std::fs::write(dir.join("assets/index-abc.css"), "body{color:red}").unwrap();
    dir
}

/// **The built console is what `/` answers with, and its files come back as
/// what they are.**
///
/// A bundle answered as `text/html` is a console that loads nothing: a browser
/// refuses a module script and a stylesheet served under the wrong type, and
/// says so only in a place nobody has open. The catch-all that makes deep
/// links work is exactly what would have done that, which is why the assets
/// have a route of their own in front of it.
#[tokio::test]
async fn a_shipped_console_is_served_with_the_types_a_browser_needs() {
    let dir = a_built_console("types");
    let h = Harness::with_console(&dir);

    let page = h.raw("GET", "/").await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.content_type(), "text/html; charset=utf-8");
    assert!(page.text().contains("id=\"root\""), "{}", page.text());

    let js = h.raw("GET", "/assets/index-abc.js").await;
    assert_eq!(js.status, StatusCode::OK);
    assert_eq!(js.content_type(), "text/javascript; charset=utf-8");
    assert_eq!(js.text(), "export const a = 1");

    let css = h.raw("GET", "/assets/index-abc.css").await;
    assert_eq!(css.content_type(), "text/css; charset=utf-8");

    let svg = h.raw("GET", "/favicon.svg").await;
    assert_eq!(svg.status, StatusCode::OK);
    assert_eq!(svg.content_type(), "image/svg+xml");

    let _ = std::fs::remove_dir_all(&dir);
}

/// A hashed file may be kept for ever; the page that names it may not.
///
/// The failure this prevents shows up on the *second* deploy: a cached
/// `index.html` naming the previous build's assets, none of which are on the
/// cell any more, so the console is a blank page with four 404s behind it.
#[tokio::test]
async fn the_page_is_never_cached_and_the_hashed_files_always_are() {
    let dir = a_built_console("cache");
    let h = Harness::with_console(&dir);

    assert_eq!(h.raw("GET", "/").await.header("cache-control"), "no-cache");
    assert_eq!(
        h.raw("GET", "/assets/index-abc.js")
            .await
            .header("cache-control"),
        "public, max-age=31536000, immutable"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An asset that is not there is a 404, not the page.
///
/// Answering a missing bundle with HTML turns a broken build into a syntax
/// error reported against a line of someone else's minified JavaScript.
#[tokio::test]
async fn an_asset_that_is_not_there_says_so_rather_than_returning_the_page() {
    let dir = a_built_console("missing");
    let h = Harness::with_console(&dir);

    let gone = h.raw("GET", "/assets/index-nosuch.js").await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert!(!gone.text().contains("<!doctype"), "{}", gone.text());

    // And a request cannot walk out of the tree: the map is keyed by what was
    // found on disk, so there is no path to traverse.
    for asked in [
        "/assets/../../../etc/passwd",
        "/assets/..%2f..%2fetc%2fpasswd",
    ] {
        assert_ne!(h.raw("GET", asked).await.status, StatusCode::OK, "{asked}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A deep link still returns a console rather than a 404.
///
/// The React console routes in the hash, so the server sees `/` for
/// `#/c/instances`. This is for the other kind: a path somebody typed, or an
/// old link from when the console routed in the path.
#[tokio::test]
async fn a_deep_link_returns_the_console() {
    let dir = a_built_console("deep");
    let h = Harness::with_console(&dir);
    let deep = h.raw("GET", "/instances/i1").await;
    assert_eq!(deep.status, StatusCode::OK);
    assert!(deep.text().contains("id=\"root\""), "{}", deep.text());
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A cell with no built console is not broken.**
///
/// `cargo run` in a checkout, and every machine installed before the package
/// carried one, serve the page compiled into the binary. That page is the one
/// with no build step between its source and the screen, so it is also the
/// answer when the other console is the thing that is wrong.
#[tokio::test]
async fn a_cell_with_no_built_console_serves_the_one_compiled_in() {
    let h = Harness::new();
    let page = h.raw("GET", "/").await;
    assert_eq!(page.status, StatusCode::OK);
    assert_eq!(page.content_type(), "text/html; charset=utf-8");
    assert_eq!(page.text(), velstra_cloud_console::page_ref());

    // And there are no assets to serve, so asking for one is a 404 rather than
    // a page pretending to be JavaScript.
    assert_eq!(
        h.raw("GET", "/assets/index-abc.js").await.status,
        StatusCode::NOT_FOUND
    );
}

/// `/classic` is the console this binary carries, whatever `/` is serving.
///
/// A way back that does not depend on the thing it is a way back from, and one
/// somebody can remember without undoing an install.
#[tokio::test]
async fn the_classic_console_is_reachable_whichever_one_is_the_default() {
    let dir = a_built_console("classic");
    let h = Harness::with_console(&dir);

    let classic = h.raw("GET", "/classic").await;
    assert_eq!(classic.status, StatusCode::OK);
    assert_eq!(classic.text(), velstra_cloud_console::page_ref());

    // Still there on a cell that has no built console — it is the same page
    // `/` is already serving, and a fallback that disappears with the thing it
    // backs up is not one.
    let plain = Harness::new();
    assert_eq!(
        plain.raw("GET", "/classic").await.text(),
        velstra_cloud_console::page_ref()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The console is reachable without a token, built or not.
///
/// Demanding one to fetch the form that asks for it is a locked door with the
/// key inside. The existing console route is outside the auth layer on
/// purpose; the assets have to be too, or the page loads and renders nothing.
#[tokio::test]
async fn the_console_and_its_files_are_reachable_before_anyone_has_signed_in() {
    let dir = a_built_console("anon");
    let h = Harness::with_console(&dir);
    for path in [
        "/",
        "/classic",
        "/assets/index-abc.js",
        "/assets/index-abc.css",
        "/favicon.svg",
    ] {
        let answer = h.anonymous("GET", path).await;
        assert_eq!(answer.status, StatusCode::OK, "{path} needed a token");
    }
    // The API behind it still does not answer without one.
    assert_eq!(
        h.anonymous("GET", "/api/v1/projects").await.status,
        StatusCode::UNAUTHORIZED
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// **A guest's root disk is one nothing else is holding.**
///
/// Booting from a volume makes it the guest's root: the machine opens it
/// read-write at start and keeps it open while the guest runs. Two machines
/// with the same disk open is the corruption an attachment's finalizer exists
/// to prevent, and a boot disk is no different for being first.
#[tokio::test]
async fn a_boot_volume_is_refused_when_something_else_holds_it() {
    let h = Harness::new();
    two_nodes(&h).await;
    h.pool("local").await;
    for id in ["root-a", "root-b"] {
        let made = h
            .post(
                "projects/p1/volumes",
                json!({ "id": id, "spec": { "sizeGib": 5, "pool": "local" } }),
            )
            .await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    }

    // A volume that is there, held by nobody: the ordinary case.
    let made = h
        .post(
            "projects/p1/instances",
            json!({ "id": "web", "spec": {
                "vcpus": 1, "memoryMib": 512, "node": "node-a",
                "bootVolume": "projects/p1/volumes/root-a",
            }}),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    let back = h.get("projects/p1/instances/web").await;
    assert_eq!(
        back.body["spec"]["bootVolume"],
        json!("projects/p1/volumes/root-a"),
        "{:?}",
        back.body
    );

    // The same volume, for a second guest.
    let refused = h
        .post(
            "projects/p1/instances",
            json!({ "id": "web2", "spec": {
                "vcpus": 1, "memoryMib": 512, "node": "node-a",
                "bootVolume": "projects/p1/volumes/root-a",
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    let why = refused.body["error"]["message"]
        .as_str()
        .unwrap_or_default();
    assert!(why.contains("already boots from"), "{why}");
    assert_eq!(refused.body["error"]["field"], json!("spec.bootVolume"));

    // One that is attached, which is the same disk open twice by another route.
    let attached = h
        .post(
            "projects/p1/attachments",
            json!({ "id": "mount", "spec": {
                "volume": "projects/p1/volumes/root-b",
                "instance": "projects/p1/instances/web",
            }}),
        )
        .await;
    assert_eq!(attached.status, StatusCode::ACCEPTED, "{:?}", attached.body);
    let refused = h
        .post(
            "projects/p1/instances",
            json!({ "id": "web3", "spec": {
                "vcpus": 1, "memoryMib": 512, "node": "node-a",
                "bootVolume": "projects/p1/volumes/root-b",
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("is attached by"),
        "{:?}",
        refused.body
    );

    // And one that does not exist at all, said as what it is rather than as a
    // failure somewhere downstream.
    let refused = h
        .post(
            "projects/p1/instances",
            json!({ "id": "web4", "spec": {
                "vcpus": 1, "memoryMib": 512, "node": "node-a",
                "bootVolume": "projects/p1/volumes/never-made",
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("there is no volume called"),
        "{:?}",
        refused.body
    );

    // Another project's volume is not this project's to boot from.
    let refused = h
        .post(
            "projects/p1/instances",
            json!({ "id": "web5", "spec": {
                "vcpus": 1, "memoryMib": 512, "node": "node-a",
                "bootVolume": "projects/p2/volumes/root-a",
            }}),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::BAD_REQUEST,
        "{:?}",
        refused.body
    );
    assert!(
        refused.body["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("is not one of the volumes of projects/p1"),
        "{:?}",
        refused.body
    );
}

/// Registering a node on a cell that advertises itself answers with the whole
/// hand-off in one string — and the string carries what the six routes used
/// to: cell, region, node, addresses, certificate, credential. See
/// `docs/joining.md`.
#[tokio::test]
async fn a_registration_answers_with_a_join_token_when_the_cell_is_reachable() {
    let pem = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";
    let h = Harness::with_join(
        vec![
            "https://10.10.10.8:8443".into(),
            "https://horst:8443".into(),
        ],
        pem,
    );
    let made = h
        .post(
            "nodes",
            json!({ "id": "peter", "spec": { "schedulable": true } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let bare = made.body["nodeToken"].as_str().expect("a node token");
    let join = made.body["joinToken"].as_str().expect("a join token");
    let t = velstra_cloud_wire::join::JoinToken::decode(join).expect("decodes");
    assert_eq!(t.node, "peter");
    assert_eq!(t.cell, "cell-1");
    assert_eq!(t.region, "eu-central");
    assert_eq!(
        t.urls,
        vec!["https://10.10.10.8:8443", "https://horst:8443"]
    );
    assert_eq!(t.ca, pem);
    assert_eq!(
        t.token, bare,
        "the join token carries the same credential the bare field does"
    );
    assert!(t.pool.is_none());

    // A second credential for a machine that already exists, the same way.
    let again = h.post("nodes/peter:issueCredential", json!({})).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.body);
    let t2 = velstra_cloud_wire::join::JoinToken::decode(
        again.body["joinToken"]
            .as_str()
            .expect("a join token on re-issue"),
    )
    .expect("decodes");
    assert_eq!(t2.node, "peter");
    assert_ne!(t2.token, bare, "re-issue mints a fresh credential");

    // A pool's token names the pool and carries its own credential.
    let pool = h
        .post(
            "pools",
            json!({ "id": "local-2", "spec": { "accepting": true } }),
        )
        .await;
    assert_eq!(pool.status, StatusCode::ACCEPTED, "{}", pool.body);
    let tp = velstra_cloud_wire::join::JoinToken::decode(
        pool.body["joinToken"].as_str().expect("a pool join token"),
    )
    .expect("decodes");
    let p = tp.pool.expect("a pool credential");
    assert_eq!(p.id, "local-2");
    assert_eq!(p.token, pool.body["poolToken"].as_str().unwrap());
    assert!(
        tp.token.is_empty(),
        "a pool-only token carries no node credential"
    );
}

/// A cell that advertises nothing mints nothing — a token nobody could use
/// is worse than the field's absence, which the console reads as "not here".
#[tokio::test]
async fn a_cell_nobody_can_reach_mints_no_join_token() {
    let h = Harness::new();
    let made = h
        .post(
            "nodes",
            json!({ "id": "peter", "spec": { "schedulable": true } }),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    assert!(made.body["nodeToken"].is_string());
    assert!(made.body.get("joinToken").is_none(), "{}", made.body);
}

#[tokio::test]
async fn deleting_an_attachment_does_not_free_its_volume_before_release() {
    use velstra_cloud_model::resources::{
        AttachmentSpec, AttachmentStatus, NODE_RELEASE_FINALIZER,
    };
    let h = Harness::new();
    h.disk("p1", "v1").await;
    h.instance("p1", "i1", json!({"node": "node-a"})).await;
    h.instance("p1", "i2", json!({"node": "node-b"})).await;
    let first = h
        .post(
            "projects/p1/attachments",
            json!({"id": "a1", "spec": {
                "volume": "projects/p1/volumes/v1", "instance": "projects/p1/instances/i1"
            }}),
        )
        .await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "{}", first.body);
    let attachments: TypedStore<AttachmentSpec, AttachmentStatus> =
        TypedStore::new(h.store.clone(), "cell-1", "attachments");
    let mut held = attachments
        .get("projects/p1/attachments/a1")
        .await
        .unwrap()
        .unwrap();
    held.meta.add_finalizer(NODE_RELEASE_FINALIZER);
    held.meta.deleted_at = Some(velstra_cloud_model::meta::Timestamp::now());
    attachments
        .update(&held, &Writer::controller("test"))
        .await
        .unwrap();
    let second = h
        .post(
            "projects/p1/attachments",
            json!({"id": "a2", "spec": {
                "volume": "projects/p1/volumes/v1", "instance": "projects/p1/instances/i2"
            }}),
        )
        .await;
    assert_eq!(
        second.error_code(),
        "FAILED_PRECONDITION",
        "{}",
        second.body
    );
}

#[tokio::test]
async fn backup_restore_inherits_size_before_capacity_and_quota_checks() {
    use velstra_cloud_model::backup::{BackupSpec, BackupStatus};
    let h = Harness::new();
    h.post("projects", json!({"id":"p1", "spec":{"quota":{}}}))
        .await;
    h.pool("pool-a").await;
    h.pool("pool-b").await;
    let volume = h.volume("source", 3).await;
    assert_eq!(h.post("backup-targets", json!({"id":"archive","spec":{"kind":"directory","path":"/srv/archive","accepting":true}})).await.status, StatusCode::ACCEPTED);
    let made = h
        .post(
            "projects/p1/backups",
            json!({"id":"copy","spec":{"volume":volume,"target":"backup-targets/archive"}}),
        )
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
    let backups: TypedStore<BackupSpec, BackupStatus> =
        TypedStore::new(h.store.clone(), "cell-1", "backups");
    let name = "projects/p1/backups/copy";
    let mut backup = backups.get(name).await.unwrap().unwrap();
    backup.status.agent = Some("pool-a".into());
    backup.status.taken = true;
    backup.status.size_gib = 3;
    backups
        .update(&backup, &Writer::agent("pool-a"))
        .await
        .unwrap();
    for (id, taken, size, error) in [
        ("pending", false, 3, None),
        ("unknown-size", true, 0, None),
        ("damaged", true, 3, Some("checksum mismatch")),
    ] {
        let mut changed = backups.get(name).await.unwrap().unwrap();
        changed.status.taken = taken;
        changed.status.size_gib = size;
        changed.status.verify_error = error.map(str::to_string);
        backups
            .update(&changed, &Writer::agent("pool-a"))
            .await
            .unwrap();
        let refused = h
            .post(
                "projects/p1/volumes",
                json!({"id":id,"spec":{"pool":"pool-b","sourceBackup":name}}),
            )
            .await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{}", refused.body);
        assert_eq!(refused.field(), "spec.sourceBackup");
        assert_eq!(
            h.get(&format!("projects/p1/volumes/{id}")).await.status,
            StatusCode::NOT_FOUND
        );
    }
    let mut ready = backups.get(name).await.unwrap().unwrap();
    ready.status.taken = true;
    ready.status.size_gib = 3;
    ready.status.verify_error = None;
    backups
        .update(&ready, &Writer::agent("pool-a"))
        .await
        .unwrap();
    for (id, size) in [("inherited", None), ("zero", Some(0)), ("larger", Some(4))] {
        let mut spec = json!({"pool":"pool-b", "sourceBackup":name});
        if let Some(size) = size {
            spec["sizeGib"] = json!(size);
        }
        let made = h
            .post("projects/p1/volumes", json!({"id":id,"spec":spec}))
            .await;
        assert_eq!(made.status, StatusCode::ACCEPTED, "{}", made.body);
        let got = h.get(&format!("projects/p1/volumes/{id}")).await;
        assert_eq!(
            got.body["spec"]["sizeGib"],
            size.filter(|s| *s > 0).unwrap_or(3)
        );
    }
    let small = h
        .post(
            "projects/p1/volumes",
            json!({"id":"small","spec":{"pool":"pool-b","sourceBackup":name,"sizeGib":2}}),
        )
        .await;
    assert_eq!(small.field(), "spec.sizeGib", "{}", small.body);
    let mut pool = h.pools().get("pools/pool-b").await.unwrap().unwrap();
    pool.status.backend = "directory".into();
    pool.status.capacity_gib = 2;
    h.pools()
        .update(&pool, &Writer::agent("pool-b"))
        .await
        .unwrap();
    let full = h
        .post(
            "projects/p1/volumes",
            json!({"id":"full","spec":{"pool":"pool-b","sourceBackup":name}}),
        )
        .await;
    assert_eq!(full.status, StatusCode::BAD_REQUEST, "{}", full.body);
    assert_eq!(full.field(), "spec.sizeGib");
    h.patch("projects/p1", json!({"spec":{"quota":{"volumeGib":14}}}))
        .await;
    let limited = h
        .post(
            "projects/p1/volumes",
            json!({"id":"quota","spec":{"pool":"pool-a","sourceBackup":name}}),
        )
        .await;
    assert_ne!(
        limited.status,
        StatusCode::ACCEPTED,
        "restore bypassed quota: {}",
        limited.body
    );
    assert_eq!(
        h.get("projects/p1/volumes/quota").await.status,
        StatusCode::NOT_FOUND
    );
}

/// Two nodes act on a migration, each on what the other says about it. Sent back
/// as it is stored is no change, and everything beside the spec can be changed.
#[tokio::test]
async fn a_migration_cannot_be_changed_once_it_is_asked_for() {
    let h = Harness::new();
    two_nodes(&h).await;
    running_guest(&h).await;
    migrate(&h).await;
    let name = "projects/p1/migrations/m1";
    let before = h.get(name).await.body;
    for change in [
        json!({"toNode": "node-c"}),
        json!({"fromNode": "node-c"}),
        json!({"instance": "projects/p1/instances/i2"}),
        json!({"mode": "PostCopy"}),
        json!({"mode": "Reboot"}),
        json!({"timeoutS": 1}),
        json!({"downtimeMs": 1}),
        json!({"connections": 4}),
        json!({"toNode": null}),
    ] {
        let refused = h.patch(name, json!({ "spec": change })).await;
        assert!(
            refused.status.is_client_error(),
            "{change}: {:?}",
            refused.body
        );
        assert_eq!(h.get(name).await.body["spec"], before["spec"], "{change}");
    }
    let refused = h.patch(name, json!({"spec": {"toNode": "node-a"}})).await;
    let why = refused.body.to_string();
    assert!(why.contains("delete it and create a new one"), "{why}");

    let same = h
        .patch(
            name,
            json!({"spec": before["spec"], "meta": {"labels": {"why": "maintenance"}}}),
        )
        .await;
    assert!(same.status.is_success(), "{:?}", same.body);
    assert_eq!(
        same.body["meta"]["labels"]["why"],
        json!("maintenance"),
        "{:?}",
        same.body
    );
}

/// Six bytes in hexadecimal, and nothing besides.
#[tokio::test]
async fn the_mac_of_a_port_has_to_be_one() {
    let h = Harness::new();
    let port = |id: &str, mac: &str| {
        json!({ "id": id, "spec": {
            "network": "projects/p1/networks/n1", "subnet": "projects/p1/subnets/s1",
            "mac": mac
        } })
    };
    let bad = [
        "52:54:00:12:34:56,x=y",
        "52:54:00:12:34",
        "+2:54:00:12:34:56",
        "",
    ];
    for mac in bad {
        let refused = h.post("projects/p1/ports", port("bad", mac)).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{mac:?}");
        assert_eq!(refused.field(), "spec.mac");
    }
    let made = h
        .post("projects/p1/ports", port("web0", "52-54-00-AB-CD-EF"))
        .await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    for mac in bad {
        let change = json!({ "spec": { "mac": mac } });
        let refused = h.patch("projects/p1/ports/web0", change).await;
        assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{mac:?}");
    }
}

/// `+8` is a number in one language and an error in another.
#[tokio::test]
async fn a_prefix_length_that_is_not_digits_is_refused() {
    let h = Harness::new();
    let rules = |cidr: &str| {
        json!({ "rules": [{
            "direction": "ingress", "protocol": "tcp",
            "ports": { "from": 22, "to": 22 }, "remote": { "cidr": cidr }
        }] })
    };
    let bad = json!({ "id": "bad", "spec": rules("10.0.0.0/+8") });
    let refused = h.post("projects/p1/security-groups", bad).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert_eq!(refused.field(), "spec.rules[0]", "{:?}", refused.body);

    let good = json!({ "id": "good", "spec": rules("10.0.0.0/8") });
    let made = h.post("projects/p1/security-groups", good).await;
    assert_eq!(made.status, StatusCode::ACCEPTED, "{:?}", made.body);
    let change = json!({ "spec": rules("10.0.0.0/+8") });
    let refused = h.patch("projects/p1/security-groups/good", change).await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
}
