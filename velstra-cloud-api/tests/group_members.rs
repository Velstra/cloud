//! A node is told who is in a security group.
//!
//! A rule may admit another *group*, and the node that carries the port has to
//! turn that into addresses. It is handed only its own ports, so the members on
//! other machines have to come with the group.

use std::sync::Arc;

use serde_json::json;
use velstra_cloud_api::{
    Api, Filter, Identity, StaticTokenVerifier, TokenVerifier,
    sessions::{IdentityStore, StoreTokenVerifier},
};
use velstra_cloud_model::{
    access::Writer,
    meta::{Meta, Placement, ResourceName},
    resources::{Port, PortSpec, PortStatus},
    security::{SecurityGroup, SecurityGroupSpec, SecurityGroupStatus},
};
use velstra_cloud_store::{Expect, MemoryStore, Store, TypedStore, key_for};

const CELL: &str = "cell-1";
const DB: &str = "projects/p1/security-groups/db";
const WEB: &str = "projects/p1/security-groups/web";

struct Cell {
    store: Arc<dyn Store>,
    api: Api,
    agent: Identity,
}

fn meta(name: &str) -> Meta {
    Meta::new(
        ResourceName::parse(name).unwrap(),
        Placement::new("eu-central", CELL),
    )
}

impl Cell {
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let identity = IdentityStore::new(store.clone(), "eu-central", CELL);
        let operator: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::new([(
            "optok".to_string(),
            Identity::new("ops"),
        )]));
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(StoreTokenVerifier::new(identity).with_fallback(operator));
        let api = Api::new(store.clone(), "eu-central", CELL, verifier)
            .with_cell_admins(vec!["ops".to_string()]);
        let token = api
            .create(
                "",
                "nodes",
                &json!({ "id": "node-a", "spec": { "schedulable": true } }),
                &Identity::new("ops"),
            )
            .await
            .unwrap()
            .node_token
            .unwrap();
        let agent = api.verifier().verify(&token).await.unwrap();
        let cell = Self { store, api, agent };
        for name in [DB, WEB, "projects/p2/security-groups/other"] {
            cell.group(name).await;
        }
        cell.port("projects/p1/ports/here", "node-a", "10.0.0.5", &[DB])
            .await;
        cell.port("projects/p1/ports/there", "node-b", "10.0.0.6", &[WEB])
            .await;
        cell.port("projects/p1/ports/both", "node-c", "10.0.0.7", &[WEB, DB])
            .await;
        cell
    }

    async fn group(&self, name: &str) {
        let groups: TypedStore<SecurityGroupSpec, SecurityGroupStatus> =
            TypedStore::new(self.store.clone(), CELL, "security-groups");
        let group = SecurityGroup::new(meta(name), Default::default(), Default::default());
        groups
            .create(&group, &Writer::controller("test"))
            .await
            .unwrap();
    }

    async fn port(&self, name: &str, node: &str, address: &str, groups: &[&str]) {
        let ports: TypedStore<PortSpec, PortStatus> =
            TypedStore::new(self.store.clone(), CELL, "ports");
        let spec = PortSpec {
            address: Some(address.into()),
            node: Some(node.into()),
            security_groups: groups.iter().map(|g| g.to_string()).collect(),
            ..Default::default()
        };
        ports
            .create(
                &Port::new(meta(name), spec, PortStatus::default()),
                &Writer::controller("test"),
            )
            .await
            .unwrap();
    }

    async fn groups(&self) -> velstra_cloud_api::core::Listing {
        self.api
            .list_for("", "security-groups", &Filter::none(), &self.agent)
            .await
            .unwrap()
    }

    async fn members(&self, group: &str) -> serde_json::Value {
        let named = velstra_cloud_wire::to_wire(json!(self.groups().await.items));
        named
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["meta"]["name"] == group)
            .unwrap_or_else(|| panic!("{group} is not listed"))["status"]["members"]
            .clone()
    }
}

#[tokio::test]
async fn a_node_is_told_the_members_of_a_group_wherever_they_run() {
    let cell = Cell::new().await;
    assert_eq!(cell.members(WEB).await, json!(["10.0.0.7", "10.0.0.6"]));
    assert_eq!(cell.members(DB).await, json!(["10.0.0.7", "10.0.0.5"]));

    // From the copy in memory a serving process keeps, as well.
    cell.api.serve_agents();
    assert_eq!(cell.members(WEB).await, json!(["10.0.0.7", "10.0.0.6"]));

    let one = cell
        .api
        .get(&ResourceName::parse(WEB).unwrap(), &cell.agent)
        .await
        .unwrap();
    assert_eq!(one["status"]["members"], json!(["10.0.0.7", "10.0.0.6"]));
    // And nothing else is made up for a machine.
    assert_eq!(one["status"]["conditions"], json!([]));
}

/// Whether a port is in a group is part of what cannot be read of it. A group
/// it may be in is not handed out one member short: that is a rule taken away
/// from a guest. It is named as unreadable, and the node keeps what it had.
#[tokio::test]
async fn a_group_whose_members_cannot_all_be_told_is_not_told_short() {
    for served in [false, true] {
        let cell = Cell::new().await;
        if served {
            cell.api.serve_agents();
        }
        let key = key_for(CELL, "ports", "projects/p1/ports/there");
        let entry = cell.store.get(&key).await.unwrap().unwrap();
        cell.store
            .put(&key, b"{}".to_vec(), Expect::Revision(entry.revision))
            .await
            .unwrap();
        let listing = cell.groups().await;
        assert_eq!(listing.unreadable, [DB, WEB], "served: {served}");
        // Another project's have nothing to do with it.
        assert_eq!(listing.items.len(), 1);
        let one = cell
            .api
            .get(&ResourceName::parse(WEB).unwrap(), &cell.agent)
            .await;
        assert!(one.is_err());
    }
}
