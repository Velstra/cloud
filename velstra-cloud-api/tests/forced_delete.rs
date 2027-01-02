//! A guest whose node never lets go of it. Only an operator ends that, knowingly, and only
//! when nothing of it can still run.

use std::sync::Arc;

use serde_json::json;
use velstra_cloud_api::{Api, ApiError, Code, Identity, StaticTokenVerifier, TokenVerifier};
use velstra_cloud_model::{
    ha::FENCED_HEARTBEAT_LABEL,
    letting_go::{DISK_NOT_DELETED, NOT_TAKEN_DOWN},
    meta::{Condition, ConditionStatus, Meta, Placement, ResourceName, Timestamp},
    resources::{
        Instance, InstanceSpec, InstanceStatus, NODE_RELEASE_FINALIZER, Node, NodeSpec, NodeStatus,
        Port, PortSpec, PortStatus,
    },
};
use velstra_cloud_store::{Expect, MemoryStore, Store};

const OPERATOR: &str = "ops";
const ADA: &str = "ada";
const GUEST: &str = "projects/p1/instances/db";
const PORT: &str = "projects/p1/ports/eth0";
const NODE: &str = "nodes/node-a";

fn name(text: &str) -> ResourceName {
    ResourceName::parse(text).unwrap()
}

fn meta(object: &str, is_deleting: bool) -> Meta {
    let mut meta = Meta::new(name(object), Placement::new("eu-central", "cell-1"));
    meta.add_finalizer(NODE_RELEASE_FINALIZER);
    meta.deleted_at = is_deleting.then(Timestamp::now);
    meta
}

struct Cell {
    api: Api,
    store: Arc<dyn Store>,
}

impl Cell {
    async fn new() -> Self {
        let store: Arc<dyn Store> = Arc::new(MemoryStore::new());
        let verifier: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("t"));
        let api = Api::new(store.clone(), "eu-central", "cell-1", verifier)
            .with_cell_admins(vec![OPERATOR.to_string()]);
        let project = json!({"id": "p1", "spec": {
            "quota": {}, "bindings": [{"role": "admin", "members": [ADA]}],
        }});
        let ops = Identity::new(OPERATOR);
        api.create("", "projects", &project, &ops).await.unwrap();
        let cell = Self { api, store };
        cell.node(None).await;
        cell
    }

    async fn put(&self, object: &str, stored: &impl serde::Serialize) {
        let key = format!("/cell-1/{}/{object}", name(object).collection());
        let bytes = serde_json::to_vec(stored).unwrap();
        self.store.put(&key, bytes, Expect::Any).await.unwrap();
    }

    /// Last heard at 1000, and confirmed to be off for this heartbeat.
    async fn node(&self, confirmed: Option<&str>) {
        let meta = Meta::new(name(NODE), Placement::new("eu-central", "cell-1"));
        let mut node = Node::new(meta, NodeSpec::default(), NodeStatus::default());
        node.status.last_heartbeat = Timestamp(1_000);
        if let Some(at) = confirmed {
            let label = FENCED_HEARTBEAT_LABEL.to_string();
            node.meta.labels.insert(label, at.to_string());
        }
        self.put(NODE, &node).await;
    }

    /// On its node, which says this of letting go.
    async fn guest(&self, is_deleting: bool, reason: &str) {
        let spec = InstanceSpec {
            node: Some("node-a".into()),
            ..Default::default()
        };
        let said = Condition::new(
            "Released",
            ConditionStatus::Unknown,
            reason,
            "node-a could not delete it in /srv/guests/db: input/output error",
            1,
        );
        let status = InstanceStatus {
            node: Some("node-a".into()),
            conditions: vec![said],
            ..Default::default()
        };
        self.put(
            GUEST,
            &Instance::new(meta(GUEST, is_deleting), spec, status),
        )
        .await;
    }

    async fn force(&self, object: &str, subject: &str) -> Result<bool, ApiError> {
        let (object, who) = (name(object), Identity::new(subject));
        let forced = self.api.force_delete(&object, &who).await;
        forced.map(|deleted| deleted.gone)
    }

    async fn is_refused(&self, object: &str, subject: &str, says: &str) {
        let refused = self.force(object, subject).await.unwrap_err();
        let why = refused.to_string();
        assert!(why.contains(says), "{why}");
        assert!(self.is_there(object).await, "{why}");
    }

    async fn is_there(&self, object: &str) -> bool {
        let key = format!("/cell-1/{}/", name(object).collection());
        !self.store.list(&key).await.unwrap().is_empty()
    }
}

#[tokio::test]
async fn a_guest_of_which_only_files_are_left_can_be_let_go() {
    let cell = Cell::new().await;
    cell.guest(true, DISK_NOT_DELETED).await;
    cell.is_refused(GUEST, ADA, "operator").await;
    assert!(cell.force(GUEST, OPERATOR).await.unwrap());
    assert!(!cell.is_there(GUEST).await);

    // And it is written down who did that.
    let audit = cell.store.list("/cell-1/audit/").await.unwrap();
    let told = |entry: &velstra_cloud_store::Entry| {
        let text = String::from_utf8_lossy(&entry.value).to_string();
        text.contains("force-delete") && text.contains(GUEST) && !text.contains("node-a")
    };
    assert!(audit.iter().any(told));
}

#[tokio::test]
async fn a_guest_that_may_run_is_let_go_only_when_its_machine_is_off() {
    for reason in ["TearingDown", NOT_TAKEN_DOWN, "InUse"] {
        let cell = Cell::new().await;
        cell.guest(true, reason).await;
        cell.is_refused(GUEST, OPERATOR, FENCED_HEARTBEAT_LABEL)
            .await;
        // Confirmed for an earlier silence.
        cell.node(Some("999")).await;
        cell.is_refused(GUEST, OPERATOR, FENCED_HEARTBEAT_LABEL)
            .await;
        cell.node(Some("1000")).await;
        assert!(cell.force(GUEST, OPERATOR).await.unwrap(), "{reason}");
        assert!(!cell.is_there(GUEST).await);
    }
}

#[tokio::test]
async fn a_node_that_cannot_be_read_is_not_one_that_is_off() {
    let cell = Cell::new().await;
    cell.guest(true, "TearingDown").await;
    cell.put(NODE, &json!({"meta": {"name": NODE}, "spec": 7}))
        .await;
    assert!(cell.force(GUEST, OPERATOR).await.is_err());
    assert!(cell.is_there(GUEST).await);
}

/// Its node gets the chance to do it first.
#[tokio::test]
async fn only_a_delete_that_was_asked_for_is_forced() {
    let cell = Cell::new().await;
    cell.node(Some("1000")).await;
    cell.guest(false, "InUse").await;
    cell.is_refused(GUEST, OPERATOR, "without force first")
        .await;
    let missing = cell.force("projects/p1/instances/none", OPERATOR).await;
    assert_eq!(missing.unwrap_err().code, Code::NotFound);
}

#[tokio::test]
async fn the_port_of_a_lost_machine_can_be_let_go_too() {
    let cell = Cell::new().await;
    let spec = PortSpec {
        node: Some("node-a".into()),
        ..Default::default()
    };
    let port = Port::new(meta(PORT, true), spec, PortStatus::default());
    cell.put(PORT, &port).await;
    cell.is_refused(PORT, OPERATOR, FENCED_HEARTBEAT_LABEL)
        .await;
    cell.node(Some("1000")).await;
    assert!(cell.force(PORT, OPERATOR).await.unwrap());
    assert!(!cell.is_there(PORT).await);
}

/// The sentence names the machine and a place on it, which is for the operators.
#[tokio::test]
async fn a_project_reads_that_it_waits_and_not_where() {
    for reason in [DISK_NOT_DELETED, NOT_TAKEN_DOWN] {
        let cell = Cell::new().await;
        cell.guest(true, reason).await;
        for (subject, is_told) in [(OPERATOR, true), (ADA, false)] {
            let who = Identity::new(subject);
            let read = cell.api.get(&name(GUEST), &who).await.unwrap();
            let said = read["status"]["conditions"].to_string();
            assert!(said.contains(reason), "{said}");
            assert_eq!(said.contains("/srv/guests"), is_told, "{said}");
            assert_eq!(said.contains("node-a"), is_told, "{said}");
            assert_eq!(said.contains("could not delete it yet"), !is_told, "{said}");
        }
    }
}
