//! What the API says of a range that nodes of the cell are on themselves.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_api::{
    Api, Identity, StaticTokenVerifier,
    error::{ApiError, Code},
};
use velstra_cloud_model::{
    Condition, ConditionStatus,
    access::Writer,
    meta::{Meta, Placement, ResourceName, Timestamp},
    network::Cidr,
    reconcile::LOCAL_NETWORK_DATAPATH,
    resources::{
        Capacity, HostNetwork, InstanceSpec, InstanceStatus, NodeSpec, NodeStatus, PortSpec,
        PortStatus, Resource,
    },
};
use velstra_cloud_store::{Expect, MemoryStore, Store, TypedStore};

const CELL: &str = "cell-1";
const PROJECT: &str = "projects/p1";
const NETWORK: &str = "projects/p1/networks/n1";
const GUEST: &str = "projects/p1/instances/i1";
const PORT: &str = "projects/p1/ports/i1";

fn who() -> Identity {
    Identity::new("ops")
}

fn meta(name: &str) -> Meta {
    let name = ResourceName::parse(name).unwrap();
    Meta::new(name, Placement::new("eu-central", CELL))
}

async fn create(api: &Api, parent: &str, kind: &str, id: &str, spec: Value) {
    api.create(parent, kind, &json!({"id": id, "spec": spec}), &who())
        .await
        .unwrap_or_else(|e| panic!("{kind}/{id}: {e:?}"));
}

/// A node with this datapath that is on `10.0.0.0/16`, or on nothing.
async fn node(store: &Arc<dyn Store>, id: &str, datapath: &str, is_on: bool) {
    let nodes: TypedStore<NodeSpec, NodeStatus> = TypedStore::new(store.clone(), CELL, "nodes");
    let room = Capacity {
        vcpus: 32,
        memory_mib: 65536,
        disk_gib: 1024,
        ..Default::default()
    };
    let network = HostNetwork {
        interface: "eth0".into(),
        range: "10.0.0.0/16".into(),
    };
    let status = NodeStatus {
        capacity: room,
        conditions: vec![Condition::ready(1)],
        datapath: datapath.into(),
        last_heartbeat: Timestamp::now(),
        host_networks: is_on.then_some(network).into_iter().collect(),
        ..Default::default()
    };
    let spec = NodeSpec {
        schedulable: true,
        ..Default::default()
    };
    let node = Resource::new(meta(&format!("nodes/{id}")), spec, status);
    let who = Writer::controller("test");
    nodes.create(&node, &who).await.unwrap();
}

fn api(store: &Arc<dyn Store>) -> Api {
    let verifier = Arc::new(StaticTokenVerifier::single("t"));
    Api::new(store.clone(), "eu-central", CELL, verifier).with_cell_admins(vec!["ops".into()])
}

/// Two nodes that are their guests' first hop, one of them on `10.0.0.0/16`, and one
/// that has a fabric and is on it as well.
async fn cell() -> (Arc<dyn Store>, Api) {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let api = api(&store);
    node(&store, "a", LOCAL_NETWORK_DATAPATH, true).await;
    node(&store, "b", LOCAL_NETWORK_DATAPATH, false).await;
    node(&store, "c", "fabric", true).await;
    create(&api, "", "projects", "p1", json!({"quota": {}})).await;
    create(&api, PROJECT, "networks", "n1", json!({"vni": 5001})).await;
    (store, api)
}

/// Make a subnet, and say what is said of its range.
async fn said(api: &Api, network: &str, id: &str, cidr: &str, gateway: &str) -> Option<String> {
    let spec = json!({
        "network": network, "cidr": cidr, "gateway": gateway, "dns": [], "reserved": [],
    });
    create(api, PROJECT, "subnets", id, spec).await;
    let name = ResourceName::parse(&format!("{PROJECT}/subnets/{id}")).unwrap();
    let document = api.get(&name, &who()).await.unwrap();
    let conditions = document["status"]["conditions"].as_array().unwrap().clone();
    let found = conditions.iter().find(|c| c["kind"] == "RangeIsFree")?;
    assert_eq!(found["status"], "False");
    Some(found["message"].as_str().unwrap().to_string())
}

/// The subnet is made all the same. How many nodes it is, and not which or on what.
#[tokio::test]
async fn a_subnet_on_a_network_of_a_node_says_so() {
    let (_, api) = cell().await;
    let hint = said(&api, NETWORK, "on-it", "10.0.0.0/24", "10.0.0.1").await;
    let hint = hint.unwrap();
    assert!(hint.starts_with("1 of the 2 nodes"), "{hint}");
    assert!(hint.contains("10.0.0.0/24"), "{hint}");
    assert!(!hint.contains("eth0") && !hint.contains("/16"), "{hint}");
    let beside = said(&api, NETWORK, "beside", "10.1.0.0/24", "10.1.0.1").await;
    assert_eq!(beside, None);
}

/// A network that is a bridge of the machines has the range of the machines.
#[tokio::test]
async fn a_subnet_of_the_nodes_own_bridge_is_meant_to_be_there() {
    let (_, api) = cell().await;
    let spec = json!({"vni": 0, "host_bridge": "br0"});
    create(&api, PROJECT, "networks", "lan", spec).await;
    let lan = "projects/p1/networks/lan";
    let hint = said(&api, lan, "lan", "10.0.0.0/24", "10.0.0.1").await;
    assert_eq!(hint, None);
}

/// Leave something there that this build cannot read.
async fn spoil(store: &Arc<dyn Store>, object: &str) {
    let name = ResourceName::parse(object).unwrap();
    let key = format!("/{CELL}/{}/{object}", name.collection());
    let document = json!({ "meta": { "name": object }, "spec": {} });
    let bytes = document.to_string().into_bytes();
    store.put(&key, bytes, Expect::Any).await.unwrap();
}

/// One node that cannot be read is left out of the hint, and every subnet is read.
#[tokio::test]
async fn an_unreadable_node_takes_no_subnet_away() {
    let (store, api) = cell().await;
    spoil(&store, "nodes/b").await;
    let hint = said(&api, NETWORK, "on-it", "10.0.0.0/24", "10.0.0.1").await;
    assert!(hint.unwrap().starts_with("1 of the 1 nodes"));
    spoil(&store, "nodes/a").await;
    let listed = api.list(PROJECT, "subnets").await.unwrap();
    assert_eq!(listed.items.len(), 1);
    let nothing = said(&api, NETWORK, "same", "10.0.0.0/24", "10.0.0.1").await;
    assert_eq!(nothing, None);
}

/// A network that cannot be read may be the machines' own, so nothing is said.
#[tokio::test]
async fn an_unreadable_network_takes_no_subnet_away() {
    let (store, api) = cell().await;
    let hint = said(&api, NETWORK, "on-it", "10.0.0.0/24", "10.0.0.1").await;
    assert!(hint.is_some());
    spoil(&store, NETWORK).await;
    let name = ResourceName::parse("projects/p1/subnets/on-it").unwrap();
    let document = api.get(&name, &who()).await.unwrap();
    assert_eq!(document["status"]["conditions"], json!([]));
}

/// `10.0.0.0/16` is the company's. A cell keeps it from its guests and not from itself.
#[tokio::test]
async fn a_reserved_range_is_given_to_no_new_subnet() {
    let (store, before) = cell().await;
    said(&before, NETWORK, "old", "10.0.1.0/24", "10.0.1.1").await;
    let api = api(&store).with_reserved_networks(vec![Cidr::parse("10.0.0.0/16").unwrap()]);
    let subnet = |network: &str, cidr: &str, gateway: &str| {
        json!({ "id": "new", "spec": {
            "network": network, "cidr": cidr, "gateway": gateway, "dns": [], "reserved": [],
        }})
    };
    let asked = subnet(NETWORK, "10.0.7.0/24", "10.0.7.1");
    let refused = api.create(PROJECT, "subnets", &asked, &who()).await;
    let refused = refused.err().unwrap();
    assert_eq!(refused.field.as_deref(), Some("spec.cidr"));
    assert!(!refused.to_string().contains("/16"), "{refused}");

    // Not by a change either. The one that was there says so, and can be changed in
    // every other respect.
    let old = ResourceName::parse("projects/p1/subnets/old").unwrap();
    let to = |spec: Value| json!({ "spec": spec });
    let there = to(json!({ "cidr": "10.0.7.0/24", "gateway": "10.0.7.1" }));
    assert!(api.patch(&old, &there, None, &who()).await.is_err());
    let same = to(json!({ "cidr": "10.0.1.0/24", "dns": ["10.0.1.1"] }));
    api.patch(&old, &same, None, &who()).await.unwrap();
    let document = api.get(&old, &who()).await.unwrap();
    assert_eq!(document["status"]["conditions"][0]["reason"], "Reserved");

    // The machines' own bridge has the machines' own range.
    let bridge = json!({"vni": 0, "host_bridge": "br0"});
    create(&api, PROJECT, "networks", "lan", bridge).await;
    let lan = subnet("projects/p1/networks/lan", "10.0.7.0/24", "10.0.7.1");
    api.create(PROJECT, "subnets", &lan, &who()).await.unwrap();
}

/// A guest without a word about its network gets one, and not in a reserved range.
#[tokio::test]
async fn the_first_network_of_a_project_is_beside_the_reserved_ranges() {
    let (store, before) = cell().await;
    said(&before, NETWORK, "taken", "10.20.1.0/24", "10.20.1.1").await;
    let reserved = ["10.19.0.0/16", "10.20.0.0/24"].map(|r| Cidr::parse(r).unwrap());
    let api = api(&store).with_reserved_networks(reserved.to_vec());
    create(
        &api,
        PROJECT,
        "instances",
        "web",
        json!({ "vcpus": 1, "memory_mib": 512 }),
    )
    .await;
    let made = ResourceName::parse("projects/p1/subnets/default").unwrap();
    let made = api.get(&made, &who()).await.unwrap();
    assert_eq!(made["spec"]["cidr"], "10.20.2.0/24");
}

/// What the node says of a port without a network is what is read. Its own sentence is
/// for operators.
#[tokio::test]
async fn a_tenant_reads_no_network_of_a_node_on_a_port() {
    let (store, api) = cell().await;
    const ADA: &str = "ada";
    let theirs = json!({ "bindings": [{ "role": "admin", "members": [ADA] }] });
    let project = ResourceName::parse(PROJECT).unwrap();
    api.patch(&project, &json!({ "spec": theirs }), None, &who())
        .await
        .unwrap();
    said(&api, NETWORK, "s1", "10.9.0.0/24", "10.9.0.1").await;
    let ports: TypedStore<PortSpec, PortStatus> = TypedStore::new(store.clone(), CELL, "ports");
    for (id, reason) in [("i1", "AddressRangeOnNode"), ("i2", "AddressRangeReserved")] {
        let name = format!("{PROJECT}/ports/{id}");
        let spec = PortSpec {
            network: NETWORK.into(),
            subnet: format!("{PROJECT}/subnets/s1"),
            ..Default::default()
        };
        let secret = "10.9.0.0/24 holds 10.9.0.7, where this node reaches etcd-1, on eth0";
        let ready = Condition::new("Ready", ConditionStatus::False, reason, secret, 1);
        let status = PortStatus {
            node: Some("a".into()),
            programmed: true,
            conditions: vec![ready],
            ..Default::default()
        };
        let port = Resource::new(meta(&name), spec, status);
        let test = Writer::controller("test");
        ports.create(&port, &test).await.unwrap();
        let name = ResourceName::parse(&name).unwrap();
        let read = async |who: &Identity| {
            let document = api.get(&name, who).await.unwrap();
            let ready = &document["status"]["conditions"][0];
            assert_eq!(ready["reason"], reason);
            ready["message"].as_str().unwrap().to_string()
        };
        assert_eq!(read(&who()).await, secret);
        let theirs = read(&Identity::new(ADA)).await;
        assert!(theirs.contains("Another range is needed"), "{theirs}");
        for hidden in ["10.9.0.7", "etcd-1", "eth0"] {
            assert!(!theirs.contains(hidden), "{theirs}");
        }
    }
}

/// Placement is explained with the same answer the scheduler gives.
#[tokio::test]
async fn placement_names_the_node_that_is_on_the_range_itself() {
    let (store, api) = cell().await;
    said(&api, NETWORK, "s1", "10.0.0.0/24", "10.0.0.1").await;
    let ports: TypedStore<PortSpec, PortStatus> = TypedStore::new(store.clone(), CELL, "ports");
    let port = PortSpec {
        network: NETWORK.into(),
        subnet: "projects/p1/subnets/s1".into(),
        ..Default::default()
    };
    let test = Writer::controller("test");
    let port = Resource::new(meta(PORT), port, PortStatus::default());
    ports.create(&port, &test).await.unwrap();
    let guests: TypedStore<InstanceSpec, InstanceStatus> =
        TypedStore::new(store.clone(), CELL, "instances");
    let guest = InstanceSpec {
        // More than any node has, so that each one says why it is not taken.
        vcpus: 64,
        memory_mib: 1 << 20,
        ports: vec![PORT.into()],
        ..Default::default()
    };
    let guest = Resource::new(meta(GUEST), guest, InstanceStatus::default());
    guests.create(&guest, &test).await.unwrap();
    let name = ResourceName::parse(GUEST).unwrap();
    let answer = api.explain_placement(&name, &who()).await.unwrap();
    let rejected = answer["rejected"].as_array().unwrap();
    let why = |node: &str| {
        let found = rejected.iter().find(|r| r["node"] == node);
        found.unwrap()["why"].as_str().unwrap().to_string()
    };
    assert_eq!(why("a"), "SubnetOverlapsNodeNetwork", "{answer}");
    assert_ne!(why("b"), "SubnetOverlapsNodeNetwork");
    assert_ne!(why("c"), "SubnetOverlapsNodeNetwork");
}

async fn change(api: &Api, name: &str, spec: Value) -> Result<(), ApiError> {
    let name = ResourceName::parse(name).unwrap();
    let change = json!({ "spec": spec });
    api.patch(&name, &change, None, &who()).await.map(drop)
}

fn is_refused(result: Result<(), ApiError>, field: &str) -> String {
    let refused = result.unwrap_err();
    assert_eq!(refused.code, Code::FailedPrecondition, "{refused:?}");
    assert_eq!(refused.field.as_deref(), Some(field), "{refused:?}");
    refused.message
}

/// A subnet does not grow over a network a node uses itself. That is no more than the
/// subnet would say of its new range: what a node only keeps free is not told, however
/// small the range is that is tried. One that is there already can still be changed.
#[tokio::test]
async fn a_subnet_does_not_grow_over_a_network_of_a_node() {
    let (store, api) = cell().await;
    let nodes: TypedStore<NodeSpec, NodeStatus> = TypedStore::new(store.clone(), CELL, "nodes");
    let mut b = nodes.get("nodes/b").await.unwrap().unwrap();
    b.status.host_networks = vec![HostNetwork {
        interface: String::new(),
        range: "10.9.0.7/32".into(),
    }];
    nodes.update(&b, &Writer::agent("b")).await.unwrap();

    let subnet = format!("{PROJECT}/subnets/s1");
    said(&api, NETWORK, "s1", "10.1.0.0/24", "10.1.0.1").await;
    for range in ["10.0.0.0/15", "10.1.0.0/12"] {
        let spec = json!({ "cidr": range, "gateway": "10.1.0.1" });
        let why = is_refused(change(&api, &subnet, spec).await, "spec.cidr");
        for hidden in ["10.0.0.0/16", "10.9.0.7", "eth0", "nodes/"] {
            assert!(!why.contains(hidden), "{why}");
        }
    }
    said(&api, NETWORK, "small", "10.2.0.0/24", "10.2.0.1").await;
    let small = format!("{PROJECT}/subnets/small");
    for (range, gateway) in [("10.8.0.0/15", "10.8.0.1"), ("10.9.0.4/30", "10.9.0.5")] {
        let spec = json!({ "cidr": range, "gateway": gateway });
        change(&api, &small, spec).await.unwrap();
        let name = ResourceName::parse(&small).unwrap();
        let read = api.get(&name, &who()).await.unwrap();
        assert!(!read.to_string().contains("RangeIsFree"), "{read}");
    }
    let beside = json!({ "cidr": "10.1.0.0/20" });
    change(&api, &subnet, beside).await.unwrap();

    said(&api, NETWORK, "on-it", "10.0.4.0/24", "10.0.4.1").await;
    let on_it = format!("{PROJECT}/subnets/on-it");
    change(&api, &on_it, json!({ "cidr": "10.0.4.0/23" }))
        .await
        .unwrap();

    // Both have the range of the machines, and are meant to.
    for (id, spec) in [
        ("lan", json!({"vni": 0, "host_bridge": "br0"})),
        ("public", json!({"vni": 0, "external": true})),
    ] {
        create(&api, PROJECT, "networks", id, spec).await;
        let network = format!("{PROJECT}/networks/{id}");
        said(&api, &network, id, "10.1.0.0/24", "10.1.0.1").await;
        let subnet = format!("{PROJECT}/subnets/{id}");
        let wider = json!({ "cidr": "10.0.0.0/15" });
        change(&api, &subnet, wider).await.unwrap();
    }
}

/// A port on a node does not get the address of a machine beside that node, and none with
/// one becomes a member of a balancer.
#[tokio::test]
async fn a_member_has_the_address_of_a_guest() {
    let (store, api) = cell().await;
    said(&api, NETWORK, "s1", "10.0.0.0/24", "10.0.0.1").await;
    let bridge = json!({"vni": 0, "host_bridge": "br0"});
    create(&api, PROJECT, "networks", "lan", bridge).await;
    let subnet = format!("{PROJECT}/subnets/s1");
    let ports: TypedStore<PortSpec, PortStatus> = TypedStore::new(store.clone(), CELL, "ports");
    let port = |id: &str| format!("{PROJECT}/ports/{id}");
    // On a node that is on the range, on one that is not, on one with a fabric, outside of
    // the subnet, and on a bridge of the machines.
    for (id, node, network, address) in [
        ("beside", "a", NETWORK, "10.0.0.5"),
        ("fine", "b", NETWORK, "10.0.0.6"),
        ("fabric", "c", NETWORK, "10.0.0.7"),
        ("outside", "b", NETWORK, "10.2.0.8"),
        ("lan", "a", "projects/p1/networks/lan", "10.0.0.9"),
    ] {
        let spec = PortSpec {
            network: network.into(),
            subnet: subnet.clone(),
            address: Some(address.into()),
            ..Default::default()
        };
        let status = PortStatus {
            node: Some(node.into()),
            ..Default::default()
        };
        let port = Resource::new(meta(&port(id)), spec, status);
        let test = Writer::controller("test");
        ports.create(&port, &test).await.unwrap();
    }
    let balancer = |members: &[&str]| {
        let members: Vec<String> = members.iter().map(|id| port(id)).collect();
        json!({
            "network": NETWORK, "subnet": subnet, "members": members,
            "listeners": [{ "protocol": "Tcp", "port": 80, "member_port": 80 }],
        })
    };
    let make = async |id: &str, members: &[&str]| {
        let body = json!({ "id": id, "spec": balancer(members) });
        let made = api.create(PROJECT, "load-balancers", &body, &who()).await;
        made.map(drop)
    };
    // One that is not there yet is waited for.
    make("lb", &["fine", "fabric", "later"]).await.unwrap();
    let lb = format!("{PROJECT}/load-balancers/lb");
    for id in ["beside", "outside", "lan"] {
        let why = is_refused(make("no", &["fine", id]).await, "spec.members");
        assert!(why.contains(id) && !why.contains("10."), "{why}");
        let members = json!({ "members": [port("fine"), port(id)] });
        is_refused(change(&api, &lb, members).await, "spec.members");
    }

    // The address of a port that is on a node, on both of them.
    let moved = json!({ "address": "10.0.0.20" });
    is_refused(
        change(&api, &port("beside"), moved.clone()).await,
        "spec.address",
    );
    change(&api, &port("fine"), moved).await.unwrap();

    // A balancer that has such a member can be changed in every other respect.
    let mut fine = ports.get(&port("fine")).await.unwrap().unwrap();
    fine.spec.address = Some("10.2.0.6".into());
    fine.meta.generation += 1;
    ports
        .update(&fine, &Writer::controller("test"))
        .await
        .unwrap();
    let members = json!({ "members": [port("fine")] });
    change(&api, &lb, members).await.unwrap();
}
