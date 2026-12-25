//! What goes with a deleted account: its ways in, and its roles.

use serde_json::{Value, json};
use velstra_cloud_model::{
    authz::Binding,
    meta::ResourceName,
    place::CellName,
    unread::{Told, Unread},
};

use super::{Api, half_done};
use crate::{
    collection::Patch,
    error::{ApiError, ApiResult, Code},
};

/// How often one project is read again because somebody changed it in between.
const OVERTAKEN: usize = 5;

/// These bindings without `subject`, or `None` when none of them names it.
///
/// A binding nobody is left in means nothing, and goes.
fn without(bindings: &Value, subject: &str) -> Option<Vec<Value>> {
    let bindings = bindings.as_array()?;
    let mut is_named = false;
    let left = bindings.iter().filter_map(|binding| {
        let members = binding.get("members").and_then(Value::as_array);
        let members = members.map(Vec::as_slice).unwrap_or_default();
        let others: Vec<&Value> = members
            .iter()
            .filter(|m| m.as_str() != Some(subject))
            .collect();
        if others.len() == members.len() {
            return Some(binding.clone());
        }
        is_named = true;
        if others.is_empty() {
            return None;
        }
        let mut next = binding.clone();
        next["members"] = json!(others);
        Some(next)
    });
    let left = left.collect();
    is_named.then_some(left)
}

/// Whether a project or a folder nobody can read may still name it.
fn may_bind(unread: &Unread, subject: &str) -> bool {
    match unread.part::<Vec<Binding>>("spec/bindings") {
        Told::Is(bindings) => bindings
            .iter()
            .any(|binding| binding.members.iter().any(|m| m == subject)),
        Told::Nothing => false,
        Told::Unknown => true,
    }
}

impl Api {
    /// Take away everything that lets somebody in as `subject`, or lets them do
    /// something once they are in. Called when the account is deleted.
    ///
    /// Each part is tried, whatever becomes of the others, and what may be left is
    /// an error.
    pub(super) async fn offboard(&self, user: &CellName) -> ApiResult<()> {
        let subject = user.id();
        let roles = self.unbind_everywhere(subject).await;
        let ways_in = self.inner.identity.forget(user).await;
        let left = |error| half_done::account_left(error, user);
        ways_in.map_err(left)?;
        let unread = roles.map_err(left)?;
        match unread.is_empty() {
            true => Ok(()),
            false => Err(half_done::account_named(&unread, user)),
        }
    }

    /// Take a deleted account out of every project's and folder's bindings.
    ///
    /// A binding names its members by their id, and an id can be given again. The
    /// answer is those that may still name it and cannot be read.
    async fn unbind_everywhere(&self, subject: &str) -> ApiResult<Vec<String>> {
        let mut left = None;
        let mut unreadable = Vec::new();
        for kind in ["projects", "folders"] {
            let found = self.every_readable::<Value, Value>(kind).await;
            let (objects, unread) = match found {
                Ok(found) => found,
                Err(error) => {
                    left = Some(error);
                    continue;
                }
            };
            for object in &objects {
                if without(&object.spec["bindings"], subject).is_none() {
                    continue;
                }
                let name = &object.meta.name;
                if let Err(error) = self.unbind(name, subject).await {
                    tracing::error!(%name, subject, %error, "could not unbind a deleted account");
                    left = Some(error);
                }
            }
            let may_name_it = unread.into_iter().filter(|u| may_bind(u, subject));
            unreadable.extend(may_name_it.map(|u| u.name));
        }
        left.map_or(Ok(unreadable), Err)
    }

    async fn unbind(&self, name: &ResourceName, subject: &str) -> ApiResult<()> {
        let collection = self.collection(name.collection())?;
        for _ in 0..OVERTAKEN {
            let object = match self.typed::<Value, Value>(name).await {
                Err(error) if error.code == Code::NotFound => return Ok(()),
                object => object?,
            };
            let Some(bindings) = without(&object.spec["bindings"], subject) else {
                return Ok(());
            };
            let patch = Patch {
                spec: Some(json!({ "bindings": bindings })),
                labels: None,
                status: None,
            };
            match collection
                .patch(&name.to_string(), &patch, Some(object.meta.revision))
                .await
            {
                Ok(_) => {
                    tracing::info!(%name, subject, "unbound a deleted account");
                    return Ok(());
                }
                Err(error) if error.code == Code::Aborted => {}
                Err(error) => return Err(error),
            }
        }
        Err(ApiError::internal(format!("{name} is being changed")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_binding_loses_one_member_and_the_others_stay() {
        let bindings = json!([
            { "role": "Viewer", "members": ["ada", "bob"] },
            { "role": "Admin", "members": ["ada"] },
            { "role": "Editor", "members": ["bob"] },
        ]);
        let left = json!([
            { "role": "Viewer", "members": ["bob"] },
            { "role": "Editor", "members": ["bob"] },
        ]);
        assert_eq!(without(&bindings, "ada").map(Value::from), Some(left));
        assert_eq!(without(&bindings, "ad"), None);
        assert_eq!(without(&Value::Null, "ada"), None);
    }
}
