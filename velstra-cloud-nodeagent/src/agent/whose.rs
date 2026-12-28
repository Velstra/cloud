//! Asked by name before something is done that only one node may do.
//!
//! A pass works from lists, and a list may be some seconds old. For most of what a pass
//! does that costs another pass. A guest that is started may be another node's by now,
//! so it is read itself first. Once it says that this node holds it, only this node lets
//! go of it, or a fencing.

use velstra_cloud_model::resources::Instance;

use super::Agent;

impl Agent {
    /// Whether this node still holds a guest it is about to start.
    pub(super) async fn still_holds(&self, instance: &Instance) -> Result<(), String> {
        let name = instance.meta.name.to_string();
        let now = self.cell.instance(&name).await.map_err(|e| {
            format!("{name} is not started: could not ask whether this node still holds it: {e}")
        })?;
        let is_held = now.is_some_and(|now| {
            now.status.node.as_deref() == Some(&self.config.node) && !self.was_fenced_from(&now)
        });
        if is_held {
            return Ok(());
        }
        tracing::warn!(instance = %name,
            "not started: it is in this node's list, and the cell says that this node does not \
             hold it any more");
        Err(format!(
            "{name} is not started: this node does not hold it any more"
        ))
    }
}
