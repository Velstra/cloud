//! The API in front of a store, and an agent that has no other way to the cell.

use std::sync::Arc;

use serde_json::json;
use velstra_cloud_api::{
    Api, Identity, StaticTokenVerifier, TokenVerifier,
    sessions::{IdentityStore, StoreTokenVerifier},
};
use velstra_cloud_nodeagent::{Agent, AgentConfig, FakeDatapath, FakeVmm, api_cell::ApiCell};
use velstra_cloud_store::{MemoryStore, Store};

use super::{CELL, REGION};

/// The client of this node, with a token of its own, over HTTP.
pub async fn client(store: &Arc<dyn Store>, node: &str, has_copies: bool) -> ApiCell {
    let operator: Arc<dyn TokenVerifier> = Arc::new(StaticTokenVerifier::single("optok"));
    let identity = IdentityStore::new(store.clone(), REGION, CELL);
    let verifier = Arc::new(StoreTokenVerifier::new(identity).with_fallback(operator));
    let api =
        Api::new(store.clone(), REGION, CELL, verifier).with_cell_admins(vec!["ops".to_string()]);
    if has_copies {
        api.serve_agents();
    }
    let name = format!("nodes/{node}").parse().unwrap();
    let issued = api
        .issue_credential(&name, &json!({}), &Identity::new("ops"))
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, velstra_cloud_api::server(api)).await });
    ApiCell::for_node(&base, issued["nodeToken"].as_str().unwrap(), node).unwrap()
}

pub fn agent(client: ApiCell, node: &str, vmm: &FakeVmm, datapath: &FakeDatapath) -> Agent {
    let client = Arc::new(client);
    Agent::reading(
        Arc::new(MemoryStore::new()),
        AgentConfig::new(node, REGION, CELL),
        Arc::new(vmm.clone()),
        Arc::new(datapath.clone()),
        client.clone(),
    )
    .with_status_sink(client)
}
