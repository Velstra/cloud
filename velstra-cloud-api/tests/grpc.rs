//! The two transports are one API.
//!
//! These tests do the same thing twice — once over REST, once over gRPC — and
//! insist on the same answer. That is the whole reason the handlers live in one
//! place, and it is worth nothing unless something checks it: a rule that holds
//! on one surface and not the other is discovered by a customer whose SDK
//! writes what a console refuses.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request as HttpRequest, StatusCode, header},
};
use futures::StreamExt;
use serde_json::{Value, json};
use tonic::Request;
use tower::ServiceExt;
use velstra_cloud_api::{Api, StaticTokenVerifier, TokenVerifier, grpc::Service};
use velstra_cloud_proto::v1::{
    self, CreateInstanceRequest, DeleteRequest, GetRequest, ListRequest, UpdateInstanceRequest,
    WatchRequest, compute_server::Compute, storage_server::Storage,
};
use velstra_cloud_store::{MemoryStore, Store};

const TOKEN: &str = "development-token";

struct Both {
    rest: Router,
    grpc: Service,
}

impl Both {
    fn new() -> Self {
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single(TOKEN));
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        // The harness acts as a cell operator: it registers nodes and creates
        // projects, which are the cell's and not any tenant's. Authorisation is
        // exercised on purpose in `tests/authz.rs` rather than incidentally
        // here.
        let api =
            Api::new(store, "eu-central", "cell-1", verifier).with_cell_admins(vec!["dev".into()]);
        Self {
            rest: velstra_cloud_api::rest::router(api.clone()),
            grpc: Service::new(api),
        }
    }

    async fn http(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = HttpRequest::builder()
            .method(method)
            .uri(format!("/api/v1/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json");
        let request = match body {
            Some(body) => request.body(Body::from(body.to_string())).unwrap(),
            None => request.body(Body::empty()).unwrap(),
        };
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

/// A call that carries the same bearer token the REST gateway takes.
fn signed<T>(message: T) -> Request<T> {
    let mut request = Request::new(message);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {TOKEN}").parse().unwrap());
    request
}

fn instance(name: &str, vcpus: u32) -> v1::Instance {
    v1::Instance {
        meta: Some(v1::Meta {
            name: name.to_string(),
            ..Default::default()
        }),
        spec: Some(v1::InstanceSpec {
            start_order: 0,
            machine_type: None,
            start_delay_s: 0,
            on_node_loss: Default::default(),
            console: false,
            devices: Vec::new(),
            vcpus,
            memory_mib: 2048,
            ..Default::default()
        }),
        status: None,
    }
}

async fn create(both: &Both, id: &str, vcpus: u32) -> v1::Operation {
    both.grpc
        .create_instance(signed(CreateInstanceRequest {
            parent: "projects/p1".into(),
            instance_id: id.into(),
            instance: Some(instance("", vcpus)),
        }))
        .await
        .expect("the create was refused")
        .into_inner()
}

#[tokio::test]
async fn an_object_created_over_grpc_is_the_object_rest_reads() {
    let both = Both::new();
    let operation = create(&both, "i1", 2).await;
    assert_eq!(
        operation.spec.as_ref().unwrap().target,
        "projects/p1/instances/i1"
    );
    assert_eq!(operation.spec.as_ref().unwrap().verb, "create");
    assert!(
        !operation.status.as_ref().unwrap().done,
        "done before anything reported"
    );

    let (status, body) = both.http("GET", "projects/p1/instances/i1", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["spec"]["vcpus"], json!(2));

    let over_grpc = both
        .grpc
        .get_instance(signed(GetRequest {
            name: "projects/p1/instances/i1".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    let meta = over_grpc.meta.as_ref().unwrap();
    assert_eq!(meta.name, body["meta"]["name"].as_str().unwrap());
    assert_eq!(
        meta.generation,
        body["meta"]["generation"].as_u64().unwrap()
    );
    assert_eq!(
        meta.revision,
        body["meta"]["revision"].as_str().unwrap(),
        "the two transports disagree about the revision a client would send back"
    );
}

#[tokio::test]
async fn a_change_over_one_transport_is_visible_over_the_other() {
    let both = Both::new();
    create(&both, "i1", 2).await;

    let updated = both
        .grpc
        .update_instance(signed(UpdateInstanceRequest {
            instance: Some(instance("projects/p1/instances/i1", 8)),
            revision: String::new(),
            update_mask: None,
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(updated.spec.as_ref().unwrap().vcpus, 8);
    assert_eq!(
        updated.meta.as_ref().unwrap().generation,
        2,
        "the generation did not move"
    );

    let (_, body) = both.http("GET", "projects/p1/instances/i1", None).await;
    assert_eq!(body["spec"]["vcpus"], json!(8));

    // …and back the other way, including the rule that an identical change
    // moves nothing.
    both.http(
        "PATCH",
        "projects/p1/instances/i1",
        Some(json!({ "spec": { "vcpus": 8 } })),
    )
    .await;
    let unchanged = both
        .grpc
        .get_instance(signed(GetRequest {
            name: "projects/p1/instances/i1".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(unchanged.meta.as_ref().unwrap().generation, 2);
}

#[tokio::test]
async fn both_transports_refuse_a_status_write() {
    let both = Both::new();
    create(&both, "i1", 2).await;

    let mut sent = instance("projects/p1/instances/i1", 2);
    sent.status = Some(v1::InstanceStatus {
        state: v1::InstanceState::Running as i32,
        ..Default::default()
    });
    let refused = both
        .grpc
        .update_instance(signed(UpdateInstanceRequest {
            instance: Some(sent),
            revision: String::new(),
            update_mask: None,
        }))
        .await
        .expect_err("gRPC accepted a status an agent had not reported");
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    assert!(
        refused.message().contains("status"),
        "the refusal did not name the half"
    );

    let (status, body) = both
        .http(
            "PATCH",
            "projects/p1/instances/i1",
            Some(json!({ "status": { "state": "Running" } })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["code"],
        json!("INVALID_ARGUMENT"),
        "the twins disagree"
    );
}

#[tokio::test]
async fn a_grpc_update_is_conditional_on_a_revision_the_way_if_match_is() {
    let both = Both::new();
    create(&both, "i1", 2).await;
    let read = both
        .grpc
        .get_instance(signed(GetRequest {
            name: "projects/p1/instances/i1".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    let stale = read.meta.as_ref().unwrap().revision.clone();

    both.http(
        "PATCH",
        "projects/p1/instances/i1",
        Some(json!({ "spec": { "vcpus": 4 } })),
    )
    .await;

    let refused = both
        .grpc
        .update_instance(signed(UpdateInstanceRequest {
            instance: Some(instance("projects/p1/instances/i1", 16)),
            revision: stale,
            update_mask: None,
        }))
        .await
        .expect_err("a stale write won");
    assert_eq!(refused.code(), tonic::Code::Aborted);
}

#[tokio::test]
async fn a_grpc_list_says_where_to_watch_from_and_the_watch_catches_up() {
    let both = Both::new();
    create(&both, "i1", 2).await;
    let listed = both
        .grpc
        .list_instances(signed(ListRequest {
            parent: "projects/p1".into(),
            node: String::new(),
            pool: String::new(),
            page_size: 0,
            page_token: String::new(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.instances.len(), 1);
    assert!(
        !listed.revision.is_empty(),
        "the list did not say where it ended"
    );

    create(&both, "i2", 2).await;

    let mut events = both
        .grpc
        .watch_instances(signed(WatchRequest {
            parent: "projects/p1".into(),
            from_revision: listed.revision,
            node: String::new(),
            pool: String::new(),
        }))
        .await
        .unwrap()
        .into_inner();
    let event = tokio::time::timeout(Duration::from_secs(2), events.next())
        .await
        .expect("the watch delivered nothing")
        .expect("the stream ended")
        .unwrap();
    assert_eq!(event.r#type, v1::EventType::Put as i32);
    assert_eq!(event.name, "projects/p1/instances/i2");
    assert_eq!(
        event.resource.unwrap().spec.unwrap().vcpus,
        2,
        "the event did not carry the object"
    );
}

#[tokio::test]
async fn a_delete_over_grpc_is_the_same_two_phases() {
    let both = Both::new();
    create(&both, "i1", 2).await;
    let deleted = both
        .grpc
        .delete_instance(signed(DeleteRequest {
            name: "projects/p1/instances/i1".into(),
            revision: String::new(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert!(
        deleted.meta.as_ref().unwrap().deleted_at.is_some(),
        "the answer did not carry the stamp that makes a delete visible"
    );

    let (status, _) = both.http("GET", "projects/p1/instances/i1", None).await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "nothing held it, so it should be gone"
    );
}

#[tokio::test]
async fn explain_placement_reads_the_same_over_both() {
    let both = Both::new();
    create(&both, "i1", 2).await;

    let (_, rest) = both
        .http("GET", "projects/p1/instances/i1:explainPlacement", None)
        .await;
    let grpc = both
        .grpc
        .explain_placement(signed(GetRequest {
            name: "projects/p1/instances/i1".into(),
        }))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(grpc.placed.is_none(), rest["placed"].is_null());
    assert_eq!(
        grpc.rejected.len(),
        rest["rejected"].as_array().unwrap().len()
    );
}

#[tokio::test]
async fn an_unsigned_grpc_call_gets_nowhere_either() {
    let both = Both::new();
    let refused = both
        .grpc
        .get_instance(Request::new(GetRequest {
            name: "projects/p1/instances/i1".into(),
        }))
        .await
        .expect_err("an unauthenticated call was served");
    assert_eq!(refused.code(), tonic::Code::Unauthenticated);
}

#[tokio::test]
async fn a_derived_field_is_derived_on_both_transports() {
    // The node an attachment takes from its instance is decided in the
    // handler, not in the REST skin — an SDK that had to fill it in itself
    // would be the one place the invariant could still be broken.
    let both = Both::new();
    let mut placed = instance("", 2);
    placed.spec.as_mut().unwrap().node = Some("node-a".into());
    both.grpc
        .create_instance(signed(CreateInstanceRequest {
            parent: "projects/p1".into(),
            instance_id: "i1".into(),
            instance: Some(placed),
        }))
        .await
        .expect("the instance was refused");

    // Both ends of an attachment have to be there, so the disk is made first.
    // It used to be a name nothing backed, which the API accepted — a hole
    // this fixture was quietly standing in.
    let (status, body) = both
        .http("POST", "pools", Some(json!({ "id": "local", "spec": {} })))
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    let (status, body) = both
        .http(
            "POST",
            "projects/p1/volumes",
            Some(json!({ "id": "v1", "spec": { "sizeGib": 1, "pool": "local" } })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");

    both.grpc
        .create_attachment(signed(v1::CreateAttachmentRequest {
            parent: "projects/p1".into(),
            attachment_id: "a1".into(),
            attachment: Some(v1::Attachment {
                meta: None,
                spec: Some(v1::AttachmentSpec {
                    volume: "projects/p1/volumes/v1".into(),
                    instance: "projects/p1/instances/i1".into(),
                    node: String::new(),
                    at: String::new(),
                    read_only: false,
                    limits: Default::default(),
                    only_on: None,
                }),
                status: None,
            }),
        }))
        .await
        .expect("the attachment was refused");

    let (_, body) = both.http("GET", "projects/p1/attachments/a1", None).await;
    assert_eq!(body["spec"]["node"], json!("node-a"));
}

/// gRPC `ListOperations` used to hand every operation in the cell to any
/// accepted token.
///
/// It called `who()` for the side effect of authenticating and then threw the
/// identity away, reaching for the API's unfiltered read. An operation names the
/// object it acted on, so what a tenant got back was every other tenant's
/// machines, volumes and networks and what was recently done to each. The REST
/// surface for the same collection has always gone through the authorised path,
/// which is precisely the two-surfaces-one-API asymmetry this file exists to
/// catch — and did not, because nothing here had ever listed operations as
/// somebody who is not an operator.
#[tokio::test]
async fn grpc_list_operations_shows_a_tenant_only_their_own() {
    use velstra_cloud_api::Identity;
    use velstra_cloud_proto::v1::operations_server::Operations;

    const OPERATOR_TOKEN: &str = "operator-token";
    const ADA_TOKEN: &str = "ada-token";

    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::new([
        (OPERATOR_TOKEN.to_string(), Identity::new("operator")),
        (ADA_TOKEN.to_string(), Identity::new("ada")),
    ]));
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let api =
        Api::new(store, "eu-central", "cell-1", verifier).with_cell_admins(vec!["operator".into()]);

    // Two projects; only p1 is Ada's.
    for (project, admin) in [("p1", "ada"), ("p2", "bob")] {
        api.create(
            "",
            "projects",
            &json!({"id": project, "spec": {
                "quota": {},
                "bindings": [{"role": "admin", "members": [admin]}]
            }}),
            &Identity::new("operator"),
        )
        .await
        .unwrap();
        // A create mints an operation, which is how operations come to exist.
        api.create(
            &format!("projects/{project}"),
            "networks",
            &json!({"id": format!("n-{admin}"), "spec": {"mtu": 1500}}),
            &Identity::new(admin),
        )
        .await
        .unwrap();
    }

    let grpc = Service::new(api);
    let as_ada = |message: ListRequest| {
        let mut request = Request::new(message);
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {ADA_TOKEN}").parse().unwrap(),
        );
        request
    };

    let listed = grpc
        .list_operations(as_ada(ListRequest {
            parent: String::new(),
            node: String::new(),
            pool: String::new(),
            page_size: 0,
            page_token: String::new(),
        }))
        .await
        .expect("a tenant may list operations")
        .into_inner();

    let names: Vec<String> = listed
        .operations
        .iter()
        .filter_map(|o| o.meta.as_ref().map(|m| m.name.clone()))
        .collect();
    assert!(
        !names.is_empty(),
        "the tenant was shown nothing at all, so this proves nothing"
    );
    assert!(
        names.iter().all(|n| !n.contains("/p2/")),
        "gRPC handed a tenant another tenant's operations: {names:?}"
    );
}

/// A tenant sends a port back over gRPC as it was read, with one change to it.
/// The message has a place for everything, also for what is the cell's.
#[tokio::test]
async fn a_tenant_changes_a_port_over_grpc_and_only_what_is_theirs() {
    use velstra_cloud_api::Identity;
    use velstra_cloud_proto::v1::{GetRequest, UpdatePortRequest, networking_server::Networking};

    const PORT: &str = "projects/p1/ports/web-0";
    let verifier = Arc::new(StaticTokenVerifier::new([(
        TOKEN.to_string(),
        Identity::new("ada"),
    )]));
    let api = Api::new(
        Arc::new(MemoryStore::new()),
        "eu-central",
        "cell-1",
        verifier,
    )
    .with_cell_admins(vec!["operator".into()]);
    let operator = Identity::new("operator");
    let hers = json!([{"role": "admin", "members": ["ada"]}]);
    for (parent, kind, body) in [
        (
            "",
            "projects",
            json!({"id": "p1", "spec": {"bindings": hers}}),
        ),
        ("projects/p1", "networks", json!({"id": "n1", "spec": {}})),
        (
            "projects/p1",
            "ports",
            json!({"id": "web-0", "spec": {
                "network": "projects/p1/networks/n1", "node": "hv-1", "rate_limit_mbit": 100
            }}),
        ),
    ] {
        api.create(parent, kind, &body, &operator).await.unwrap();
    }
    let grpc = Service::new(api);
    let name = PORT.to_string();
    let mut port = grpc
        .get_port(signed(GetRequest { name }))
        .await
        .unwrap()
        .into_inner();
    // The status is the agent's, and is not sent back.
    port.status = None;
    let update = |port: &v1::Port| {
        signed(UpdatePortRequest {
            port: Some(port.clone()),
            ..Default::default()
        })
    };
    let group = "projects/p1/security-groups/web".to_string();
    port.spec.as_mut().unwrap().security_groups = vec![group.clone()];
    let changed = grpc.update_port(update(&port)).await.unwrap().into_inner();
    assert_eq!(changed.spec.unwrap().security_groups, [group]);

    for (field, change) in [
        (
            "node",
            (|spec| spec.node = Some("hv-1".into())) as fn(&mut v1::PortSpec),
        ),
        ("rateLimitMbit", |spec| spec.rate_limit_mbit = Some(1000)),
        ("rateLimitMbit", |spec| spec.rate_limit_mbit = None),
    ] {
        let mut port = port.clone();
        change(port.spec.as_mut().unwrap());
        let refused = grpc.update_port(update(&port)).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{field}");
        assert!(refused.message().contains(field), "{}", refused.message());
    }
}

/// A mask keeps a gRPC update from writing what it did not come to change.
///
/// This is the defect the mask exists for. proto3 has no absent scalar, so an
/// update carrying a message means "make the object look like this" — and a
/// client resizing a guest writes its cloud-init at the same time, with
/// whatever it happened to be holding. First the damage, then the fix, in one
/// test so neither half can drift from the other.
#[tokio::test]
async fn a_mask_keeps_a_grpc_update_from_writing_its_neighbours() {
    let both = Both::new();
    create(&both, "i1", 2).await;
    // Something on the object that no resize should touch, written over REST
    // as a tenant would.
    both.http(
        "PATCH",
        "projects/p1/instances/i1",
        Some(json!({ "spec": { "userData": "#cloud-config\nthe tenant's own" } })),
    )
    .await;

    // Without a mask: the whole message wins, and the cloud-init the client
    // never set — because it could not — is gone.
    both.grpc
        .update_instance(signed(UpdateInstanceRequest {
            instance: Some(instance("projects/p1/instances/i1", 4)),
            revision: String::new(),
            update_mask: None,
        }))
        .await
        .unwrap();
    let (_, body) = both.http("GET", "projects/p1/instances/i1", None).await;
    assert_eq!(body["spec"]["vcpus"], json!(4));
    assert!(
        body["spec"]["userData"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "the unmasked update was supposed to overwrite it: {}",
        body["spec"]
    );

    // Put it back, then do the same resize with a mask.
    both.http(
        "PATCH",
        "projects/p1/instances/i1",
        Some(json!({ "spec": { "userData": "#cloud-config\nthe tenant's own" } })),
    )
    .await;
    both.grpc
        .update_instance(signed(UpdateInstanceRequest {
            instance: Some(instance("projects/p1/instances/i1", 8)),
            revision: String::new(),
            update_mask: Some(velstra_cloud_proto::prost_types::FieldMask {
                paths: vec!["spec.vcpus".into()],
            }),
        }))
        .await
        .unwrap();
    let (_, body) = both.http("GET", "projects/p1/instances/i1", None).await;
    assert_eq!(body["spec"]["vcpus"], json!(8), "the resize did not happen");
    assert_eq!(
        body["spec"]["userData"], "#cloud-config\nthe tenant's own",
        "the masked update wrote a field it did not name"
    );
}

/// A mask can take a field *off*, which is the one thing a field mask is for.
///
/// The path was checked against the request body, and sixteen spec fields
/// vanish from the wire at their default — deliberately, because that is what
/// makes an unmasked update leave what it did not send alone. So a mask naming
/// such a field found nothing there and was told the field does not exist:
///
///     update_mask { paths: "spec.flavor" }, flavor unset
///     → INVALID_ARGUMENT: update_mask names spec.flavor,
///       which is not a field of a instances
///
/// Taking a guest's flavor off, unsharing an image, detaching a floating IP —
/// every clearing operation was unreachable over masked gRPC, and the refusal
/// said the field was imaginary.
#[tokio::test]
async fn a_mask_can_take_a_field_off() {
    let both = Both::new();
    create(&both, "i1", 2).await;
    // The menu the guest orders from; a flavor a client names has to exist.
    both.http(
        "POST",
        "flavors",
        Some(json!({ "id": "m1-small", "spec": {
            "vcpus": 2, "memoryMib": 2048, "rootDiskGib": 10 } })),
    )
    .await;
    both.http(
        "PATCH",
        "projects/p1/instances/i1",
        Some(json!({ "spec": { "flavor": "m1-small" } })),
    )
    .await;
    let (_, body) = both.http("GET", "projects/p1/instances/i1", None).await;
    assert_eq!(
        body["spec"]["flavor"], "flavors/m1-small",
        "{}",
        body["spec"]
    );

    // The mask names it and the message leaves it unset: that is "clear it".
    both.grpc
        .update_instance(signed(UpdateInstanceRequest {
            instance: Some(instance("projects/p1/instances/i1", 2)),
            revision: String::new(),
            update_mask: Some(velstra_cloud_proto::prost_types::FieldMask {
                paths: vec!["spec.flavor".into()],
            }),
        }))
        .await
        .expect("a mask could not take a field off");

    let (_, body) = both.http("GET", "projects/p1/instances/i1", None).await;
    assert!(
        body["spec"]["flavor"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "the flavor is still there: {}",
        body["spec"]
    );
    // And nothing else moved: the mask named one field.
    assert_eq!(body["spec"]["vcpus"], json!(2));

    // A path that really is nothing is still refused — the guard the body
    // check was there to be.
    let refused = both
        .grpc
        .update_instance(signed(UpdateInstanceRequest {
            instance: Some(instance("projects/p1/instances/i1", 2)),
            revision: String::new(),
            update_mask: Some(velstra_cloud_proto::prost_types::FieldMask {
                paths: vec!["spec.flavour".into()],
            }),
        }))
        .await
        .expect_err("a misspelling was accepted once the guard learned to say yes");
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    assert!(
        refused.message().contains("spec.flavour"),
        "{}",
        refused.message()
    );
}

/// A mask naming a field nobody has is refused, with the path in the sentence.
///
/// A caller who writes `spec.vcpu` and is answered OK has been told their
/// change was made. This is the same rule the REST surface applies to an
/// unknown field.
#[tokio::test]
async fn a_mask_naming_nothing_is_refused_by_name() {
    let both = Both::new();
    create(&both, "i1", 2).await;

    let refused = both
        .grpc
        .update_instance(signed(UpdateInstanceRequest {
            instance: Some(instance("projects/p1/instances/i1", 4)),
            revision: String::new(),
            update_mask: Some(velstra_cloud_proto::prost_types::FieldMask {
                paths: vec!["spec.vcpu".into()],
            }),
        }))
        .await
        .expect_err("a mask naming nothing was accepted");
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    assert!(
        refused.message().contains("spec.vcpu"),
        "{}",
        refused.message()
    );
}

/// The same rule as over REST, with and without a mask.
#[tokio::test]
async fn a_migration_cannot_be_changed_over_grpc_either() {
    use velstra_cloud_model::{
        Resource, Writer,
        meta::{Meta, Placement, ResourceName},
        migration::{MigrationSpec, MigrationStatus},
    };
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single(TOKEN));
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
        .with_cell_admins(vec!["dev".into()]);
    let grpc = Service::new(api);
    let migrations: velstra_cloud_store::TypedStore<MigrationSpec, MigrationStatus> =
        velstra_cloud_store::TypedStore::new(store, "cell-1", "migrations");
    let name = "projects/p1/migrations/m1";
    let asked_for = MigrationSpec {
        instance: "projects/p1/instances/i1".into(),
        from_node: "node-a".into(),
        to_node: "node-b".into(),
        ..Default::default()
    };
    migrations
        .create(
            &Resource::new(
                Meta::new(
                    ResourceName::parse(name).unwrap(),
                    Placement::new("eu-central", "cell-1"),
                ),
                asked_for.clone(),
                MigrationStatus::default(),
            ),
            &Writer::controller("test"),
        )
        .await
        .unwrap();

    for mask in [None, Some(vec!["spec.to_node".to_string()])] {
        let mut changed = grpc
            .get_migration(signed(GetRequest { name: name.into() }))
            .await
            .unwrap()
            .into_inner();
        changed.spec.as_mut().unwrap().to_node = "node-c".into();
        changed.status = None;
        let refused = grpc
            .update_migration(signed(v1::UpdateMigrationRequest {
                migration: Some(changed),
                revision: String::new(),
                update_mask: mask
                    .clone()
                    .map(|paths| velstra_cloud_proto::prost_types::FieldMask { paths }),
            }))
            .await
            .expect_err("a changed migration was accepted");
        assert!(
            refused.message().contains("delete it and create a new one"),
            "{mask:?}: {refused:?}"
        );
        assert_eq!(migrations.get(name).await.unwrap().unwrap().spec, asked_for);
    }
}

/// What a field may name is one rule, however the object comes in.
#[tokio::test]
async fn both_transports_refuse_a_name_of_another_project() {
    use velstra_cloud_proto::v1::{
        CreatePortRequest, UpdatePortRequest, networking_server::Networking,
    };

    let both = Both::new();
    for project in ["p1", "p2"] {
        let body = json!({ "id": project, "spec": {} });
        both.http("POST", "projects", Some(body)).await;
        let network = json!({ "id": "n", "spec": {} });
        let path = format!("projects/{project}/networks");
        let (status, said) = both.http("POST", &path, Some(network)).await;
        assert!(status.is_success(), "{said}");
    }
    let on = |project: &str, group: &str| v1::PortSpec {
        network: format!("projects/{project}/networks/n"),
        security_groups: vec![format!("projects/{group}/security-groups/g")],
        ..Default::default()
    };
    let port = |name: &str, spec: v1::PortSpec| {
        Some(v1::Port {
            meta: Some(v1::Meta {
                name: name.into(),
                ..Default::default()
            }),
            spec: Some(spec),
            status: None,
        })
    };
    let make = |id: &str, spec: v1::PortSpec| {
        signed(CreatePortRequest {
            parent: "projects/p1".into(),
            port_id: id.into(),
            port: port("", spec),
        })
    };
    let refused = both.grpc.create_port(make("a", on("p2", "p1"))).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    assert!(refused.message().contains("spec.network"), "{refused}");
    both.grpc
        .create_port(make("a", on("p1", "p1")))
        .await
        .unwrap();
    let change = signed(UpdatePortRequest {
        port: port("projects/p1/ports/a", on("p1", "p2")),
        ..Default::default()
    });
    let refused = both.grpc.update_port(change).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);
    assert!(refused.message().contains("securityGroups"), "{refused}");

    let body = json!({ "id": "b", "spec": { "network": "projects/p2/networks/n" }});
    let (status, said) = both.http("POST", "projects/p1/ports", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    let body = json!({ "spec": { "securityGroups": ["projects/p2/security-groups/g"] }});
    let (status, said) = both.http("PATCH", "projects/p1/ports/a", Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
}

/// Whoever sends back an object as they read it writes no status, also where a
/// project reads less of it than is stored.
#[tokio::test]
async fn a_project_sends_a_guest_back_as_it_read_it() {
    use velstra_cloud_api::Identity;
    use velstra_cloud_model::{
        Condition,
        access::Writer,
        meta::ConditionStatus,
        resources::{InstanceSpec, InstanceStatus},
    };
    use velstra_cloud_proto::v1::GetRequest;
    use velstra_cloud_store::TypedStore;

    const GUEST: &str = "projects/p1/instances/web";
    let store: Arc<dyn velstra_cloud_store::Store> = Arc::new(MemoryStore::new());
    let verifier = Arc::new(StaticTokenVerifier::new([
        (TOKEN.to_string(), Identity::new("ada")),
        ("bobs".to_string(), Identity::new("bob")),
    ]));
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
        .with_cell_admins(vec!["operator".into()]);
    let operator = Identity::new("operator");
    let hers = json!([{"role": "admin", "members": ["ada"]}]);
    let project = json!({"id": "p1", "spec": {"bindings": hers}});
    let guest = json!({"id": "web", "spec": {"vcpus": 1, "memory_mib": 512, "node": "hv-1"}});
    for (parent, kind, body) in [
        ("", "projects", project),
        ("projects/p1", "instances", guest),
    ] {
        api.create(parent, kind, &body, &operator).await.unwrap();
    }
    let guests: TypedStore<InstanceSpec, InstanceStatus> =
        TypedStore::new(store, "cell-1", "instances");
    let mut stored = guests.get(GUEST).await.unwrap().unwrap();
    stored.status.node = Some("hv-1".into());
    stored.status.conditions = vec![Condition::new(
        "HostActions",
        ConditionStatus::False,
        "ActionFailed",
        "hv-1 did not answer",
        1,
    )];
    guests
        .update(&stored, &Writer::agent("hv-1"))
        .await
        .unwrap();

    let grpc = Service::new(api);
    let get = GetRequest { name: GUEST.into() };
    let mut read = grpc.get_instance(signed(get)).await.unwrap().into_inner();
    let update = |instance: &v1::Instance| {
        signed(UpdateInstanceRequest {
            instance: Some(instance.clone()),
            ..Default::default()
        })
    };
    let as_bob = |instance: &v1::Instance| {
        let mut request = update(instance);
        let token = "Bearer bobs".parse().unwrap();
        request.metadata_mut().insert("authorization", token);
        request
    };
    read.spec.as_mut().unwrap().vcpus = 2;
    grpc.update_instance(update(&read)).await.unwrap();
    let after = guests.get(GUEST).await.unwrap().unwrap();
    assert_eq!(after.spec.vcpus, 2);
    assert_eq!(after.spec.node.as_deref(), Some("hv-1"));
    assert_eq!(after.status, stored.status, "the status is as it was");

    // Anything else in it is still an attempt to write it. What is stored is no
    // exception: the answer would say that it is what is stored.
    let mut answers = Vec::new();
    for node in ["hv-1", "hv-2"] {
        let mut guessed = v1::Instance::from(&after);
        guessed.status.as_mut().unwrap().node = Some(node.into());
        guessed.spec.as_mut().unwrap().node = None;
        let refused = grpc.update_instance(update(&guessed)).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{refused}");
        answers.push(refused.message().to_string());
    }
    assert_eq!(answers[0], answers[1]);
    read.status.as_mut().unwrap().console_bytes = 7;
    let refused = grpc.update_instance(update(&read)).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::InvalidArgument);

    // Whoever may not read the guest hears the same of the right status and a wrong one.
    let mut answers = Vec::new();
    for bytes in [0, 7] {
        let mut sent = v1::Instance::from(&after);
        sent.status.as_mut().unwrap().console_bytes = bytes;
        let refused = grpc.update_instance(as_bob(&sent)).await.unwrap_err();
        assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused}");
        answers.push(refused.message().to_string());
    }
    assert_eq!(answers[0], answers[1]);
}

/// The place of a disk is not told either, and a client that sends the object back
/// does not say anything about it.
#[tokio::test]
async fn a_project_sends_a_disk_back_as_it_read_it() {
    use velstra_cloud_api::Identity;
    use velstra_cloud_model::{
        access::Writer,
        meta::{Meta, Placement, ResourceName},
        resources::{
            Attachment, AttachmentSpec, AttachmentStatus, Volume, VolumeSpec, VolumeStatus,
        },
    };
    use velstra_cloud_proto::v1::{UpdateAttachmentRequest, UpdateVolumeRequest};
    use velstra_cloud_store::TypedStore;

    const PLACE: &str = "rbd:pool-7/v-1";
    const VOLUME: &str = "projects/p1/volumes/v";
    const DISK: &str = "projects/p1/attachments/d";
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let ada = [(TOKEN.to_string(), Identity::new("ada"))];
    let verifier = Arc::new(StaticTokenVerifier::new(ada));
    let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
        .with_cell_admins(vec!["operator".into()]);
    let hers = json!([{"role": "admin", "members": ["ada"]}]);
    let project = json!({"id": "p1", "spec": {"bindings": hers}});
    let operator = Identity::new("operator");
    let made = api.create("", "projects", &project, &operator).await;
    made.unwrap();

    let meta = |name| {
        let name = ResourceName::parse(name).unwrap();
        Meta::new(name, Placement::new("eu-central", "cell-1"))
    };
    let volumes: TypedStore<VolumeSpec, VolumeStatus> =
        TypedStore::new(store.clone(), "cell-1", "volumes");
    let spec = VolumeSpec {
        size_gib: 1,
        pool: "nvme".into(),
        ..Default::default()
    };
    let status = VolumeStatus {
        provisioned: true,
        at: Some(PLACE.into()),
        ..Default::default()
    };
    let volume = Volume::new(meta(VOLUME), spec, status);
    volumes
        .create(&volume, &Writer::controller("test"))
        .await
        .unwrap();
    let disks: TypedStore<AttachmentSpec, AttachmentStatus> =
        TypedStore::new(store, "cell-1", "attachments");
    let spec = AttachmentSpec {
        volume: VOLUME.into(),
        instance: "projects/p1/instances/web".into(),
        node: "hv-1".into(),
        at: PLACE.into(),
        ..Default::default()
    };
    let disk = Attachment::new(meta(DISK), spec, Default::default());
    disks
        .create(&disk, &Writer::controller("test"))
        .await
        .unwrap();

    let grpc = Service::new(api);
    let get = |name: &str| signed(GetRequest { name: name.into() });
    let mut read = grpc.get_volume(get(VOLUME)).await.unwrap().into_inner();
    assert_eq!(read.status.as_ref().unwrap().at, None);
    read.spec.as_mut().unwrap().size_gib = 2;
    let update = UpdateVolumeRequest {
        volume: Some(read),
        ..Default::default()
    };
    grpc.update_volume(signed(update)).await.unwrap();
    let after = volumes.get(VOLUME).await.unwrap().unwrap();
    assert_eq!(after.spec.size_gib, 2);
    assert_eq!(after.status, volume.status);

    let all = ListRequest {
        parent: "projects/p1".into(),
        ..Default::default()
    };
    let listed = grpc.list_attachments(signed(all)).await.unwrap();
    let mut read = grpc.get_attachment(get(DISK)).await.unwrap().into_inner();
    assert_eq!(listed.into_inner().attachments, [read.clone()]);
    assert_eq!(read.spec.as_ref().unwrap().node, "");
    assert_eq!(read.spec.as_ref().unwrap().at, "");
    read.spec.as_mut().unwrap().read_only = true;
    let update = UpdateAttachmentRequest {
        attachment: Some(read),
        ..Default::default()
    };
    grpc.update_attachment(signed(update)).await.unwrap();
    let after = disks.get(DISK).await.unwrap().unwrap();
    assert!(after.spec.read_only);
    assert_eq!((&*after.spec.at, &*after.spec.node), (PLACE, "hv-1"));
}
