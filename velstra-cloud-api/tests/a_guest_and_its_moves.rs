//! Deleting a guest that was moved.
//!
//! A move that is not over holds its guest: two machines act on what the guest says. One
//! that is over is a record. It stays when the guest goes, and so does what was written
//! down about both.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_api::{Api, Identity, StaticTokenVerifier, TokenVerifier};
use velstra_cloud_model::{
    meta::{Meta, Placement, ResourceName, Timestamp},
    migration::{Migration, MigrationMode, MigrationSpec, MigrationStatus},
    resources::{Instance, Node},
};
use velstra_cloud_store::{Expect, MemoryStore, Store};

const OPERATOR: &str = "ops";
const ADA: &str = "ada";
const GUEST: &str = "projects/p1/instances/web";
const MOVE: &str = "projects/p1/migrations/web-off-a";

fn name(text: &str) -> ResourceName {
    ResourceName::parse(text).unwrap()
}

fn meta(text: &str) -> Meta {
    Meta::new(name(text), Placement::new("eu-central", "cell-1"))
}

struct Cell {
    api: Api,
    store: Arc<dyn Store>,
}

impl Cell {
    /// A guest of Ada's that is on `b`, and was on `a`.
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
        let guest = Instance::new(meta(GUEST), Default::default(), Default::default());
        cell.put(GUEST, json!(guest)).await;
        for node in ["nodes/a", "nodes/b"] {
            let object = Node::new(meta(node), Default::default(), Default::default());
            cell.put(node, json!(object)).await;
        }
        cell
    }

    async fn put(&self, object: &str, document: Value) {
        let key = self.key(object);
        let bytes = serde_json::to_vec(&document).unwrap();
        self.store.put(&key, bytes, Expect::Any).await.unwrap();
    }

    fn key(&self, object: &str) -> String {
        format!("/cell-1/{}/{object}", name(object).collection())
    }

    async fn stored(&self, object: &str) -> Option<Vec<u8>> {
        let found = self.store.get(&self.key(object)).await.unwrap();
        found.map(|entry| entry.value)
    }

    async fn delete(&self, object: &str, who: &str) -> Result<(), String> {
        let who = Identity::new(who);
        let asked = self.api.delete(&name(object), None, &who).await;
        asked.map(|_| ()).map_err(|why| why.to_string())
    }

    /// Whether nothing but the guest's own node would keep it from here on.
    async fn is_on_its_way_out(&self) -> bool {
        match self.stored(GUEST).await {
            Some(bytes) => {
                let guest: Instance = serde_json::from_slice(&bytes).unwrap();
                guest.meta.is_deleting()
            }
            None => true,
        }
    }
}

fn moved(mode: MigrationMode, over: bool, deleted: bool) -> Migration {
    let mut meta = meta(MOVE);
    meta.deleted_at = deleted.then(Timestamp::now);
    meta.add_finalizer("test");
    let spec = MigrationSpec {
        instance: GUEST.into(),
        from_node: "a".into(),
        to_node: "b".into(),
        mode,
        ..Default::default()
    };
    let status = MigrationStatus {
        node: Some("b".into()),
        completed_at: over.then(Timestamp::now),
        ..Default::default()
    };
    Migration::new(meta, spec, status)
}

#[tokio::test]
async fn a_guest_is_held_by_a_move_until_that_is_over() {
    for mode in [MigrationMode::Live, MigrationMode::Reboot] {
        for over in [false, true] {
            for deleted in [false, true] {
                for who in [OPERATOR, ADA] {
                    let what = format!("{mode:?}, over: {over}, deleted: {deleted}, {who}");
                    let cell = Cell::new().await;
                    cell.put(MOVE, json!(moved(mode, over, deleted))).await;
                    let before = cell.stored(MOVE).await;
                    assert!(before.is_some());
                    let answer = cell.delete(GUEST, who).await;
                    assert_eq!(answer.is_ok(), over, "{what}: {answer:?}");
                    assert_eq!(cell.is_on_its_way_out().await, over, "{what}");
                    // The record is as it was, whatever became of the guest.
                    assert_eq!(cell.stored(MOVE).await, before, "{what}");
                }
            }
        }
    }
}

/// Of one nobody can read, only an end that it names is an end.
#[tokio::test]
async fn a_move_nobody_can_read_holds_its_guest_unless_it_says_that_it_is_over() {
    for (status, holds) in [
        (json!({}), true),
        (json!({ "completed_at": null }), true),
        (json!({ "completed_at": "yesterday" }), true),
        (json!({ "completed_at": 5_000 }), false),
    ] {
        let cell = Cell::new().await;
        let lost = json!({
            "meta": { "name": MOVE }, "spec": { "instance": GUEST }, "status": status,
        });
        cell.put(MOVE, lost).await;
        let answer = cell.delete(GUEST, OPERATOR).await;
        assert_eq!(answer.is_err(), holds, "{status}: {answer:?}");
    }
}

/// Its source may still have to say that the old disk is gone.
#[tokio::test]
async fn a_record_keeps_its_nodes() {
    let cell = Cell::new().await;
    let record = moved(MigrationMode::Reboot, true, false);
    cell.put(MOVE, json!(record)).await;
    cell.delete(GUEST, OPERATOR).await.unwrap();
    for node in ["nodes/a", "nodes/b"] {
        let why = cell.delete(node, OPERATOR).await.unwrap_err();
        assert!(why.contains(MOVE), "{why}");
    }
}

/// Who has deleted the guest is written down beside the record of its move.
#[tokio::test]
async fn the_trail_of_both_stays() {
    let cell = Cell::new().await;
    let record = moved(MigrationMode::Live, true, false);
    cell.put(MOVE, json!(record)).await;
    cell.delete(GUEST, ADA).await.unwrap();
    let audit = cell.store.list("/cell-1/audit/").await.unwrap();
    let said = |entry: &velstra_cloud_store::Entry| {
        let text = String::from_utf8(entry.value.clone()).unwrap();
        text.contains(GUEST) && text.contains(ADA) && text.contains("delete")
    };
    assert!(audit.iter().any(said), "{} lines", audit.len());
    assert!(cell.stored(MOVE).await.is_some());
}
