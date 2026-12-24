//! Addresses no machine can hold as its own: loopback, multicast and the
//! unspecified one. A node would have to put them on a bridge.
//!
//! None is taken any more, for a subnet or for a balancer. What is there already
//! can be read, changed in its other parts, and deleted.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_api::{Api, Code, Identity, StaticTokenVerifier};
use velstra_cloud_model::{
    Observed,
    access::Writer,
    loadbalancer::{LoadBalancerSpec, LoadBalancerStatus},
    meta::{Meta, Placement, ResourceName},
    resources::{Resource, SubnetSpec, SubnetStatus},
};
use velstra_cloud_store::{MemoryStore, Store, TypedStore};

const CELL: &str = "cell-1";
const PROJECT: &str = "projects/p1";
const NETWORK: &str = "projects/p1/networks/n1";
const SUBNET: &str = "projects/p1/subnets/s1";
const BALANCER: &str = "projects/p1/load-balancers/web";

fn who() -> Identity {
    Identity::new("ops")
}

fn name(text: &str) -> ResourceName {
    ResourceName::parse(text).unwrap()
}

async fn cell() -> (Arc<dyn Store>, Api) {
    let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
    let verifier = Arc::new(StaticTokenVerifier::single("t"));
    let api = Api::new(store.clone(), "eu-central", CELL, verifier)
        .with_cell_admins(vec!["ops".to_string()]);
    create(&api, "", "projects", "p1", json!({"quota": {}})).await;
    create(&api, PROJECT, "networks", "n1", json!({"vni": 5001})).await;
    (store, api)
}

async fn create(api: &Api, parent: &str, kind: &str, id: &str, spec: Value) {
    api.create(parent, kind, &json!({"id": id, "spec": spec}), &who())
        .await
        .unwrap_or_else(|e| panic!("{kind}/{id}: {e:?}"));
}

fn subnet(cidr: &str, gateway: &str) -> Value {
    json!({"network": NETWORK, "cidr": cidr, "gateway": gateway, "dns": [], "reserved": []})
}

fn balancer(vip: &str) -> Value {
    json!({"network": NETWORK, "subnet": SUBNET, "vip": vip, "members": [],
           "listeners": [{"protocol": "Tcp", "port": 443, "member_port": 8080}]})
}

/// One that is there from before, as the store has it.
async fn there_already<S, T>(store: &Arc<dyn Store>, kind: &'static str, at: &str, spec: Value)
where
    S: serde::Serialize + serde::de::DeserializeOwned + PartialEq + Send + Sync,
    T: serde::Serialize
        + serde::de::DeserializeOwned
        + PartialEq
        + Observed
        + Default
        + Send
        + Sync,
{
    let objects: TypedStore<S, T> = TypedStore::new(store.clone(), CELL, kind);
    let meta = Meta::new(name(at), Placement::new("eu-central", CELL));
    let spec = serde_json::from_value(spec).unwrap();
    objects
        .create(
            &Resource::new(meta, spec, T::default()),
            &Writer::controller("test"),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn a_subnet_with_addresses_no_machine_can_hold_is_refused() {
    let (_, api) = cell().await;
    for (cidr, gateway) in [
        ("127.0.0.0/24", "127.0.0.1"),
        ("::1/128", "::1"),
        ("224.0.0.0/24", "224.0.0.1"),
        ("ff05::/64", "ff05::1"),
        ("ff05::/64", ""),
        ("0.0.0.0/24", "0.0.0.1"),
        ("::/64", "::5"),
        ("255.255.255.0/24", "255.255.255.1"),
    ] {
        let body = json!({"id": "s1", "spec": subnet(cidr, gateway)});
        let refused = api.create(PROJECT, "subnets", &body, &who()).await;
        let refused = refused.err().unwrap_or_else(|| panic!("{cidr} was taken"));
        assert_eq!(refused.code, Code::InvalidArgument, "{cidr}");
        assert_eq!(refused.field.as_deref(), Some("spec.cidr"), "{cidr}");
    }
    create(
        &api,
        PROJECT,
        "subnets",
        "s1",
        subnet("10.0.0.0/24", "10.0.0.1"),
    )
    .await;
    let change = json!({"spec": {"cidr": "ff05::/64", "gateway": "ff05::1"}});
    let refused = api.patch(&name(SUBNET), &change, None, &who()).await;
    assert_eq!(refused.unwrap_err().code, Code::InvalidArgument);
}

#[tokio::test]
async fn a_balancer_address_no_machine_can_hold_is_refused() {
    let (store, api) = cell().await;
    // Also on a subnet that would have it.
    let old = subnet("ff05::/64", "ff05::1");
    there_already::<SubnetSpec, SubnetStatus>(&store, "subnets", SUBNET, old).await;
    for vip in ["ff05::9", "::1", "::", "127.0.0.1", "224.0.0.5", "0.0.0.0"] {
        let body = json!({"id": "web", "spec": balancer(vip)});
        let refused = api.create(PROJECT, "load-balancers", &body, &who()).await;
        let refused = refused.err().unwrap_or_else(|| panic!("{vip} was taken"));
        assert_eq!(refused.code, Code::InvalidArgument, "{vip}");
        assert_eq!(refused.field.as_deref(), Some("spec.vip"), "{vip}");
        assert!(refused.message.contains("no machine can hold"), "{vip}");
    }
}

#[tokio::test]
async fn what_is_there_already_can_be_read_and_deleted() {
    let (store, api) = cell().await;
    let old = subnet("ff05::/64", "ff05::1");
    there_already::<SubnetSpec, SubnetStatus>(&store, "subnets", SUBNET, old).await;
    there_already::<LoadBalancerSpec, LoadBalancerStatus>(
        &store,
        "load-balancers",
        BALANCER,
        balancer("ff05::9"),
    )
    .await;
    let read = api.get(&name(SUBNET), &who()).await.unwrap();
    assert_eq!(read["spec"]["cidr"], "ff05::/64");
    let read = api.get(&name(BALANCER), &who()).await.unwrap();
    assert_eq!(read["spec"]["vip"], "ff05::9");
    let change = json!({"spec": {"dns": ["192.0.2.53"]}});
    api.patch(&name(SUBNET), &change, None, &who())
        .await
        .expect("its other parts can be changed");
    for object in [BALANCER, SUBNET] {
        api.delete(&name(object), None, &who())
            .await
            .unwrap_or_else(|e| panic!("{object}: {e:?}"));
    }
}
