//! Which monitors a Ceph cluster may be given.

use serde_json::Value;
use velstra_cloud_model::{
    ceph::{CephCluster, observe},
    meta::ResourceName,
};

use super::Api;
use crate::error::{ApiError, ApiResult};

impl Api {
    /// One of the monitors that run stays in the list.
    ///
    /// Only a node with a monitor can add another, and a node that is not in the
    /// list is not told how the others are. So with a list of new ones nobody
    /// would add them. One that has not reported for a while is not waited for, and
    /// before there is a monitor any list will do.
    pub(super) async fn refuse_only_new_monitors(
        &self,
        name: &ResourceName,
        spec: &Value,
    ) -> ApiResult<()> {
        let Some(wanted) = spec.get("monitors").and_then(Value::as_array) else {
            return Ok(());
        };
        let stored: CephCluster = self.typed(name).await?;
        let nodes = self.typed_list("", "nodes").await?;
        let runs: Vec<String> = observe(&nodes)
            .nodes
            .into_iter()
            .filter(|node| node.monitor && node.alive)
            .map(|node| node.node)
            .collect();
        let stays = |node: &String| wanted.iter().any(|w| w.as_str() == Some(node));
        // One that was never in the list is none of the cluster's by its word alone.
        let leaving: Vec<&str> = runs
            .iter()
            .filter(|node| stored.spec.monitors.contains(node))
            .map(String::as_str)
            .collect();
        if leaving.is_empty() || runs.iter().any(stays) {
            return Ok(());
        }
        Err(ApiError::invalid(format!(
            "a node with a running monitor has to add the new ones, and none of those that have \
             one ({}) would be left. Add the new monitors first, and take the old ones out when \
             the new ones run",
            leaving.join(", ")
        ))
        .at("spec.monitors"))
    }
}
