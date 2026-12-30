//! Addresses people choose themselves: for a port, a balancer, a public address.
//!
//! A node puts them on a bridge or into its routing table, so one is taken only when
//! its subnet is known, has it, and nobody else and no machine of the cell does.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_api::{Api, ApiError, Code, Identity, StaticTokenVerifier};
use velstra_cloud_model::{
    access::Writer,
    meta::{Meta, Placement, ResourceName},
    resources::{
        FloatingIpSpec, FloatingIpStatus, HostNetwork, NodeSpec, NodeStatus, Resource, SubnetSpec,
        SubnetStatus,
    },
};
use velstra_cloud_store::{Expect, MemoryStore, Store, TypedStore, key_for};

const CELL: &str = "cell-1";
const OURS: &str = "projects/p1";
const THEIRS: &str = "projects/p2";
const SUBNET: &str = "projects/p1/subnets/s1";
const PUBLIC: &str = "subnets/public";
const TENANT: &str = "ada";

fn who(subject: &str) -> Identity {
    Identity::new(subject)
}

fn name(text: &str) -> ResourceName {
    ResourceName::parse(text).unwrap()
}

async fn make(api: &Api, parent: &str, kind: &str, id: &str, spec: Value) -> Result<(), ApiError> {
    let body = json!({"id": id, "spec": spec});
    api.create(parent, kind, &body, &who("ops")).await.map(drop)
}

fn subnet(network: &str, cidr: &str, gateway: &str) -> Value {
    json!({"network": network, "cidr": cidr, "gateway": gateway, "dns": [], "reserved": []})
}

/// Two projects, a subnet of the first, and a public range of the cell. Both may have
/// public addresses.
async fn cell() -> (Arc<dyn Store>, Api) {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let verifier = Arc::new(StaticTokenVerifier::single("t"));
    let api =
        Api::new(store.clone(), "eu-central", CELL, verifier).with_cell_admins(vec!["ops".into()]);
    for id in ["p1", "p2"] {
        let spec = json!({"quota": {}, "policy": {"floating_ips": true},
                          "bindings": [{"role": "editor", "members": [TENANT]}]});
        make(&api, "", "projects", id, spec).await.unwrap();
        let parent = format!("projects/{id}");
        make(&api, &parent, "networks", "n1", json!({}))
            .await
            .unwrap();
    }
    let ours = subnet("projects/p1/networks/n1", "10.0.0.0/24", "10.0.0.1");
    make(&api, OURS, "subnets", "s1", ours).await.unwrap();
    make(&api, "", "networks", "public", json!({"external": true}))
        .await
        .unwrap();
    let public = subnet("networks/public", "203.0.113.0/24", "203.0.113.1");
    make(&api, "", "subnets", "public", public).await.unwrap();
    (store, api)
}

/// What each kind that holds an address looks like with this one.
fn pins(subnet: &str, address: &str) -> [(&'static str, &'static str, Value); 3] {
    let network = "projects/p1/networks/n1";
    let listener = json!({"protocol": "Tcp", "port": 443, "member_port": 8080});
    [
        (
            "ports",
            "address",
            json!({"network": network, "subnet": subnet, "address": address}),
        ),
        (
            "floatingips",
            "address",
            json!({"subnet": subnet, "address": address}),
        ),
        (
            "load-balancers",
            "vip",
            json!({"network": network, "subnet": subnet, "vip": address, "members": [],
                   "listeners": [listener]}),
        ),
    ]
}

/// Leave of an object what `spec` has, which is too little to read it.
async fn spoil(store: &Arc<dyn Store>, object: &str, spec: Value) {
    let name = name(object);
    let key = key_for(CELL, name.collection(), object);
    let bytes = json!({ "meta": { "name": object }, "spec": spec }).to_string();
    store
        .put(&key, bytes.into_bytes(), Expect::Any)
        .await
        .unwrap();
}

async fn cidr_of(store: &Arc<dyn Store>) -> String {
    let subnets: TypedStore<SubnetSpec, SubnetStatus> =
        TypedStore::new(store.clone(), CELL, "subnets");
    subnets.get(SUBNET).await.unwrap().unwrap().spec.cidr
}

#[tokio::test]
async fn an_address_is_chosen_in_a_subnet_that_is_there_and_has_it() {
    let (store, api) = cell().await;
    let elsewhere = "projects/p1/subnets/not-there";
    let broken = "projects/p1/subnets/broken";
    let second = subnet("projects/p1/networks/n1", "10.0.2.0/24", "10.0.2.1");
    make(&api, OURS, "subnets", "broken", second).await.unwrap();
    spoil(&store, broken, json!({})).await;
    for (subnet, address) in [
        (elsewhere, "10.0.0.9"),
        (broken, "10.0.2.9"),
        (SUBNET, "10.0.1.9"),
        (SUBNET, "10.0.0.9/24"),
        (SUBNET, "nine"),
        ("", "10.0.0.9"),
    ] {
        for (kind, _, spec) in pins(subnet, address) {
            // One without a subnet gets one of the public ones.
            let refused = make(&api, OURS, kind, "x", spec).await;
            assert!(refused.is_err(), "{kind} {address} in `{subnet}`");
        }
    }
    for (n, (kind, field, _)) in pins(SUBNET, "").into_iter().enumerate() {
        let (_, _, spec) = pins(SUBNET, &format!("10.0.0.{}", n + 9))[n].clone();
        make(&api, OURS, kind, "x", spec).await.unwrap();
        // The same on the way to another address or another subnet.
        let object = name(&format!("{OURS}/{kind}/x"));
        for change in [
            json!({field: "10.0.1.9"}),
            json!({"subnet": elsewhere}),
            json!({"subnet": broken}),
        ] {
            let body = json!({ "spec": change });
            let refused = api.patch(&object, &body, None, &who("ops")).await;
            assert!(refused.is_err(), "{object} {body}");
        }
    }
}

/// Where the machines reach each other and what they need. Nobody is told what is there.
#[tokio::test]
async fn no_address_of_a_machine_is_chosen() {
    let (store, api) = cell().await;
    let kept = |range: &str| HostNetwork {
        interface: String::new(),
        range: range.into(),
    };
    let status = NodeStatus {
        console_endpoint: "10.0.0.21:9443".into(),
        reached_at: vec!["10.0.0.22".into()],
        host_networks: vec![kept("10.0.0.23/32"), kept("10.0.0.128/25")],
        ..Default::default()
    };
    let meta = Meta::new(name("nodes/a"), Placement::new("eu-central", CELL));
    let node = Resource::new(meta, NodeSpec::default(), status);
    let nodes: TypedStore<NodeSpec, NodeStatus> = TypedStore::new(store.clone(), CELL, "nodes");
    nodes
        .create(&node, &Writer::controller("test"))
        .await
        .unwrap();
    for address in ["10.0.0.21", "10.0.0.22", "10.0.0.23"] {
        for (kind, _, spec) in pins(SUBNET, address) {
            let refused = make(&api, OURS, kind, "x", spec).await.unwrap_err();
            assert_eq!(refused.code, Code::FailedPrecondition, "{kind} {address}");
            assert!(!refused.message.contains("nodes/a"), "{}", refused.message);
        }
    }
    let (kind, _, spec) = pins(SUBNET, "10.0.0.24")[0].clone();
    make(&api, OURS, kind, "x", spec).await.unwrap();
}

/// A range of the cell is counted over every project that uses it.
#[tokio::test]
async fn a_public_address_of_another_project_is_not_chosen() {
    let (store, api) = cell().await;
    let spec = json!({"subnet": PUBLIC, "address": "203.0.113.7"});
    make(&api, THEIRS, "floatingips", "theirs", spec.clone())
        .await
        .unwrap();
    let refused = make(&api, OURS, "floatingips", "ours", spec.clone()).await;
    let refused = refused.unwrap_err();
    assert_eq!(refused.code, Code::FailedPrecondition);
    assert!(!refused.message.contains("p2"), "{}", refused.message);
    // Nor while the other cannot be read, whether or not it still says which it has.
    for (left, others_are_free) in [(spec.clone(), true), (json!({"subnet": PUBLIC}), false)] {
        spoil(&store, "projects/p2/floatingips/theirs", left).await;
        let (kind, _, same) = pins(PUBLIC, "203.0.113.7")[2].clone();
        let same = make(&api, OURS, kind, "ours", same).await;
        assert_eq!(same.unwrap_err().code, Code::FailedPrecondition);
        let (_, _, beside) = pins(PUBLIC, "203.0.113.8")[2].clone();
        let beside = make(&api, OURS, kind, "beside", beside).await;
        assert_eq!(beside.is_ok(), others_are_free, "{beside:?}");
    }
}

/// Its address is one of that subnet, and may be in use on a node.
#[tokio::test]
async fn a_floating_ip_with_an_address_keeps_its_subnet() {
    let (store, api) = cell().await;
    let second = subnet("networks/public", "198.51.100.0/24", "198.51.100.1");
    make(&api, "", "subnets", "other", second).await.unwrap();
    const FIP: &str = "projects/p1/floatingips/web";
    let spec = json!({"subnet": PUBLIC});
    make(&api, OURS, "floatingips", "web", spec).await.unwrap();
    let change = async |spec: Value| {
        let body = json!({ "spec": spec });
        api.patch(&name(FIP), &body, None, &who(TENANT))
            .await
            .map(drop)
    };
    let refused = |answer: Result<(), ApiError>| {
        let refused = answer.unwrap_err();
        assert_eq!(refused.code, Code::InvalidArgument, "{}", refused.message);
        assert_eq!(refused.field.as_deref(), Some("spec.subnet"));
        let says = "Create a new floating IP in the other subnet";
        assert!(refused.message.contains(says), "{}", refused.message);
    };

    // It has none yet.
    change(json!({"subnet": "subnets/other"})).await.unwrap();
    change(json!({"subnet": PUBLIC, "address": "203.0.113.7"}))
        .await
        .unwrap();

    refused(change(json!({"subnet": "subnets/other"})).await);
    let both = json!({"subnet": "subnets/other", "address": "198.51.100.7"});
    refused(change(both).await);
    refused(change(json!({"subnet": "subnets/other", "address": null})).await);
    // The same one again, and another address of it.
    change(json!({"subnet": PUBLIC, "address": "203.0.113.8"}))
        .await
        .unwrap();

    // Given up, and still where it was put to use.
    change(json!({"address": null})).await.unwrap();
    let all: TypedStore<FloatingIpSpec, FloatingIpStatus> =
        TypedStore::new(store.clone(), CELL, "floatingips");
    let mut fip = all.get(FIP).await.unwrap().unwrap();
    assert_eq!(fip.spec.address, None);
    fip.status.associated = "203.0.113.8".into();
    let value = serde_json::to_vec(&fip).unwrap();
    let key = key_for(CELL, "floatingips", FIP);
    store.put(&key, value, Expect::Any).await.unwrap();
    refused(change(json!({"subnet": "subnets/other"})).await);
}

/// The address of a balancer in a public range is a public address.
#[tokio::test]
async fn a_public_vip_needs_what_a_public_address_needs() {
    let (_, api) = cell().await;
    let (kind, _, public) = pins(PUBLIC, "203.0.113.8")[2].clone();
    let (_, _, inside) = pins(SUBNET, "10.0.0.8")[2].clone();
    let tenant = who(TENANT);
    let create = async |id: &str, spec: &Value| {
        let body = json!({"id": id, "spec": spec});
        api.create(OURS, kind, &body, &tenant).await.map(drop)
    };
    create("allowed", &public).await.unwrap();
    let policy = json!({"spec": {"policy": {"floating_ips": false}}});
    api.patch(&name(OURS), &policy, None, &who("ops"))
        .await
        .unwrap();
    let mut other = public.clone();
    other["vip"] = json!("203.0.113.9");
    let refused = create("refused", &other).await.unwrap_err();
    assert_eq!(refused.code, Code::PermissionDenied);
    create("inside", &inside).await.unwrap();
    let object = name(&format!("{OURS}/{kind}/inside"));
    let change = json!({"spec": {"subnet": PUBLIC, "vip": "203.0.113.9"}});
    let refused = api.patch(&object, &change, None, &tenant).await;
    assert_eq!(refused.unwrap_err().code, Code::PermissionDenied);
}

/// A subnet does not leave behind what has an address in it.
#[tokio::test]
async fn a_subnet_keeps_the_addresses_it_gave() {
    for (kind, _, spec) in pins(SUBNET, "10.0.0.200") {
        let (store, api) = cell().await;
        make(&api, OURS, kind, "x", spec.clone()).await.unwrap();
        let change = |cidr: &str| json!({"spec": {"cidr": cidr, "gateway": "10.0.0.1"}});
        let patch = async |cidr: &str| {
            let (change, who) = (change(cidr), who("ops"));
            let subnet = name(SUBNET);
            api.patch(&subnet, &change, None, &who).await.map(drop)
        };
        let refused = patch("10.0.0.0/25").await.unwrap_err();
        assert_eq!(refused.code, Code::FailedPrecondition, "{kind}");
        assert_eq!(refused.field.as_deref(), Some("spec.cidr"), "{kind}");
        patch("10.0.0.0/23").await.unwrap();
        let left = json!({"subnet": SUBNET, "address": "10.0.0.200", "vip": "10.0.0.200"});
        spoil(&store, &format!("{OURS}/{kind}/x"), left).await;
        let refused = patch("10.0.0.0/25").await.unwrap_err();
        assert_eq!(refused.code, Code::FailedPrecondition, "{kind}");
        // Changed, although the subnet is not read back while something in it cannot be.
        let changed = patch("10.0.0.0/24").await;
        assert_eq!(cidr_of(&store).await, "10.0.0.0/24", "{changed:?}");
        spoil(&store, &format!("{OURS}/{kind}/x"), json!({})).await;
        let refused = patch("10.0.0.0/23").await.unwrap_err();
        assert_eq!(refused.code, Code::FailedPrecondition, "{kind}");
    }
}

#[tokio::test]
async fn no_subnet_has_the_addresses_every_node_has_for_its_guests() {
    let (_, api) = cell().await;
    for (cidr, gateway) in [
        ("169.254.169.0/24", "169.254.169.1"),
        ("169.254.0.0/16", "169.254.0.1"),
    ] {
        let spec = subnet("projects/p1/networks/n1", cidr, gateway);
        let refused = make(&api, OURS, "subnets", "s2", spec).await.unwrap_err();
        assert_eq!(refused.field.as_deref(), Some("spec.cidr"), "{cidr}");
    }
}
