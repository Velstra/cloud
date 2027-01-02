//! A guest whose node never lets go of it. Only an operator ends that, knowingly, and only
//! when nothing of it can still run.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use async_trait::async_trait;
use serde_json::json;
use tokio::sync::mpsc;
use velstra_cloud_api::{Api, ApiError, Code, Identity, StaticTokenVerifier, TokenVerifier};
use velstra_cloud_model::{
    ha::FENCED_HEARTBEAT_LABEL,
    letting_go::{DISK_NOT_DELETED, NOT_TAKEN_DOWN},
    meta::{Condition, ConditionStatus, Meta, Placement, ResourceName, Revision, Timestamp},
    resources::{
        Instance, InstanceSpec, InstanceStatus, NODE_RELEASE_FINALIZER, Node, NodeSpec, NodeStatus,
        Port, PortSpec, PortStatus,
    },
};
use velstra_cloud_store::{
    Admission, Entry, Event, Expect, MemoryStore, Page, Result as Stored, Store, StoreError,
};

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

const NOTHING: u8 = 0;
/// Somebody else writes to the guest right after it.
const IS_OVERTAKEN: u8 = 1;
/// It is made, and the answer is lost.
const IS_UNANSWERED: u8 = 2;
/// It is not made.
const IS_REFUSED: u8 = 3;

/// What happens to the next write to the guest.
#[derive(Default)]
struct Disturbed {
    inner: MemoryStore,
    next: AtomicU8,
}

#[async_trait]
impl Store for Disturbed {
    async fn get(&self, key: &str) -> Stored<Option<Entry>> {
        self.inner.get(key).await
    }
    async fn list(&self, prefix: &str) -> Stored<Vec<Entry>> {
        self.inner.list(prefix).await
    }
    async fn list_at(&self, prefix: &str) -> Stored<(Vec<Entry>, Revision)> {
        self.inner.list_at(prefix).await
    }
    async fn list_page(&self, prefix: &str, after: Option<&str>, limit: usize) -> Stored<Page> {
        self.inner.list_page(prefix, after, limit).await
    }
    async fn put(&self, key: &str, value: Vec<u8>, expect: Expect) -> Stored<Revision> {
        let next = match key.ends_with(GUEST) {
            true => self.next.swap(NOTHING, Ordering::Relaxed),
            false => NOTHING,
        };
        let away = |may_be_done| StoreError::Unavailable {
            may_be_done,
            why: "no answer".into(),
        };
        if next == IS_REFUSED {
            return Err(away(false));
        }
        let written = self.inner.put(key, value.clone(), expect).await?;
        match next {
            IS_OVERTAKEN => {
                self.inner.put(key, value, Expect::Any).await?;
            }
            IS_UNANSWERED => return Err(away(true)),
            _ => {}
        }
        Ok(written)
    }
    async fn put_admitted(
        &self,
        key: &str,
        value: Vec<u8>,
        expect: Expect,
        admission: &Admission,
    ) -> Stored<Revision> {
        self.inner.put_admitted(key, value, expect, admission).await
    }
    async fn delete(&self, key: &str, expect: Expect) -> Stored<Revision> {
        self.inner.delete(key, expect).await
    }
    fn watch(&self, prefix: &str, from: Option<Revision>) -> mpsc::Receiver<Event> {
        self.inner.watch(prefix, from)
    }
    async fn revision(&self) -> Stored<Revision> {
        self.inner.revision().await
    }
}

struct Cell {
    api: Api,
    store: Arc<Disturbed>,
}

impl Cell {
    async fn new() -> Self {
        let store = Arc::new(Disturbed::default());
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

    /// What the audit log has of forced deletes of the guest.
    async fn audited(&self) -> Vec<String> {
        let audit = self.store.list("/cell-1/audit/").await.unwrap();
        let lines = audit
            .iter()
            .map(|e| String::from_utf8_lossy(&e.value).to_string());
        lines
            .filter(|line| line.contains("force-delete") && line.contains(GUEST))
            .collect()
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
    let audited = cell.audited().await;
    assert_eq!(audited.len(), 1);
    assert!(!audited[0].contains("node-a"), "{audited:?}");
}

/// Once its guard is off it goes, whatever becomes of the rest of the request.
#[tokio::test]
async fn a_forced_delete_is_written_down_also_when_it_is_disturbed() {
    for (next, says) in [
        (IS_OVERTAKEN, "deleted it by force"),
        (IS_UNANSWERED, "it may be gone"),
    ] {
        let cell = Cell::new().await;
        cell.guest(true, DISK_NOT_DELETED).await;
        cell.store.next.store(next, Ordering::Relaxed);
        let forced = cell.force(GUEST, OPERATOR).await;
        match next {
            IS_OVERTAKEN => assert!(!forced.unwrap(), "its controller takes it away"),
            _ => assert_eq!(forced.unwrap_err().code, Code::Unavailable),
        }
        let who = Identity::new(OPERATOR);
        let left = cell.api.get(&name(GUEST), &who).await.unwrap();
        assert_eq!(left["meta"]["finalizers"], json!([]));
        let audited = cell.audited().await;
        assert_eq!(audited.len(), 1);
        assert!(audited[0].contains(says), "{audited:?}");
    }
}

#[tokio::test]
async fn a_forced_delete_that_was_not_made_is_not_written_down() {
    let cell = Cell::new().await;
    cell.guest(true, DISK_NOT_DELETED).await;
    cell.store.next.store(IS_REFUSED, Ordering::Relaxed);
    assert!(cell.force(GUEST, OPERATOR).await.is_err());
    assert!(cell.audited().await.is_empty());
    assert!(cell.force(GUEST, OPERATOR).await.unwrap());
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

/// While it is moved, something of it can be on both. The operator has to look on each.
#[tokio::test]
async fn the_answer_names_every_node_that_may_have_something_of_it() {
    for (meant_for, left_on) in [
        ("node-a", json!(["node-a"])),
        ("node-b", json!(["node-a", "node-b"])),
    ] {
        let cell = Cell::new().await;
        cell.guest(true, DISK_NOT_DELETED).await;
        let key = format!("/cell-1/instances/{GUEST}");
        let stored = cell.store.get(&key).await.unwrap().unwrap();
        let mut guest: Instance = serde_json::from_slice(&stored.value).unwrap();
        guest.spec.node = Some(meant_for.into());
        cell.put(GUEST, &guest).await;
        let forced = cell
            .api
            .force_delete(&name(GUEST), &Identity::new(OPERATOR))
            .await
            .unwrap();
        assert!(forced.gone);
        assert_eq!(forced.resource["may_be_left_on"], left_on);
        assert!(!cell.audited().await[0].contains("node-"));
    }
}
