//! An agent that is told its share of the cell does what one does that reads all
//! of it.
//!
//! The same scene twice, over HTTP from the real API with the node's own token and
//! straight from the store: a guest with rules, behind a balancer, with a public
//! address, and beside it a node and a project that are none of its business.

mod common;

use std::{sync::Arc, time::Duration};

use common::{scene::*, *};
use serde_json::json;
use velstra_cloud_api::{
    Api, Identity, StaticTokenVerifier, TokenVerifier,
    sessions::{IdentityStore, StoreTokenVerifier},
};
use velstra_cloud_nodeagent::{Agent, AgentConfig, api_cell::ApiCell, cell::CellReader};
use velstra_cloud_store::MemoryStore;

const ELSEWHERE: &str = "node-b";

/// The API in front of this cell, and the client of this node.
async fn client(cell: &Cell, has_copies: bool) -> ApiCell {
    let operator: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("optok"));
    let identity = IdentityStore::new(cell.store.clone(), REGION, CELL);
    let verifier = Arc::new(StoreTokenVerifier::new(identity).with_fallback(operator));
    let api = Api::new(cell.store.clone(), REGION, CELL, verifier)
        .with_cell_admins(vec!["ops".to_string()]);
    if has_copies {
        api.serve_agents();
    }
    let node = format!("nodes/{NODE}").parse().unwrap();
    let issued = api
        .issue_credential(&node, &json!({}), &Identity::new("ops"))
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, velstra_cloud_api::server(api)).await });
    ApiCell::for_node(&base, issued["nodeToken"].as_str().unwrap(), NODE).unwrap()
}

/// An agent that has no other way to the cell than this client.
fn agent_of(cell: &Cell, client: ApiCell) -> Agent {
    let client = Arc::new(client);
    Agent::reading(
        Arc::new(MemoryStore::new()),
        AgentConfig::new(NODE, REGION, CELL),
        Arc::new(cell.vmm.clone()),
        Arc::new(cell.datapath.clone()),
        client.clone(),
    )
    .with_status_sink(client)
}

/// The scene, with another node and what it has.
async fn cell_with_others() -> Cell {
    let cell = Cell::new().await;
    create_node(&cell.store, ELSEWHERE).await;
    let (guest, port) = ("projects/p2/instances/else", "projects/p2/ports/else");
    let group = "projects/p2/security-groups/else";
    create_security_group(&cell.store, group, vec![]).await;
    create_port_in_groups(&cell.store, port, "10.0.0.9/24", ELSEWHERE, &[group]).await;
    create_instance(
        &cell.store,
        guest,
        Some(ELSEWHERE),
        Some(ELSEWHERE),
        &[port],
    )
    .await;
    cell
}

#[tokio::test]
async fn a_node_that_is_told_its_share_does_what_one_does_that_reads_everything() {
    let mut did = Vec::new();
    for (name, over_the_api) in [
        ("direct", None),
        ("told", Some(false)),
        ("copies", Some(true)),
    ] {
        let cell = cell_with_others().await;
        let machine = Machine::new(&format!("share-{name}"));
        let agent = match over_the_api {
            None => cell.agent(),
            Some(has_copies) => agent_of(&cell, client(&cell, has_copies).await),
        };
        let agent = agent.with_first_hop(machine.first_hop());
        agent.resync().await;
        cell.add_second_guest().await;
        // The copy in memory is an event behind.
        tokio::time::sleep(Duration::from_millis(300)).await;
        machine.done();
        for _ in 0..3 {
            agent.resync().await;
        }
        assert!(
            cell.vmm.is_running(GUEST) && cell.vmm.is_running(OTHER),
            "{name}"
        );
        let node = read_node(&cell.store, NODE).await;
        assert!(node.status.last_heartbeat.0 > 0, "{name} did not report");
        did.push((name, cell.seen(&agent), machine.done()));
    }
    let (_, seen, done) = &did[0];
    assert!(done.contains("443") && done.contains("203.0.113.7"));
    for (name, also_seen, also_done) in &did[1..] {
        assert_eq!(also_seen, seen, "{name}");
        let lines = |text: &str| -> Vec<String> { text.lines().map(String::from).collect() };
        let (also_done, done) = (lines(also_done), lines(done));
        for (n, line) in done.iter().enumerate() {
            assert_eq!(also_done.get(n), Some(line), "{name}, line {n}");
        }
        assert_eq!(also_done.len(), done.len(), "{name}");
    }
}

/// The guest is another node's by now, and this one was not there when it left.
#[tokio::test]
async fn a_guest_that_went_elsewhere_is_told_from_one_that_is_gone() {
    let cell = cell_with_others().await;
    let client = client(&cell, false).await;
    let theirs = client.instance("projects/p2/instances/else").await.unwrap();
    let theirs = theirs.expect("it is there");
    assert_eq!(theirs.status.node.as_deref(), Some(ELSEWHERE));
    assert!(theirs.spec.ports.is_empty() && theirs.spec.user_data.is_none());
    let port = client.port("projects/p2/ports/else").await.unwrap();
    assert_eq!(port.expect("it is there").spec.address, None);
    let gone = client.instance("projects/p2/instances/gone").await.unwrap();
    assert!(gone.is_none());
}
