//! An agent's token is good for one node or one pool, whatever else has its name.

use std::sync::Arc;

use serde_json::{Value, json};
use velstra_cloud_api::{Api, Code, Identity, StaticTokenVerifier};
use velstra_cloud_model::{meta::ResourceName, place::CellName};
use velstra_cloud_store::{Expect, MemoryStore, Store};

fn ops() -> Identity {
    Identity::new("ops")
}

fn cell() -> (Arc<MemoryStore>, Api) {
    let store = Arc::new(MemoryStore::new());
    let verifier = Arc::new(StaticTokenVerifier::single("t"));
    let api =
        Api::new(store.clone(), "eu", "cell-1", verifier).with_cell_admins(vec!["ops".into()]);
    (store, api)
}

fn one(kind: &str) -> CellName {
    let name = ResourceName::parse(&format!("{kind}/one")).unwrap();
    CellName::of(kind, &name).unwrap()
}

/// Make a node or a pool called `one`, and get its agent's token.
async fn register(api: &Api, kind: &str) -> String {
    let body = json!({ "id": "one", "spec": {} });
    let made = api.create("", kind, &body, &ops()).await.unwrap();
    made.node_token.or(made.pool_token).unwrap()
}

async fn held(api: &Api, agent: &CellName) -> usize {
    let held = api.identity().agent_credentials_for(agent).await;
    held.unwrap().len()
}

#[tokio::test]
async fn a_node_and_a_pool_of_one_name_are_two_agents() {
    let (_, api) = cell();
    let mut agents = Vec::new();
    for kind in ["nodes", "pools"] {
        let token = register(&api, kind).await;
        agents.push(api.identity().identify_node(&token).await.unwrap());
    }
    assert_eq!(agents[0].subject, "node:one");
    assert_eq!(agents[1].subject, "pool:one");
    for (own, others, agent) in [
        ("nodes/one", "pools/one", &agents[0]),
        ("pools/one", "nodes/one", &agents[1]),
    ] {
        let report = async |name: &str| {
            let name = name.parse().unwrap();
            // What is there already: only who says it is asked about here.
            let status = json!({ "status": api.get(&name, &ops()).await.unwrap()["status"] });
            api.report_status(&name, &status, None, agent).await
        };
        report(own).await.unwrap();
        let refused = report(others).await.unwrap_err();
        assert_eq!(refused.code, Code::PermissionDenied, "{others}");
    }
}

#[tokio::test]
async fn the_credentials_of_the_one_are_not_the_others() {
    let (_, api) = cell();
    let (node, pool) = (one("nodes"), one("pools"));
    register(&api, "nodes").await;
    register(&api, "pools").await;
    assert_eq!((held(&api, &node).await, held(&api, &pool).await), (1, 1));

    let of_the_pool = api.identity().agent_credentials_for(&pool).await.unwrap();
    let id = of_the_pool[0].meta.name.id();
    let refused = api.identity().revoke_agent_credential(&node, id).await;
    assert_eq!(refused.unwrap_err().code, Code::NotFound);

    api.delete(pool.name(), None, &ops()).await.unwrap();
    assert_eq!((held(&api, &node).await, held(&api, &pool).await), (1, 0));
}

/// A name can be given again, and the token of the one before is not good for the
/// next. One stored without saying whose it is counts if it is not older.
#[tokio::test]
async fn a_token_is_good_for_the_machine_it_was_made_for() {
    for kind in ["nodes", "pools"] {
        let (store, api) = cell();
        let is_good = async |token: &str| api.identity().identify_node(token).await.is_ok();
        let old = register(&api, kind).await;
        assert!(is_good(&old).await);
        let rows = store.list("/cell-1/node-credentials/").await.unwrap();
        let [row] = rows.try_into().unwrap();
        api.delete(one(kind).name(), None, &ops()).await.unwrap();

        // As if the delete had not come to it.
        let keep = async |spec: Value| {
            let mut document: Value = serde_json::from_slice(&row.value).unwrap();
            document["spec"] = spec;
            let bytes = document.to_string().into_bytes();
            store.put(&row.key, bytes, Expect::Any).await.unwrap();
        };
        let document: Value = serde_json::from_slice(&row.value).unwrap();
        let spec = document["spec"].clone();
        keep(spec.clone()).await;
        assert!(!is_good(&old).await, "{kind}: of a machine that is gone");
        let new = register(&api, kind).await;
        assert!(is_good(&new).await);
        assert!(!is_good(&old).await, "{kind}: of the one before");

        let mut unsaid = spec;
        unsaid.as_object_mut().unwrap().remove("agent_uid").unwrap();
        unsaid["issued_at"] = json!(1);
        keep(unsaid.clone()).await;
        assert!(!is_good(&old).await, "{kind}: older than the machine");
        let machine = api.get(&one(kind).name().clone(), &ops()).await.unwrap();
        let recorded = machine["meta"]["created_at"].as_u64().unwrap();
        for (earlier, is_its) in [(10_000, true), (10_001, false)] {
            unsaid["issued_at"] = json!(recorded - earlier);
            keep(unsaid.clone()).await;
            let good = is_good(&old).await;
            assert_eq!(good, is_its, "{kind}: {earlier} ms before the machine");
        }
        unsaid["issued_at"] = json!(u64::MAX);
        keep(unsaid).await;
        assert!(is_good(&old).await, "{kind}: stored before this was");
    }
}

/// Without the word of its pool a target counts as not writable, and no copy is
/// made.
#[tokio::test]
async fn a_backup_target_is_reported_on_by_the_pool_it_names() {
    let (_, api) = cell();
    let mut agents = Vec::new();
    for kind in ["nodes", "pools"] {
        let token = register(&api, kind).await;
        agents.push(api.identity().identify_node(&token).await.unwrap());
    }
    let spec = json!({ "path": "/srv/copies", "agent": "one" });
    let body = json!({ "id": "nas", "spec": spec });
    api.create("", "backup-targets", &body, &ops())
        .await
        .unwrap();
    let nas = "backup-targets/nas".parse().unwrap();
    let mut status = api.get(&nas, &ops()).await.unwrap()["status"].clone();
    status["agent"] = json!("one");
    status["writable"] = json!(true);
    let report = json!({ "status": status });
    let refused = api.report_status(&nas, &report, None, &agents[0]).await;
    assert_eq!(refused.unwrap_err().code, Code::PermissionDenied);
    api.report_status(&nas, &report, None, &agents[1])
        .await
        .unwrap();
}
