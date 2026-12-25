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
    security::{
        Direction, Protocol, Remote, SecurityGroup, SecurityGroupSpec, SecurityGroupStatus,
        SecurityRule,
    },
};
use velstra_cloud_store::{Expect, MemoryStore, Store, TypedStore, key_for};

const CELL: &str = "cell-1";
const DB: &str = "projects/p1/security-groups/db";
const WEB: &str = "projects/p1/security-groups/web";
const OTHER: &str = "projects/p2/security-groups/other";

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
        // `node-a` is told the groups its ports are in and those their rules admit.
        cell.group(DB, &[WEB]).await;
        cell.group(WEB, &[]).await;
        cell.group(OTHER, &[]).await;
        cell.port("projects/p1/ports/here", "node-a", "10.0.0.5", &[DB])
            .await;
        cell.port("projects/p1/ports/there", "node-b", "10.0.0.6", &[WEB])
            .await;
        cell.port("projects/p1/ports/both", "node-c", "10.0.0.7", &[WEB, DB])
            .await;
        cell.port_without_address("projects/p2/ports/here", "node-a", OTHER)
            .await;
        cell
    }

    async fn group(&self, name: &str, admits: &[&str]) {
        let groups: TypedStore<SecurityGroupSpec, SecurityGroupStatus> =
            TypedStore::new(self.store.clone(), CELL, "security-groups");
        let rules = admits.iter().map(|admitted| SecurityRule {
            direction: Direction::Ingress,
            protocol: Protocol::Tcp,
            ports: None,
            remote: Remote::Group(admitted.to_string()),
        });
        let spec = SecurityGroupSpec {
            rules: rules.collect(),
        };
        let group = SecurityGroup::new(meta(name), spec, Default::default());
        groups
            .create(&group, &Writer::controller("test"))
            .await
            .unwrap();
    }

    async fn port(&self, name: &str, node: &str, address: &str, groups: &[&str]) {
        self.port_with_mac(name, node, address, None, groups).await
    }

    async fn port_with_mac(
        &self,
        name: &str,
        node: &str,
        address: &str,
        mac: Option<&str>,
        groups: &[&str],
    ) {
        let spec = PortSpec {
            address: Some(address.into()),
            mac: mac.map(str::to_string),
            node: Some(node.into()),
            security_groups: groups.iter().map(|g| g.to_string()).collect(),
            ..Default::default()
        };
        self.port_of(name, spec).await
    }

    async fn port_without_address(&self, name: &str, node: &str, group: &str) {
        let spec = PortSpec {
            node: Some(node.into()),
            security_groups: vec![group.to_string()],
            ..Default::default()
        };
        self.port_of(name, spec).await
    }

    async fn port_of(&self, name: &str, spec: PortSpec) {
        let ports: TypedStore<PortSpec, PortStatus> =
            TypedStore::new(self.store.clone(), CELL, "ports");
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

/// What a port of another project says does not open this one to it.
#[tokio::test]
async fn a_port_of_another_project_is_no_member() {
    let cell = Cell::new().await;
    cell.port("projects/p2/ports/x", "node-b", "10.0.0.99", &[WEB])
        .await;
    assert_eq!(cell.members(WEB).await, json!(["10.0.0.7", "10.0.0.6"]));
}

/// An IPv6 guest sends from the address it makes out of its MAC, and a rule that
/// admits its group has to admit that one.
#[tokio::test]
async fn a_node_is_told_the_address_an_ipv6_member_makes_for_itself() {
    let cell = Cell::new().await;
    let mac = Some("52:54:00:12:34:56");
    cell.port_with_mac(
        "projects/p2/ports/v6",
        "node-b",
        "fd00:10::5",
        mac,
        &[OTHER],
    )
    .await;
    let both = json!(["fd00:10::5", "fd00:10::5054:ff:fe12:3456"]);
    assert_eq!(cell.members(OTHER).await, both);
}

impl Cell {
    /// Put this in place of a port, and say which groups are then in doubt.
    async fn in_doubt_with(&self, port: serde_json::Value) -> Vec<String> {
        let key = key_for(CELL, "ports", "projects/p1/ports/there");
        let entry = self.store.get(&key).await.unwrap().unwrap();
        let bytes = serde_json::to_vec(&port).unwrap();
        self.store
            .put(&key, bytes, Expect::Revision(entry.revision))
            .await
            .unwrap();
        // A serving process hears of it through its watch.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let listing = self.groups().await;
        listing.unreadable.into_iter().map(|u| u.name).collect()
    }
}

/// A group a port may be in is not handed out one member short: that is a rule
/// taken away from a guest. It is named as unreadable, and the node keeps what
/// it had. And only such a group: a port nobody can read as a whole mostly still
/// says which groups it is in, and one tenant's port must not stop the machines
/// of all the others.
#[tokio::test]
async fn an_unreadable_port_leaves_only_the_groups_it_may_be_in_untold() {
    for served in [false, true] {
        let cell = Cell::new().await;
        if served {
            cell.api.serve_agents();
        }
        // Everything that matters can still be read: it is simply in the group.
        let whole = json!({ "spec": {
            "address": "10.0.0.6", "security_groups": [WEB], "mtu": "large",
        }});
        assert_eq!(cell.in_doubt_with(whole).await, [""; 0], "served: {served}");
        assert_eq!(cell.members(WEB).await, json!(["10.0.0.7", "10.0.0.6"]));

        let no_address = json!({ "spec": { "address": 7, "security_groups": [WEB] } });
        assert_eq!(cell.in_doubt_with(no_address).await, [WEB]);
        let one = cell
            .api
            .get(&ResourceName::parse(WEB).unwrap(), &cell.agent)
            .await;
        assert!(one.is_err());

        let in_none = json!({ "spec": { "address": 7, "security_groups": [] } });
        assert_eq!(cell.in_doubt_with(in_none).await, [""; 0]);

        // Nothing can be made out: any group of its project, and of no other.
        assert_eq!(cell.in_doubt_with(json!({})).await, [DB, WEB]);
        assert_eq!(cell.groups().await.items.len(), 1);
    }
}

/// An agent is told of what may be its own, and not of what says it is not.
#[tokio::test]
async fn an_agent_is_told_of_the_unreadable_objects_that_may_be_its_own() {
    let cell = Cell::new().await;
    for (id, spec) in [
        (
            "on-a",
            json!({ "node": "node-a", "user_data": "a password" }),
        ),
        ("on-b", json!({ "node": "node-b" })),
        ("unknown", json!({ "node": 7 })),
    ] {
        let key = key_for(CELL, "instances", &format!("projects/p1/instances/{id}"));
        let object = json!({ "spec": spec, "status": { "node": null } });
        cell.store
            .put(&key, serde_json::to_vec(&object).unwrap(), Expect::Absent)
            .await
            .unwrap();
    }
    let listing = cell
        .api
        .list_for("", "instances", &Filter::for_node("node-a"), &cell.agent)
        .await
        .unwrap();
    let told: Vec<_> = listing.unreadable.iter().map(|u| u.told()).collect();
    assert_eq!(
        json!(told),
        json!([
            {
                "name": "projects/p1/instances/on-a",
                "spec": { "node": "node-a" },
                "status": { "node": null },
            },
            {
                "name": "projects/p1/instances/unknown",
                "status": { "node": null },
            },
        ])
    );
}
