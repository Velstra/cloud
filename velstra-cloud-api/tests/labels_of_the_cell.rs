//! The labels that say which node may run a guest outlive every change of a project.
//!
//! A project does not read them, so what it sends back lacks them. Were they lost by
//! that, two nodes could each take the guest for theirs.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Router,
    body::Body,
    http::{Request as HttpRequest, StatusCode, header},
};
use serde_json::{Value, json};
use tonic::Request;
use tower::ServiceExt;
use velstra_cloud_api::{
    Api, Identity, StaticTokenVerifier, grpc::Service, rest::router as rest_router,
};
use velstra_cloud_model::{
    access::Writer,
    ha::FENCED_FROM_LABEL,
    handover::HANDED_OVER_LABEL,
    resources::{Instance, InstanceSpec, InstanceStatus, NODE_RELEASE_FINALIZER},
};
use velstra_cloud_proto::{
    prost_types::FieldMask,
    v1::{self, GetRequest, UpdateInstanceRequest, compute_server::Compute},
};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

const GUEST: &str = "projects/p1/instances/web";
const NODE: &str = "hv-1";
const ADA: &str = "ada";
const OPERATOR: &str = "operator";

struct Cell {
    rest: Router,
    grpc: Service,
    guests: TypedStore<InstanceSpec, InstanceStatus>,
}

impl Cell {
    /// Ada's project with one guest that was taken from a node and handed to another.
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let tokens = [ADA, OPERATOR].map(|who| (who.to_string(), Identity::new(who)));
        let verifier = Arc::new(StaticTokenVerifier::new(tokens));
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec![OPERATOR.into()]);
        let hers = json!([{ "role": "admin", "members": [ADA] }]);
        let project = json!({ "id": "p1", "spec": { "bindings": hers } });
        let operator = Identity::new(OPERATOR);
        let made = api.create("", "projects", &project, &operator).await;
        made.unwrap();
        let cell = Self {
            rest: rest_router(api.clone()),
            grpc: Service::new(api),
            guests: TypedStore::new(store, "cell-1", "instances"),
        };
        assert_eq!(cell.create().await.0, StatusCode::ACCEPTED);
        let mut guest = cell.stored().await;
        guest.meta.labels = [
            (FENCED_FROM_LABEL, "hv-8,hv-9"),
            (HANDED_OVER_LABEL, NODE),
            ("tier", "front"),
        ]
        .map(|(label, value)| (label.to_string(), value.to_string()))
        .into();
        guest.spec.node = Some(NODE.into());
        guest.meta.generation += 1;
        guest.meta.finalizers = vec![NODE_RELEASE_FINALIZER.to_string()];
        let writer = Writer::controller("test");
        cell.guests.update(&guest, &writer).await.unwrap();
        cell
    }

    async fn create(&self) -> (StatusCode, Value) {
        let body = json!({ "id": "web", "spec": { "vcpus": 1, "memoryMib": 512 } });
        self.http("POST", "projects/p1/instances", Some(body)).await
    }

    async fn http(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = HttpRequest::builder()
            .method(method)
            .uri(format!("/api/v1/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {ADA}"))
            .header(header::CONTENT_TYPE, "application/json");
        let body = body.map_or(Body::empty(), |body| Body::from(body.to_string()));
        let answer = self.rest.clone().oneshot(request.body(body).unwrap()).await;
        let answer = answer.unwrap();
        let status = answer.status();
        let bytes = axum::body::to_bytes(answer.into_body(), 1 << 20).await;
        let said = serde_json::from_slice(&bytes.unwrap()).unwrap_or(Value::Null);
        (status, said)
    }

    async fn stored(&self) -> Instance {
        self.guests.get(GUEST).await.unwrap().unwrap()
    }

    /// Both labels are as they were, beside those that the project has.
    async fn assert_kept(&self, own: &[(&str, &str)], what: &str) {
        let mut want = BTreeMap::from([
            (FENCED_FROM_LABEL.to_string(), "hv-8,hv-9".to_string()),
            (HANDED_OVER_LABEL.to_string(), NODE.to_string()),
        ]);
        want.extend(own.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        assert_eq!(self.stored().await.meta.labels, want, "{what}");
    }

    async fn read_over_grpc(&self) -> v1::Instance {
        let get = GetRequest { name: GUEST.into() };
        let read = self.grpc.get_instance(signed(get)).await;
        read.unwrap().into_inner()
    }

    async fn update(&self, guest: &v1::Instance, mask: &[&str]) -> Result<(), Box<tonic::Status>> {
        let paths: Vec<String> = mask.iter().map(|path| path.to_string()).collect();
        let request = UpdateInstanceRequest {
            instance: Some(guest.clone()),
            update_mask: (!paths.is_empty()).then_some(FieldMask { paths }),
            ..Default::default()
        };
        let answer = self.grpc.update_instance(signed(request)).await;
        let answer = answer.map_err(Box::new)?;
        let labels = answer.into_inner().meta.unwrap().labels;
        assert!(!labels.contains_key(FENCED_FROM_LABEL), "{labels:?}");
        assert!(!labels.contains_key(HANDED_OVER_LABEL), "{labels:?}");
        Ok(())
    }
}

fn signed<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    let token = format!("Bearer {ADA}").parse().unwrap();
    request.metadata_mut().insert("authorization", token);
    request
}

/// What Ada reads has her own label and neither of the two.
fn assert_not_told(labels: &Value) {
    assert_eq!(labels, &json!({ "tier": "front" }));
}

#[tokio::test]
async fn a_guest_that_is_sent_back_whole_over_rest_keeps_them() {
    let cell = Cell::new().await;
    let (_, mut read) = cell.http("GET", GUEST, None).await;
    assert_not_told(&read["meta"]["labels"]);
    read["spec"]["vcpus"] = json!(2);

    // Nothing replaces an object: there is no such request.
    let (status, _) = cell.http("PUT", GUEST, Some(read.clone())).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(cell.stored().await.spec.vcpus, 1);
    cell.assert_kept(&[("tier", "front")], "a PUT").await;

    let labels = &read["meta"]["labels"];
    let sent = json!({ "meta": { "labels": labels }, "spec": read["spec"] });
    let (status, said) = cell.http("PATCH", GUEST, Some(sent)).await;
    assert_eq!(status, StatusCode::OK, "{said}");
    assert_not_told(&said["meta"]["labels"]);
    assert_eq!(cell.stored().await.spec.vcpus, 2);
    cell.assert_kept(&[("tier", "front")], "a PATCH").await;
}

#[tokio::test]
async fn a_change_of_all_labels_over_rest_keeps_them() {
    let cell = Cell::new().await;
    for (labels, own) in [
        (json!({ "tier": "back" }), &[("tier", "back")][..]),
        (json!({}), &[("tier", "back")]),
        (json!({ "tier": null, "team": "a" }), &[("team", "a")]),
        (json!({ "team": null }), &[]),
    ] {
        let body = json!({ "meta": { "labels": labels } });
        let (status, said) = cell.http("PATCH", GUEST, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{labels}: {said}");
        cell.assert_kept(own, &labels.to_string()).await;
    }
    // What is no map of labels does not take the map away.
    for labels in [json!(null), json!([]), json!("")] {
        let body = json!({ "meta": { "labels": labels } });
        let (status, said) = cell.http("PATCH", GUEST, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{labels}: {said}");
        cell.assert_kept(&[], &labels.to_string()).await;
    }
}

#[tokio::test]
async fn a_guest_that_is_sent_back_over_grpc_keeps_them() {
    let cell = Cell::new().await;
    let mut read = cell.read_over_grpc().await;
    let labels = &read.meta.as_ref().unwrap().labels;
    assert_not_told(&json!(labels));

    read.spec.as_mut().unwrap().vcpus = 2;
    cell.update(&read, &[]).await.unwrap();
    assert_eq!(cell.stored().await.spec.vcpus, 2);
    cell.assert_kept(&[("tier", "front")], "the whole guest")
        .await;
    for (vcpus, mask) in [(3, "spec"), (4, "spec.vcpus"), (5, "*")] {
        read.spec.as_mut().unwrap().vcpus = vcpus;
        cell.update(&read, &[mask]).await.unwrap();
        let spec = cell.stored().await.spec;
        assert_eq!(spec.vcpus, vcpus, "{mask}");
        assert_eq!(spec.node.as_deref(), Some(NODE), "{mask}");
        cell.assert_kept(&[("tier", "front")], mask).await;
    }

    let labels = &mut read.meta.as_mut().unwrap().labels;
    labels.insert("tier".into(), "back".into());
    for mask in ["meta.labels", "meta", "*"] {
        cell.update(&read, &[mask]).await.unwrap();
        cell.assert_kept(&[("tier", "back")], mask).await;
    }
    read.meta.as_mut().unwrap().labels.clear();
    for mask in ["meta.labels", "meta", "*"] {
        cell.update(&read, &[mask]).await.unwrap();
        cell.assert_kept(&[("tier", "back")], mask).await;
    }
    // Whoever names the machine itself still says something about it.
    for mask in [&["spec.node"][..], &["spec", "spec.node"]] {
        for node in [None, Some(NODE.to_string())] {
            read.spec.as_mut().unwrap().node = node;
            let refused = cell.update(&read, mask).await.unwrap_err();
            assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{mask:?}");
        }
    }
    read.spec.as_mut().unwrap().node = None;
    // A mask can take a field off, and this is none that a project has.
    for label in [FENCED_FROM_LABEL, HANDED_OVER_LABEL] {
        let mask = format!("meta.labels.{label}");
        let refused = cell.update(&read, &[&mask]).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused}");
        cell.assert_kept(&[("tier", "back")], &mask).await;
    }
}

/// A mask changes the label it names, and none that is only spelled like it.
#[tokio::test]
async fn a_mask_changes_the_one_label_it_names() {
    let cell = Cell::new().await;
    let mut read = cell.read_over_grpc().await;
    let mut own = BTreeMap::from([
        ("cost_center", "7"),
        ("costCenter", "8"),
        ("app.example/tier", "front"),
        ("tier", "front"),
    ]);
    let set = |own: &BTreeMap<&str, &str>| {
        own.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    read.meta.as_mut().unwrap().labels = set(&own);
    cell.update(&read, &["meta.labels"]).await.unwrap();

    // Each is taken off with a message that does not have it any more, or not at all.
    for label in ["costCenter", "app.example/tier", "tier"] {
        own.remove(label);
        for has_the_others in [true, false] {
            let labels = &mut read.meta.as_mut().unwrap().labels;
            *labels = if has_the_others {
                set(&own)
            } else {
                set(&BTreeMap::new())
            };
            let mask = format!("meta.labels.{label}");
            cell.update(&read, &[&mask]).await.unwrap();
            let own: Vec<_> = own.iter().map(|(k, v)| (*k, *v)).collect();
            cell.assert_kept(&own, &mask).await;
        }
    }
    let labels = &mut read.meta.as_mut().unwrap().labels;
    labels.insert("app.example/tier".into(), "back".into());
    cell.update(&read, &["meta.labels.app.example/tier"])
        .await
        .unwrap();
    let own = [("cost_center", "7"), ("app.example/tier", "back")];
    cell.assert_kept(&own, "a label with a dot").await;
}

/// While a node may still have the guest, its name and its labels stay. The next guest
/// of that name was nowhere yet and has neither.
#[tokio::test]
async fn a_deleted_guest_keeps_them_and_the_next_of_its_name_has_none() {
    let cell = Cell::new().await;
    let mut guest = cell.stored().await;
    guest.status.node = Some(NODE.into());
    let agent = Writer::agent(NODE);
    cell.guests.update(&guest, &agent).await.unwrap();

    let (status, said) = cell.http("DELETE", GUEST, None).await;
    assert!(status.is_success(), "{said}");
    let going = cell.stored().await;
    assert!(going.meta.is_deleting());
    cell.assert_kept(&[("tier", "front")], "a delete").await;
    let (status, said) = cell.create().await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    cell.assert_kept(&[("tier", "front")], "a refused create")
        .await;

    let revision = going.meta.revision;
    let controller = Writer::controller("test");
    let gone = cell.guests.delete(GUEST, revision, &controller).await;
    gone.unwrap();
    let (status, said) = cell.create().await;
    assert_eq!(status, StatusCode::ACCEPTED, "{said}");
    let next = cell.stored().await;
    assert_ne!(next.meta.uid, going.meta.uid);
    assert!(next.meta.labels.is_empty(), "{:?}", next.meta.labels);
}
