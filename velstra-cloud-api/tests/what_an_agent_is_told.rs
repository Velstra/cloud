//! What the agent of a node or of a pool is told of the cell: itself, what is
//! assigned to it, and what that needs.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use futures::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use velstra_cloud_api::{
    Api, Code, Filter, Identity, StaticTokenVerifier, TokenVerifier,
    core::WatchEvent,
    sessions::{IdentityStore, StoreTokenVerifier},
};
use velstra_cloud_model::{
    backup::{BackupSpec, BackupStatus, BackupTargetSpec, BackupTargetStatus},
    capture::{CaptureSpec, CaptureStatus},
    ceph::{CephClusterSpec, CephClusterStatus},
    loadbalancer::{LoadBalancerSpec, LoadBalancerStatus},
    meta::{Meta, Placement, ResourceName, Revision, Timestamp},
    migration::{MigrationSpec, MigrationStatus},
    pci::DeviceClassSpec,
    resources::*,
    security::{Direction, Protocol, Remote, SecurityGroupSpec, SecurityGroupStatus, SecurityRule},
};
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, MemoryStore, Page, Result as StoreResult, Store, StoreError,
    key_for,
};

const CELL: &str = "cell-1";

fn digest(c: &str) -> String {
    format!("sha256:{}", c.repeat(64))
}

struct Cell {
    store: Arc<dyn Store>,
    api: Api,
    node: Identity,
    pool: Identity,
}

impl Cell {
    /// Store an object: an empty one of its kind with these fields.
    async fn put<S, T>(&self, name: impl AsRef<str>, spec: Value, status: Value)
    where
        S: Default + Serialize,
        T: Default + Serialize,
    {
        let name = name.as_ref();
        let parsed = ResourceName::parse(name).unwrap();
        let kind = parsed.collection().to_string();
        let meta = Meta::new(parsed, Placement::new("eu-central", CELL));
        let mut document = json!({ "meta": meta, "spec": S::default(), "status": T::default() });
        for (half, fields) in [("spec", spec), ("status", status)] {
            for (field, value) in fields.as_object().unwrap() {
                document[half][field] = value.clone();
            }
        }
        self.put_bytes(&kind, name, document.to_string().into_bytes())
            .await;
    }

    async fn put_bytes(&self, kind: &str, name: &str, bytes: Vec<u8>) {
        let key = key_for(CELL, kind, name);
        self.store.put(&key, bytes, Expect::Any).await.unwrap();
    }

    /// A cell with the nodes `node-a` and `node-b` and the pools `pool-a` and
    /// `pool-b`, and a project for each of the two with one guest and all it needs.
    async fn new() -> Self {
        Self::over(Arc::new(MemoryStore::new())).await
    }

    async fn over(store: Arc<dyn Store>) -> Self {
        let identity = IdentityStore::new(store.clone(), "eu-central", CELL);
        let operator: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
        let verifier: Arc<dyn TokenVerifier> =
            Arc::new(StoreTokenVerifier::new(identity).with_fallback(operator));
        let api = Api::new(store.clone(), "eu-central", CELL, verifier)
            .with_cell_admins(vec!["ops".to_string()]);
        let mut agents = Vec::new();
        for (kind, id) in [
            ("nodes", "node-a"),
            ("nodes", "node-b"),
            ("pools", "pool-a"),
            ("pools", "pool-b"),
        ] {
            let body = json!({ "id": id, "spec": {} });
            let made = api.create("", kind, &body, &Identity::new("ops")).await;
            let made = made.unwrap();
            let token = made.node_token.or(made.pool_token).unwrap();
            agents.push(api.verifier().verify(&token).await.unwrap());
        }
        let cell = Self {
            store,
            api,
            node: agents[0].clone(),
            pool: agents[2].clone(),
        };
        for of in ["a", "b"] {
            cell.fill(of).await;
        }
        cell
    }

    /// The project `projects/{of}`, with its guest on `node-{of}` and its volume in
    /// `pool-{of}`.
    async fn fill(&self, of: &str) {
        let (node, pool) = (format!("node-{of}"), format!("pool-{of}"));
        let target = format!("backup-targets/{of}");
        let its = |rest: &str| format!("projects/{of}/{rest}");
        let held = json!({ "node": node });
        self.put::<InstanceSpec, InstanceStatus>(
            its("instances/web"),
            json!({ "node": node, "image": its("images/os"), "ports": [its("ports/web")],
                    "user_data": "secret", "devices": [format!("gpu-{of}")] }),
            held.clone(),
        )
        .await;
        self.put::<DeviceClassSpec, DeviceClassStatus>(
            format!("device-classes/gpu-{of}"),
            json!({ "matches": ["10de:20b0"] }),
            json!({}),
        )
        .await;
        self.put::<PortSpec, PortStatus>(
            its("ports/web"),
            json!({ "node": node, "network": its("networks/n"), "subnet": its("subnets/s"),
                    "address": "10.0.0.5", "security_groups": [its("security-groups/web")] }),
            held.clone(),
        )
        .await;
        let vni = if of == "a" { 7 } else { 8 };
        self.put::<NetworkSpec, NetworkStatus>(its("networks/n"), json!({ "vni": vni }), json!({}))
            .await;
        self.put::<SubnetSpec, SubnetStatus>(
            its("subnets/s"),
            json!({ "network": its("networks/n"), "cidr": "10.0.0.0/24" }),
            json!({}),
        )
        .await;
        let rule = SecurityRule {
            direction: Direction::Ingress,
            protocol: Protocol::Tcp,
            ports: None,
            remote: Remote::Group(its("security-groups/admitted")),
        };
        for (id, rules) in [
            ("web", json!([rule])),
            ("admitted", json!([])),
            ("unused", json!([])),
        ] {
            self.put::<SecurityGroupSpec, SecurityGroupStatus>(
                its(&format!("security-groups/{id}")),
                json!({ "rules": rules }),
                json!({}),
            )
            .await;
        }
        self.put::<LoadBalancerSpec, LoadBalancerStatus>(
            its("load-balancers/lb"),
            json!({ "subnet": its("subnets/s"), "members": [its("ports/web")] }),
            json!({}),
        )
        .await;
        self.put::<FloatingIpSpec, FloatingIpStatus>(
            its("floatingips/f"),
            json!({ "port": its("ports/web"), "address": "192.0.2.9" }),
            json!({}),
        )
        .await;
        self.put::<ImageSpec, ImageStatus>(
            its("images/os"),
            json!({ "digest": digest(of), "source_url": "https://example.org/os" }),
            json!({}),
        )
        .await;
        self.put::<AttachmentSpec, AttachmentStatus>(
            its("attachments/disk"),
            json!({ "node": node, "instance": its("instances/web"), "volume": its("volumes/v") }),
            held.clone(),
        )
        .await;
        self.put::<CaptureSpec, CaptureStatus>(
            its("captures/c"),
            json!({ "node": node, "instance": its("instances/web"), "target": target }),
            json!({}),
        )
        .await;
        self.put::<VolumeSpec, VolumeStatus>(
            its("volumes/v"),
            json!({ "pool": pool, "source_image": its("images/os") }),
            json!({ "pool": pool }),
        )
        .await;
        self.put::<SnapshotSpec, SnapshotStatus>(
            its("volumes/v/snapshots/s"),
            json!({ "pool": pool }),
            json!({}),
        )
        .await;
        self.put::<BackupSpec, BackupStatus>(
            its("backups/b"),
            json!({ "pool": pool, "volume": its("volumes/v"), "target": target }),
            json!({}),
        )
        .await;
        self.put::<BackupTargetSpec, BackupTargetStatus>(
            &target,
            json!({ "path": format!("/srv/{of}") }),
            json!({}),
        )
        .await;
    }

    async fn try_list(&self, who: &Identity, kind: &str) -> Result<Vec<Value>, Code> {
        let listed = self.api.list_for("", kind, &Filter::none(), who).await;
        listed.map(|l| l.items).map_err(|e| e.code)
    }

    async fn list(&self, who: &Identity, kind: &str) -> Vec<Value> {
        self.try_list(who, kind)
            .await
            .unwrap_or_else(|e| panic!("{kind}: {e:?}"))
    }

    async fn names(&self, who: &Identity, kind: &str) -> Vec<String> {
        let listed = self.list(who, kind).await;
        listed.iter().map(name_of).collect()
    }

    async fn get(&self, who: &Identity, name: &str) -> Result<Value, Code> {
        let name = ResourceName::parse(name).unwrap();
        self.api.get(&name, who).await.map_err(|e| e.code)
    }

    /// `projects/b/instances/web` moves from `node-b` to `node-a`.
    async fn move_here(&self, completed_at: Value) {
        self.put::<MigrationSpec, MigrationStatus>(
            "projects/b/migrations/m",
            json!({ "instance": "projects/b/instances/web", "from_node": "node-b",
                    "to_node": "node-a" }),
            json!({ "completed_at": completed_at }),
        )
        .await;
    }

    async fn gateway(&self, node: &str) {
        self.put::<NetworkSpec, NetworkStatus>(
            "networks/public",
            json!({ "vni": 1, "external": true }),
            json!({}),
        )
        .await;
        self.put::<SubnetSpec, SubnetStatus>(
            "subnets/public",
            json!({ "network": "networks/public", "cidr": "192.0.2.0/24" }),
            json!({}),
        )
        .await;
        for (id, node) in [("a", node), ("b", "node-b")] {
            self.put::<BgpPeerSpec, BgpPeerStatus>(
                format!("bgp-peers/{id}"),
                json!({ "node": node, "peer": "192.0.2.1", "password": "secret" }),
                json!({}),
            )
            .await;
        }
    }
}

fn name_of(object: &Value) -> String {
    let wire = velstra_cloud_wire::to_wire(object.clone());
    wire["meta"]["name"].as_str().unwrap().to_string()
}

const OF_A_NODE: [(&str, &[&str]); 13] = [
    ("instances", &["projects/a/instances/web"]),
    ("ports", &["projects/a/ports/web"]),
    ("attachments", &["projects/a/attachments/disk"]),
    ("networks", &["projects/a/networks/n"]),
    ("subnets", &["projects/a/subnets/s"]),
    (
        "security-groups",
        &[
            "projects/a/security-groups/admitted",
            "projects/a/security-groups/web",
        ],
    ),
    ("load-balancers", &["projects/a/load-balancers/lb"]),
    ("floatingips", &["projects/a/floatingips/f"]),
    ("images", &["projects/a/images/os"]),
    ("device-classes", &["device-classes/gpu-a"]),
    ("captures", &["projects/a/captures/c"]),
    ("backup-targets", &["backup-targets/a"]),
    ("migrations", &[]),
];

#[tokio::test]
async fn a_node_is_told_its_guests_and_what_they_need() {
    let cell = Cell::new().await;
    for (kind, told) in OF_A_NODE {
        assert_eq!(cell.names(&cell.node, kind).await, told, "{kind}");
        let parent = cell
            .api
            .list_for("projects/b", kind, &Filter::none(), &cell.node)
            .await;
        if let Ok(listed) = parent {
            assert!(listed.items.is_empty(), "{kind} of the other project");
        }
    }
}

#[tokio::test]
async fn the_same_from_the_copies_the_agents_are_served_from() {
    let cell = Cell::new().await;
    cell.api.serve_agents();
    for (kind, told) in OF_A_NODE {
        assert_eq!(cell.names(&cell.node, kind).await, told, "{kind}");
    }
    // And follows a change.
    cell.move_here(Value::Null).await;
    let both = ["projects/a/subnets/s", "projects/b/subnets/s"];
    for _ in 0..100 {
        if cell.names(&cell.node, "subnets").await == both {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the subnet of an arriving guest was never told");
}

#[tokio::test]
async fn a_pool_is_told_its_volumes_and_what_they_need() {
    let cell = Cell::new().await;
    for (kind, told) in [
        ("pools", &["pools/pool-a"][..]),
        ("volumes", &["projects/a/volumes/v"]),
        ("snapshots", &["projects/a/volumes/v/snapshots/s"]),
        ("backups", &["projects/a/backups/b"]),
        ("backup-targets", &["backup-targets/a"]),
    ] {
        assert_eq!(cell.names(&cell.pool, kind).await, told, "{kind}");
    }
    // Of the other images it is told which bytes they are: nobody else can say
    // which files on its disk are of no image any more.
    let images = cell.list(&cell.pool, "images").await;
    let [own, other] = &images[..] else {
        panic!("{images:?}")
    };
    assert_eq!(own["spec"]["source_url"], "https://example.org/os");
    assert_eq!(other["spec"]["digest"], json!(digest("b")));
    assert_eq!(other["spec"]["source_url"], "");
}

#[tokio::test]
async fn a_pool_is_told_the_backup_it_restores_and_where_that_is() {
    let cell = Cell::new().await;
    cell.put::<VolumeSpec, VolumeStatus>(
        "projects/a/volumes/restored",
        json!({ "pool": "pool-a", "source_backup": "projects/b/backups/b" }),
        json!({}),
    )
    .await;
    let both = ["projects/a/backups/b", "projects/b/backups/b"];
    assert_eq!(cell.names(&cell.pool, "backups").await, both);
    let both = ["backup-targets/a", "backup-targets/b"];
    assert_eq!(cell.names(&cell.pool, "backup-targets").await, both);
    // What format it is in, its pool knows.
    let theirs = cell.get(&cell.pool, "pools/pool-b").await.unwrap();
    assert!(theirs["spec"].get("backend").is_some());
    assert_eq!(theirs["status"]["capacity_gib"], 0);
}

#[tokio::test]
async fn what_an_agent_has_no_use_for_is_refused_it() {
    let cell = Cell::new().await;
    for (who, kinds) in [
        (&cell.node, &["volumes", "backups", "pools"][..]),
        (
            &cell.pool,
            &["instances", "nodes", "ports", "bgp-peers", "device-classes"],
        ),
    ] {
        for kind in
            kinds
                .iter()
                .chain(&["projects", "users", "audit", "operations", "roles", "usage"])
        {
            let refused = cell.try_list(who, kind).await;
            assert_eq!(refused, Err(Code::PermissionDenied), "{kind}");
            let watched = cell.api.watch_for("", kind, None, Filter::none(), who);
            let refused = watched.await.err().map(|e| e.code);
            assert_eq!(refused, Some(Code::PermissionDenied), "{kind}");
        }
    }
    for name in [
        "projects/b",
        "projects/b/networks/n",
        "projects/b/subnets/s",
        "projects/b/security-groups/web",
        "projects/b/floatingips/f",
        "projects/b/load-balancers/lb",
        "projects/b/images/os",
        "projects/b/captures/c",
        "backup-targets/b",
        "device-classes/gpu-b",
    ] {
        let refused = cell.get(&cell.node, name).await;
        assert_eq!(refused, Err(Code::PermissionDenied), "{name}");
    }
    let missing = cell.get(&cell.node, "projects/b/networks/none").await;
    assert_eq!(missing, Err(Code::NotFound));
}

#[tokio::test]
async fn a_token_does_not_ask_for_the_share_of_another() {
    let cell = Cell::new().await;
    for (filter, answer) in [
        (Filter::for_node("node-a"), None),
        (Filter::for_node("node-b"), Some(Code::PermissionDenied)),
        (Filter::for_pool("node-a"), Some(Code::PermissionDenied)),
    ] {
        let listed = cell.api.list_for("", "instances", &filter, &cell.node);
        assert_eq!(listed.await.err().map(|e| e.code), answer);
        let watched = cell
            .api
            .watch_for("", "instances", None, filter, &cell.node);
        assert_eq!(watched.await.err().map(|e| e.code), answer);
    }
}

/// A class is asked for when a guest starts, so a guest that only comes here needs
/// none yet, and one that nobody can read does not start.
#[tokio::test]
async fn a_node_is_told_the_device_classes_of_the_guests_assigned_to_it() {
    let cell = Cell::new().await;
    let (mine, theirs) = ("device-classes/gpu-a", "device-classes/gpu-b");
    let told = cell.get(&cell.node, mine).await.unwrap();
    assert_eq!(told["spec"]["matches"], json!(["10de:20b0"]));

    cell.move_here(Value::Null).await;
    let guests = cell.get(&cell.node, "projects/b/instances/web").await;
    assert_eq!(guests.unwrap()["spec"]["user_data"], "secret");
    assert_eq!(cell.names(&cell.node, "device-classes").await, [mine]);
    let refused = cell.get(&cell.node, theirs).await;
    assert_eq!(refused, Err(Code::PermissionDenied));

    let name = "projects/a/instances/web";
    let guest = json!({ "spec": { "node": "node-a" }, "status": 7 });
    cell.put_bytes("instances", name, guest.to_string().into_bytes())
        .await;
    assert!(cell.names(&cell.node, "device-classes").await.is_empty());
}

/// Nothing of a class is a node's to write, one of its own guests' included.
#[tokio::test]
async fn a_node_writes_nothing_of_a_device_class() {
    let cell = Cell::new().await;
    let name = ResourceName::parse("device-classes/gpu-a").unwrap();
    let document = cell.get(&cell.node, "device-classes/gpu-a").await.unwrap();
    let written = cell
        .api
        .report_status(&name, &document, None, &cell.node)
        .await
        .map_err(|e| e.code);
    assert_eq!(written.err(), Some(Code::PermissionDenied));
    let spec = json!({ "spec": { "matches": [] } });
    let patched = cell.api.patch(&name, &spec, None, &cell.node).await;
    assert_eq!(patched.err().map(|e| e.code), Some(Code::PermissionDenied));
    let deleted = cell.api.delete(&name, None, &cell.node).await;
    assert_eq!(deleted.err().map(|e| e.code), Some(Code::PermissionDenied));
}

/// By name, a node has to tell apart what is gone from what is another's.
#[tokio::test]
async fn another_nodes_object_says_whose_it_is_and_no_more() {
    let cell = Cell::new().await;
    for name in [
        "projects/b/instances/web",
        "projects/b/ports/web",
        "projects/b/attachments/disk",
    ] {
        let whole = cell.get(&Identity::new("ops"), name).await.unwrap();
        let short = cell.get(&cell.node, name).await.unwrap();
        for said in ["name", "uid", "revision", "deleted_at"] {
            assert_eq!(short["meta"][said], whole["meta"][said], "{name}: {said}");
        }
        for half in ["spec", "status"] {
            assert_eq!(short[half]["node"], "node-b", "{name}: {half}");
        }
        let text = short.to_string();
        for unsaid in ["secret", "10.0.0.5", "networks", "images", "volumes"] {
            assert!(!text.contains(unsaid), "{name} says {unsaid}: {text}");
        }
        let own = name.replace("projects/b", "projects/a");
        let own = cell.get(&cell.node, &own).await.unwrap();
        assert_ne!(own["spec"], short["spec"]);
    }
    let short = cell.get(&cell.node, "projects/b/instances/web").await;
    serde_json::from_value::<Instance>(short.unwrap()).expect("it is a whole document");
}

/// A node that was fenced ends what still runs there, because of this label.
#[tokio::test]
async fn a_guest_that_was_taken_from_a_node_says_so() {
    let cell = Cell::new().await;
    let name = "projects/b/instances/web";
    let ops = Identity::new("ops");
    let mut stored = cell.get(&ops, name).await.unwrap();
    stored["meta"]["labels"] = json!({ "velstra.io/fenced-from": "node-a", "of": "a customer" });
    let bytes = stored.to_string().into_bytes();
    cell.put_bytes("instances", name, bytes).await;
    let short = cell.get(&cell.node, name).await.unwrap();
    let labels = json!({ "velstra.io/fenced-from": "node-a" });
    assert_eq!(short["meta"]["labels"], labels);
}

#[tokio::test]
async fn a_guest_on_its_way_here_is_told_whole_until_it_is_over() {
    let cell = Cell::new().await;
    for api_has_copies in [false, true] {
        if api_has_copies {
            cell.api.serve_agents();
        }
        cell.move_here(Value::Null).await;
        for name in [
            "projects/b/instances/web",
            "projects/b/ports/web",
            "projects/b/attachments/disk",
        ] {
            let ops = cell.get(&Identity::new("ops"), name).await.unwrap();
            let told = cell.get(&cell.node, name).await.unwrap();
            assert_eq!(told["spec"], ops["spec"], "{name}");
        }
        // Still not in the list of what it holds.
        let own = ["projects/a/instances/web"];
        assert_eq!(cell.names(&cell.node, "instances").await, own);
        cell.move_here(json!(1)).await;
        // A copy in memory is one event behind.
        let mut tries = 0;
        while cell
            .get(&cell.node, "projects/b/instances/web")
            .await
            .unwrap()["spec"]["user_data"]
            == "secret"
        {
            assert!(api_has_copies && tries < 100, "it is still told whole");
            tries += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[tokio::test]
async fn of_the_other_nodes_a_node_is_told_where_they_are() {
    let cell = Cell::new().await;
    cell.put::<NodeSpec, NodeStatus>(
        "nodes/node-b",
        json!({ "gateway": true, "labels": ["rack-7"], "fence_after_s": 4242 }),
        json!({ "console_endpoint": "192.0.2.4:8447", "reached_at": ["192.0.2.5"],
                "agent_version": "9",
                "last_heartbeat": 77, "images": ["sha256-x"] }),
    )
    .await;
    let nodes = cell.list(&cell.node, "nodes").await;
    let names: Vec<String> = nodes.iter().map(name_of).collect();
    assert_eq!(names, ["nodes/node-a", "nodes/node-b"]);
    let other = &nodes[1];
    assert_eq!(other["status"]["console_endpoint"], "192.0.2.4:8447");
    assert_eq!(other["status"]["reached_at"], json!(["192.0.2.5"]));
    assert_eq!(other["spec"]["gateway"], true);
    assert_eq!(other["status"]["last_heartbeat"], 0);
    for unsaid in ["rack-7", "4242", "sha256-x", "\"9\""] {
        assert!(!other.to_string().contains(unsaid), "{unsaid}: {other}");
    }
    assert_eq!(cell.get(&cell.node, "nodes/node-b").await.unwrap(), *other);
}

#[tokio::test]
async fn a_node_of_the_ceph_cluster_is_told_what_its_steps_are_worked_out_from() {
    let cell = Cell::new().await;
    let ceph = json!({ "monitor": true, "installed": true, "client_keyring": "secret" });
    let mut seen = serde_json::to_value(velstra_cloud_model::ceph::NodeCeph::default()).unwrap();
    for (field, value) in ceph.as_object().unwrap() {
        seen[field] = value.clone();
    }
    let status = json!({ "last_heartbeat": 77, "ceph": seen, "agent_version": "9" });
    cell.put::<NodeSpec, NodeStatus>("nodes/node-b", json!({}), status)
        .await;
    // Its own word does not make it one of the cluster.
    let says_so = json!({ "ceph": seen });
    cell.put::<NodeSpec, NodeStatus>("nodes/node-a", json!({}), says_so)
        .await;
    for (monitors, is_told) in [(json!(["node-b"]), false), (json!(["node-a"]), true)] {
        cell.put::<CephClusterSpec, CephClusterStatus>(
            "ceph-clusters/ceph",
            json!({ "monitors": monitors }),
            json!({ "client_keyring": "for every hypervisor" }),
        )
        .await;
        let clusters = cell.list(&cell.node, "ceph-clusters").await;
        let keyring = &clusters[0]["status"]["client_keyring"];
        assert_eq!(keyring, "for every hypervisor");
        let other = cell.get(&cell.node, "nodes/node-b").await.unwrap();
        assert_eq!(other["status"]["ceph"]["monitor"] == json!(true), is_told);
        assert_eq!(other["status"]["last_heartbeat"] == json!(77), is_told);
        assert!(!other.to_string().contains("secret"), "{other}");
        assert_ne!(other["status"]["agent_version"], "9");
    }
}

#[tokio::test]
async fn a_gateway_is_told_what_the_cell_announces() {
    let cell = Cell::new().await;
    let expected = |yes: &'static [&'static str], no: &'static [&'static str], is: bool| {
        let mut all: BTreeSet<&str> = no.iter().copied().collect();
        if is {
            all.extend(yes);
        }
        all.into_iter().map(String::from).collect::<Vec<_>>()
    };
    for (node, is) in [("node-b", false), ("node-a", true)] {
        cell.gateway(node).await;
        let sessions: &[&str] = if is { &["bgp-peers/a"] } else { &[] };
        assert_eq!(cell.names(&cell.node, "bgp-peers").await, sessions);
        let other = cell.get(&cell.node, "bgp-peers/b").await;
        assert_eq!(other, Err(Code::PermissionDenied));
        assert_eq!(
            cell.names(&cell.node, "networks").await,
            expected(&["networks/public"], &["projects/a/networks/n"], is)
        );
        assert_eq!(
            cell.names(&cell.node, "subnets").await,
            expected(&["subnets/public"], &["projects/a/subnets/s"], is)
        );
        assert_eq!(
            cell.names(&cell.node, "floatingips").await,
            expected(
                &["projects/b/floatingips/f"],
                &["projects/a/floatingips/f"],
                is
            )
        );
    }
}

/// An address is carried only by a node that sees which subnet holds it, and what
/// network that is.
#[tokio::test]
async fn a_node_is_told_the_subnet_of_an_address_in_front_of_its_guest() {
    let cell = Cell::new().await;
    cell.gateway("node-b").await;
    let private = ["projects/a/subnets/s"];
    assert_eq!(cell.names(&cell.node, "subnets").await, private);
    cell.put::<FloatingIpSpec, FloatingIpStatus>(
        "projects/a/floatingips/f",
        json!({ "port": "projects/a/ports/web", "address": "192.0.2.9",
                "subnet": "subnets/public" }),
        json!({}),
    )
    .await;
    let subnets = ["projects/a/subnets/s", "subnets/public"];
    assert_eq!(cell.names(&cell.node, "subnets").await, subnets);
    let networks = ["networks/public", "projects/a/networks/n"];
    assert_eq!(cell.names(&cell.node, "networks").await, networks);
    let public = cell.get(&cell.node, "networks/public").await.unwrap();
    assert_eq!(public["spec"]["external"], true);
    // Of the addresses on it still only its own.
    let own = ["projects/a/floatingips/f"];
    assert_eq!(cell.names(&cell.node, "floatingips").await, own);
}

/// A node clears away the bytes of images the cell no longer has.
#[tokio::test]
async fn a_node_is_told_which_of_its_cached_images_the_cell_still_has() {
    let cell = Cell::new().await;
    let stored = velstra_cloud_model::images::stored_name(&digest("b")).unwrap();
    cell.put::<NodeSpec, NodeStatus>("nodes/node-a", json!({}), json!({ "images": [stored] }))
        .await;
    let images = cell.list(&cell.node, "images").await;
    assert_eq!(images.len(), 2);
    assert_eq!(name_of(&images[1]), "projects/b/images/os");
    assert_eq!(images[1]["spec"]["digest"], json!(digest("b")));
    assert_eq!(images[1]["spec"]["source_url"], "");
}

#[tokio::test]
async fn a_node_is_told_the_target_its_image_lies_on() {
    let cell = Cell::new().await;
    cell.put::<ImageSpec, ImageStatus>(
        "projects/a/images/os",
        json!({ "digest": digest("a"), "source_url": "file:///srv/b/os.raw" }),
        json!({}),
    )
    .await;
    let both = ["backup-targets/a", "backup-targets/b"];
    assert_eq!(cell.names(&cell.node, "backup-targets").await, both);
}

/// An agent takes down what is no longer in its list. What cannot be told is told
/// with the rest of its project.
#[tokio::test]
async fn what_may_be_needed_is_told() {
    let cell = Cell::new().await;
    let name = "projects/b/ports/web";
    for (port, is_told) in [
        // It still says that it is another node's.
        (
            json!({ "spec": { "node": "node-b" }, "status": { "node": null } }),
            false,
        ),
        // It may be this one's, and does not say what it is on.
        (json!({ "spec": { "node": "node-a" }, "status": 7 }), true),
        (json!(7), true),
    ] {
        let bytes = port.to_string().into_bytes();
        cell.put_bytes("ports", name, bytes).await;
        for kind in ["networks", "subnets", "security-groups", "floatingips"] {
            let listed = cell
                .api
                .list_for("", kind, &Filter::none(), &cell.node)
                .await;
            let listed = listed.unwrap();
            // Who is in a group cannot be told, but that it is there can.
            let unread = listed.unreadable.iter().map(|unread| unread.name.clone());
            let mut names = listed.items.iter().map(name_of).chain(unread);
            let is_there = names.any(|n| n.starts_with("projects/b/"));
            assert_eq!(is_there, is_told, "{kind} for {port}");
        }
    }
}

#[tokio::test]
async fn a_watch_says_nothing_of_what_is_anothers() {
    let cell = Cell::new().await;
    let mut streams = Vec::new();
    for kind in ["instances", "subnets"] {
        let watched = cell
            .api
            .watch_for("", kind, None, Filter::none(), &cell.node);
        streams.push((kind, Box::pin(watched.await.unwrap())));
    }
    for of in ["b", "a"] {
        cell.fill(of).await;
    }
    for of in ["b", "a"] {
        for (kind, rest) in [("instances", "instances/web"), ("subnets", "subnets/s")] {
            let name = format!("projects/{of}/{rest}");
            let key = key_for(CELL, kind, &name);
            cell.store.delete(&key, Expect::Any).await.unwrap();
        }
    }
    for (kind, stream) in &mut streams {
        let mut seen = Vec::new();
        while seen.len() < 2 {
            let next = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
            seen.push(match next.expect("nothing came").unwrap() {
                WatchEvent::Put(object) => (name_of(&object), true),
                WatchEvent::Delete { name, .. } => (name, false),
                WatchEvent::Resync => panic!("nothing was missed"),
            });
        }
        assert!(
            seen.iter().all(|(name, _)| name.starts_with("projects/a/")),
            "{kind}: {seen:?}"
        );
        assert_eq!((seen[0].1, seen[1].1), (true, false));
    }
}

/// A store that can end its watches and then not be listed again, or say nothing
/// on them.
#[derive(Default)]
struct Leaving {
    inner: MemoryStore,
    is_away: tokio::sync::watch::Sender<bool>,
    is_silent: tokio::sync::watch::Sender<bool>,
}

#[async_trait::async_trait]
impl Store for Leaving {
    async fn get(&self, key: &str) -> StoreResult<Option<Entry>> {
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> StoreResult<Vec<Entry>> {
        self.inner.list(prefix).await
    }
    async fn list_at(&self, prefix: &str) -> StoreResult<(Vec<Entry>, Revision)> {
        let is_away = *self.is_away.borrow();
        match is_away {
            true => Err(StoreError::Backend("away".into())),
            false => self.inner.list_at(prefix).await,
        }
    }
    async fn list_page(&self, of: &str, after: Option<&str>, limit: usize) -> StoreResult<Page> {
        self.inner.list_page(of, after, limit).await
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> StoreResult<Revision> {
        self.inner.put(key, value, expect).await
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> StoreResult<Revision> {
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> StoreResult<Revision> {
        self.inner.delete(key, expect).await
    }
    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        let mut events = self.inner.watch(prefix, from);
        let mut is_away = self.is_away.subscribe();
        let mut is_silent = self.is_silent.subscribe();
        let (tx, rx) = mpsc::channel(64);
        let ended = async move { is_away.wait_for(|away| *away).await.map(|_| ()) };
        let passed_on = async move {
            while let Some(event) = events.recv().await {
                is_silent.wait_for(|silent| !silent).await.ok();
                tx.send(event).await.ok();
            }
        };
        tokio::spawn(futures::future::select(
            Box::pin(ended),
            Box::pin(passed_on),
        ));
        rx
    }
    async fn revision(&self) -> StoreResult<Revision> {
        self.inner.revision().await
    }
}

/// A guest that arrived meanwhile would be missing from a copy that has lost the
/// store, and what it needs from the lists. No answer is what an agent waits at.
#[tokio::test]
async fn a_copy_that_is_behind_does_not_say_what_is_needed() {
    let store = Arc::new(Leaving::default());
    let cell = Cell::over(store.clone()).await;
    cell.api.serve_agents();
    let needed = ["projects/a/subnets/s"];
    assert_eq!(cell.names(&cell.node, "subnets").await, needed);

    store.is_away.send_replace(true);
    let mut tries = 0;
    while cell.try_list(&cell.node, "subnets").await != Err(Code::Unavailable) {
        assert!(tries < 100, "it still answers from the copy");
        tries += 1;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    store.is_away.send_replace(false);
    while cell.try_list(&cell.node, "subnets").await.is_err() {
        assert!(tries < 200, "it does not come back");
        tries += 1;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(cell.names(&cell.node, "subnets").await, needed);
}

/// Told in short, it would be started from nothing.
#[tokio::test]
async fn a_guest_on_its_way_here_is_told_whole_before_the_copies_have_it() {
    let store = Arc::new(Leaving::default());
    let cell = Cell::over(store.clone()).await;
    cell.api.serve_agents();
    assert_eq!(cell.names(&cell.node, "subnets").await.len(), 1);
    store.is_silent.send_replace(true);
    cell.move_here(Value::Null).await;
    for name in ["projects/b/instances/web", "projects/b/ports/web"] {
        let told = cell.get(&cell.node, name).await.unwrap();
        let whole = cell.get(&Identity::new("ops"), name).await.unwrap();
        assert_eq!(told["spec"], whole["spec"], "{name}");
    }
    assert_eq!(cell.names(&cell.node, "subnets").await.len(), 1);
}

/// The minute after a move ends without anything being written.
#[tokio::test]
async fn a_move_that_is_over_stops_counting_by_itself() {
    let cell = Cell::new().await;
    cell.move_here(json!(Timestamp::now().0 - 57_000)).await;
    cell.api.serve_agents();
    assert_eq!(cell.names(&cell.node, "subnets").await.len(), 2);
    tokio::time::sleep(Duration::from_millis(3_100)).await;
    assert_eq!(cell.names(&cell.node, "subnets").await.len(), 1);
}

/// An object nobody can read is told of where it may be needed, and only there.
#[tokio::test]
async fn an_unreadable_object_that_is_not_needed_is_not_told_of() {
    let cell = Cell::new().await;
    for (kind, rest) in [
        ("networks", "networks/n"),
        ("subnets", "subnets/s"),
        ("security-groups", "security-groups/web"),
        ("load-balancers", "load-balancers/lb"),
        ("floatingips", "floatingips/f"),
    ] {
        for of in ["a", "b"] {
            let name = format!("projects/{of}/{rest}");
            cell.put_bytes(kind, &name, b"{}".to_vec()).await;
        }
        let listed = cell
            .api
            .list_for("", kind, &Filter::none(), &cell.node)
            .await;
        let unread = listed.unwrap().unreadable;
        let names: Vec<&str> = unread.iter().map(|unread| unread.name.as_str()).collect();
        assert_eq!(names, [format!("projects/a/{rest}")], "{kind}");
    }
}

impl Cell {
    /// A network of the project `b`, made at this time.
    async fn network_of_b(&self, id: &str, vni: u32, since: u64) -> String {
        self.network(&format!("projects/b/networks/{id}"), vni, since)
            .await
    }

    async fn network(&self, name: &str, vni: u32, since: u64) -> String {
        let id = name.rsplit('/').next().unwrap();
        let mut meta = Meta::new(name.parse().unwrap(), Placement::new("eu-central", CELL));
        meta.created_at = Timestamp(since);
        meta.uid = id.into();
        meta.labels.insert("team".into(), "secret".into());
        meta.deleted_at = Some(Timestamp(9));
        let spec = NetworkSpec {
            vni,
            mtu: 9000,
            host_bridge: "secret".into(),
            ..Default::default()
        };
        let network = Resource::new(meta, spec, NetworkStatus::default());
        let bytes = serde_json::to_vec(&network).unwrap();
        self.put_bytes("networks", name, bytes).await;
        name.to_string()
    }

    /// `projects/a/networks/n` with the number 7, made at 100.
    async fn network_of_a(&self) {
        let name = "projects/a/networks/n";
        let mut meta = Meta::new(name.parse().unwrap(), Placement::new("eu-central", CELL));
        meta.created_at = Timestamp(100);
        let spec = NetworkSpec {
            vni: 7,
            ..Default::default()
        };
        let network = Resource::new(meta, spec, NetworkStatus::default());
        let bytes = serde_json::to_vec(&network).unwrap();
        self.put_bytes("networks", name, bytes).await;
    }
}

/// Two networks with one number are one segment, and the older one has it. A node
/// can say so only when it is told of that one.
#[tokio::test]
async fn a_node_is_told_which_older_network_has_the_number_of_one_of_its_own() {
    let cell = Cell::new().await;
    cell.network_of_a().await;
    cell.network_of_b("younger", 7, 101).await;
    cell.network_of_b("other", 9, 1).await;
    let only_its_own = ["projects/a/networks/n"];
    assert_eq!(cell.names(&cell.node, "networks").await, only_its_own);

    let older = cell.network_of_b("older", 7, 99).await;
    let listed = cell.list(&cell.node, "networks").await;
    let mut names: Vec<String> = listed.iter().map(name_of).collect();
    names.sort();
    assert_eq!(names, ["projects/a/networks/n", older.as_str()]);
    let short = listed.iter().find(|n| name_of(n) == older).unwrap();
    for told in [short, &cell.get(&cell.node, &older).await.unwrap()] {
        let read: Network = serde_json::from_value(told.clone()).unwrap();
        assert_eq!((read.spec.vni, read.meta.created_at), (7, Timestamp(99)));
        assert_eq!(read.meta.uid, "older");
        let nothing_else = NetworkSpec {
            vni: 7,
            ..Default::default()
        };
        assert_eq!(read.spec, nothing_else);
        assert_eq!(read.status, NetworkStatus::default());
        assert!(read.meta.labels.is_empty() && read.meta.deleted_at.is_none());
        assert!(velstra_cloud_model::share::is_short(&read.meta));
        assert!(!told.to_string().contains("secret"), "{told}");
    }
    // A pool makes no wire.
    let refused = cell.try_list(&cell.pool, "networks").await;
    assert_eq!(refused, Err(Code::PermissionDenied));
}

/// Made at the same moment, the uid decides, and then the name.
#[tokio::test]
async fn of_two_made_at_one_moment_a_node_is_told_the_one_that_has_the_number() {
    let cell = Cell::new().await;
    let own = "projects/a/networks/n";
    for (uid, is_told) in [("0", true), ("z", false)] {
        cell.network_of_a().await;
        let mut stored = cell.get(&Identity::new("ops"), own).await.unwrap();
        stored["meta"]["uid"] = json!("m");
        cell.put_bytes("networks", own, stored.to_string().into_bytes())
            .await;
        cell.network_of_b(uid, 7, 100).await;
        let names = cell.names(&cell.node, "networks").await;
        let theirs = format!("projects/b/networks/{uid}");
        assert_eq!(names.contains(&theirs), is_told, "{names:?}");
    }
}

/// That is asked of every network it is told whole, for whatever reason.
#[tokio::test]
async fn an_older_network_is_told_for_each_that_is_told_whole() {
    let cell = Cell::new().await;
    cell.gateway("node-a").await;
    let public = json!({ "vni": 1, "external": true });
    cell.put::<NetworkSpec, NetworkStatus>("networks/public", public, json!({}))
        .await;
    let before_public = cell.network_of_b("before-public", 1, 1).await;
    // Neither of these two is told, so nor is the older for the younger.
    cell.network_of_b("nine", 9, 2).await;
    cell.network_of_b("also-nine", 9, 1).await;
    let names = cell.names(&cell.node, "networks").await;
    assert_eq!(
        names,
        ["networks/public", "projects/a/networks/n", &before_public]
    );

    // A port that does not say its network, so it may be any of its project.
    let cell = Cell::new().await;
    cell.network_of_a().await;
    cell.put_bytes("ports", "projects/a/ports/odd", b"{}".to_vec())
        .await;
    let second = cell.network("projects/a/networks/o", 7, 200).await;
    let between = cell.network_of_b("between", 7, 150).await;
    let names = cell.names(&cell.node, "networks").await;
    assert_eq!(names, ["projects/a/networks/n", &second, &between]);
}

/// Nobody can tell how old it is, so it counts whenever it says the number.
#[tokio::test]
async fn a_node_is_told_of_an_unreadable_network_with_the_number_of_its_own() {
    let cell = Cell::new().await;
    cell.network_of_a().await;
    for (vni, is_told) in [(json!(7), true), (json!(9), false), (json!("7"), false)] {
        let odd = json!({ "spec": { "vni": vni, "host_bridge": "secret" } });
        let name = "projects/b/networks/odd";
        cell.put_bytes("networks", name, odd.to_string().into_bytes())
            .await;
        let listed = cell
            .api
            .list_for("", "networks", &Filter::none(), &cell.node)
            .await
            .unwrap();
        let told: Vec<Value> = listed.unreadable.iter().map(|u| u.told()).collect();
        let all = [json!({ "name": name, "spec": { "vni": 7 } })];
        assert_eq!(told, all[..usize::from(is_told)], "{vni}");
    }
}

/// The agent looks again when one appears, and when it is gone.
#[tokio::test]
async fn a_watch_says_when_an_older_network_with_the_number_comes_and_goes() {
    let cell = Cell::new().await;
    cell.network_of_a().await;
    let watched = cell
        .api
        .watch_for("", "networks", None, Filter::none(), &cell.node);
    let mut stream = Box::pin(watched.await.unwrap());
    cell.network_of_b("other", 9, 1).await;
    let older = cell.network_of_b("older", 7, 99).await;
    let key = key_for(CELL, "networks", &older);
    let mut next = async || {
        let next = tokio::time::timeout(Duration::from_secs(5), stream.next()).await;
        next.expect("nothing came").unwrap()
    };
    match next().await {
        WatchEvent::Put(told) => {
            assert_eq!(name_of(&told), older);
            assert!(!told.to_string().contains("secret"), "{told}");
        }
        other => panic!("{other:?}"),
    }
    cell.store.delete(&key, Expect::Any).await.unwrap();
    match next().await {
        WatchEvent::Delete { name, .. } => assert_eq!(name, older),
        other => panic!("{other:?}"),
    }
}

/// What happened between a list and the watch from it: either the agent is told, or
/// it is told to list again.
#[tokio::test]
async fn a_watch_from_a_list_misses_no_delete() {
    let cell = Cell::new().await;
    let listed = cell
        .api
        .list_for("", "subnets", &Filter::none(), &cell.node)
        .await
        .unwrap();
    let key = key_for(CELL, "subnets", "projects/a/subnets/s");
    cell.store.delete(&key, Expect::Any).await.unwrap();
    let from = Some(listed.revision);
    let watched = cell
        .api
        .watch_for("", "subnets", from, Filter::none(), &cell.node);
    let mut events = Box::pin(watched.await.unwrap());
    let next = tokio::time::timeout(Duration::from_secs(5), events.next()).await;
    assert_eq!(next.expect("nothing came"), Some(WatchEvent::Resync));
    assert_eq!(events.next().await, None);
}

/// The ways in other than list, watch and get.
#[tokio::test]
async fn the_other_questions_are_not_for_an_agent() {
    let cell = Cell::new().await;
    let address = ResourceName::parse("projects/a/floatingips/f").unwrap();
    for refused in [
        cell.api.explain_reach(&address, &cell.node).await.err(),
        cell.api.metrics(&cell.node).await.err(),
        cell.api.explain_cpu(&cell.node).await.err(),
    ] {
        assert_eq!(refused.map(|e| e.code), Some(Code::PermissionDenied));
    }
}

#[tokio::test]
async fn a_node_is_told_the_names_on_the_subnets_of_its_guests() {
    let cell = Cell::new().await;
    let named = |rows: Vec<Value>| -> Vec<Value> {
        rows.into_iter().map(|mut r| r["subnet"].take()).collect()
    };
    let told = cell.api.directory(&cell.node).await.unwrap();
    assert_eq!(named(told), [json!("projects/a/subnets/s")]);
    let all = cell.api.directory(&Identity::new("ops")).await.unwrap();
    assert_eq!(all.len(), 2);
    for who in [&cell.pool, &Identity::new("somebody")] {
        let refused = cell.api.directory(who).await.err().map(|e| e.code);
        assert_eq!(refused, Some(Code::PermissionDenied));
    }
}

/// An agent acts on what it reads and writes it back. What a project does not read of
/// its objects, the agent of the node and that of the pool do.
#[tokio::test]
async fn an_agent_reads_its_objects_as_they_are_stored() {
    let cell = Cell::new().await;
    let said = json!([{
        "kind": "HostActions", "status": "False", "reason": "ActionFailed",
        "message": "node-a: see nodes/node-a and projects/b/instances/web",
        "observed_generation": 1, "last_transition": 1,
    }]);
    let on = |half: Value| {
        let mut half = half;
        half["conditions"] = said.clone();
        half
    };
    let node = json!({ "node": "node-a" });
    cell.put::<InstanceSpec, InstanceStatus>(
        "projects/a/instances/web",
        node.clone(),
        on(json!({ "node": "node-a", "devices": ["0000:41:00.0"], "vmm_pid": 4711 })),
    )
    .await;
    let place = "rbd:cell-pool-7/v-0001";
    let tap = json!({ "node": "node-a", "tap_device": "vt0a1b2c3d" });
    cell.put::<AttachmentSpec, AttachmentStatus>(
        "projects/a/attachments/d",
        json!({ "node": "node-a", "at": place, "instance": "projects/a/instances/web",
                "volume": "projects/a/volumes/d" }),
        on(node.clone()),
    )
    .await;
    cell.put::<VolumeSpec, VolumeStatus>(
        "projects/a/volumes/d",
        json!({ "pool": "pool-a" }),
        on(json!({ "pool": "pool-a", "at": place })),
    )
    .await;
    cell.put::<PortSpec, PortStatus>("projects/a/ports/web", node, on(tap))
        .await;
    cell.put::<BackupSpec, BackupStatus>(
        "projects/a/backups/x",
        json!({ "pool": "pool-a", "volume": "projects/a/volumes/v" }),
        on(json!({ "agent": "pool-a", "verify_error": "/srv/x on node-a" })),
    )
    .await;
    for (who, kind, object) in [
        (&cell.node, "instances", "projects/a/instances/web"),
        (&cell.node, "ports", "projects/a/ports/web"),
        (&cell.node, "attachments", "projects/a/attachments/d"),
        (&cell.pool, "volumes", "projects/a/volumes/d"),
        (&cell.pool, "backups", "projects/a/backups/x"),
    ] {
        let key = key_for(CELL, kind, object);
        let entry = cell.store.get(&key).await.unwrap().unwrap();
        let stored: Value = serde_json::from_slice(&entry.value).unwrap();
        let is_whole = |read: &Value, at: &str| {
            for half in ["spec", "status"] {
                for (field, value) in stored[half].as_object().unwrap() {
                    let read = &read[half][field];
                    assert!(
                        read == value || (value.is_null() && read.is_null()),
                        "{at} {kind}: {half}.{field} is {read}, and {value} is stored"
                    );
                }
            }
        };
        is_whole(&cell.get(who, object).await.unwrap(), "a read of");
        let listed = cell.list(who, kind).await;
        let one = listed.iter().find(|o| {
            let name = velstra_cloud_api::json::joined(&o["meta"]["name"]);
            name.as_deref() == Some(object)
        });
        is_whole(one.expect("it is in the list"), "a list of");
        let watched = cell.api.watch_for("", kind, None, Filter::none(), who);
        let mut events = Box::pin(watched.await.unwrap());
        cell.put_bytes(kind, object, entry.value.clone()).await;
        let event = tokio::time::timeout(Duration::from_secs(10), events.next()).await;
        let Ok(Some(WatchEvent::Put(document))) = event else {
            panic!("no event of {object}: {event:?}")
        };
        is_whole(&document, "a watch of");
    }
}
