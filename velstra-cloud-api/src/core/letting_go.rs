//! The forced delete of a guest or a port whose node never lets go of it: see
//! [`velstra_cloud_model::letting_go`].

use serde_json::{Value, json};
use velstra_cloud_model::{
    audit::AuditKind,
    ha::NodeView,
    letting_go::may_be_forced,
    meta::{Condition, ResourceName, Revision},
    resources::{NODE_RELEASE_FINALIZER, Node},
};

use super::{Api, Identity};
use crate::{
    collection::Deleted,
    error::{ApiError, ApiResult, Code},
};

/// What a node lets go of by deleting or taking down something of its own. A volume that
/// is open somewhere is not among them: nothing but the node, or its being off, ends that.
const KINDS: [&str; 2] = ["instances", "ports"];

/// The nodes an object names: the one that has it first, and the one it is meant for if that
/// is another. Something of a guest can be on both, as while it is moved.
fn nodes_of(stored: &Value) -> Vec<String> {
    let on = |half: &str| stored[half]["node"].as_str().unwrap_or_default();
    let mut nodes: Vec<String> = Vec::new();
    for node in [on("status"), on("spec")] {
        let node = node.trim_start_matches("nodes/");
        if !node.is_empty() && !nodes.iter().any(|other| other == node) {
            nodes.push(node.to_string());
        }
    }
    nodes
}

impl Api {
    /// Whether the record of `name`, which can be read, may go without its node, and at
    /// which revision that was so.
    pub(super) async fn may_go_without_its_node(&self, name: &ResourceName) -> ApiResult<Revision> {
        let refused = |why: String| Err(ApiError::new(Code::FailedPrecondition, why));
        let kind = self.collection(name.collection())?;
        let Some(stored) = kind.get(&name.to_string()).await? else {
            return Err(ApiError::not_found(name));
        };
        let finalizers = stored["meta"]["finalizers"].as_array();
        let is_held = finalizers.is_some_and(|all| all.iter().any(|f| f == NODE_RELEASE_FINALIZER));
        if !KINDS.contains(&name.collection()) || !is_held {
            return refused(format!(
                "{name} can be read, and no node has to let go of it, so its delete is not one \
                 to force"
            ));
        }
        if stored["meta"]["deleted_at"].is_null() {
            return refused(format!(
                "{name} is not being deleted. Delete it without force first, so that its node \
                 can take it away"
            ));
        }
        // The one that has it, before the one it was to go to.
        if let Some(node) = nodes_of(&stored).first() {
            let conditions = stored["status"]["conditions"].clone();
            let conditions: Vec<Condition> = serde_json::from_value(conditions)
                .map_err(|e| ApiError::internal(format!("the conditions of {name}: {e}")))?;
            let view = self.view_of(node).await?;
            if let Err(why) = may_be_forced(&conditions, node, view.as_ref()) {
                return refused(why);
            }
        }
        let meta =
            serde_json::from_value::<velstra_cloud_model::meta::Meta>(stored["meta"].clone())
                .map_err(|e| ApiError::internal(format!("the metadata of {name}: {e}")))?;
        Ok(meta.revision)
    }

    /// A node that cannot be read is an error, and never one that is not there.
    async fn view_of(&self, node: &str) -> ApiResult<Option<NodeView>> {
        let stored = self
            .collection("nodes")?
            .get(&format!("nodes/{node}"))
            .await?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        let node: Node = serde_json::from_value(stored)
            .map_err(|e| ApiError::internal(format!("nodes/{node}: {e}")))?;
        Ok(Some(NodeView::of(&node)))
    }

    /// Delete it at the revision that was judged, without its node.
    pub(super) async fn delete_without_its_node(
        &self,
        name: &ResourceName,
        judged: Revision,
        who: &Identity,
    ) -> ApiResult<Deleted> {
        let kind = self.collection(name.collection())?;
        let object = name.to_string();
        let let_go = kind.let_go(&object, NODE_RELEASE_FINALIZER, judged).await;
        // From here on nothing keeps the record, whatever becomes of the rest. So it is
        // written down now, and also when nobody saw whether that write was made.
        let said = match &let_go {
            Ok(_) => {
                "deleted it by force: its machine had not let go of it, and something of it may \
                 be left there"
            }
            Err(e) if e.may_be_done => {
                "asked to delete it by force although its machine had not let go of it, and the \
                 state service did not answer: it may be gone, and something of it may be left \
                 on the machine"
            }
            Err(_) => "",
        };
        if !said.is_empty() {
            tracing::warn!(%object, by = %who.subject, "{said}");
            self.record(AuditKind::Changed, who, "force-delete", &object, said)
                .await;
        }
        let (mut resource, revision) = let_go?;
        let left_on = nodes_of(&resource);
        let gone = match kind.delete(&object, Some(revision)).await {
            Ok(deleted) => {
                resource = deleted.resource;
                deleted.gone
            }
            // Its controller has seen that nothing holds it any more, and was faster.
            Err(e) if e.code == Code::NotFound => true,
            // Somebody has written to it since. Its controller takes it away.
            Err(e) if e.code == Code::Aborted => false,
            Err(e) => return Err(e),
        };
        resource["may_be_left_on"] = json!(left_on);
        Ok(Deleted {
            operation: None,
            resource,
            gone,
        })
    }
}
