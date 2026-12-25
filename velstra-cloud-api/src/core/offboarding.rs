//! What goes with a deleted account or project, before anybody gets its name.
//!
//! An account takes its ways in and its roles along, and a project the images that
//! were shared with it. The delete does that, and may be cut off in the middle. So the
//! name is written down first, and a create that finds it there finishes the work or
//! is refused. A name that is granted something before anybody has it is not touched.

use serde_json::{Value, json};
use velstra_cloud_model::{
    authz::Binding,
    meta::ResourceName,
    place::CellName,
    unread::{Told, Unread},
};
use velstra_cloud_store::{Expect, key_for};

use super::{Api, half_done};
use crate::{
    collection::Patch,
    error::{ApiError, ApiResult, Code},
};

/// Where the names of deleted accounts and projects are until everything they were
/// given is taken away.
pub(crate) const KEPT_NAMES: &str = "kept-names";

/// How often one object is read again because somebody changed it in between.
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

/// These projects without `project`, or `None` when it is not among them.
fn shared_without(shared_with: &Value, project: &ResourceName) -> Option<Vec<Value>> {
    let shared_with = shared_with.as_array()?;
    let is_it = |entry: &&Value| {
        let entry = entry.as_str().unwrap_or_default();
        entry.strip_prefix("projects/").unwrap_or(entry) == project.id()
    };
    let left = shared_with.iter().filter(|entry| !is_it(entry));
    let left: Vec<Value> = left.cloned().collect();
    (left.len() < shared_with.len()).then_some(left)
}

/// Whether an image nobody can read may still be shared with it.
fn may_be_shared(unread: &Unread, project: &ResourceName) -> bool {
    match unread.part::<Value>("spec/shared_with") {
        Told::Is(shared_with) => shared_without(&shared_with, project).is_some(),
        Told::Nothing => false,
        Told::Unknown => true,
    }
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
                let name = &object.meta.name;
                let without = |spec: &Value| {
                    without(&spec["bindings"], subject).map(|left| json!({ "bindings": left }))
                };
                if let Err(error) = self.take_out(name, &object.spec, without).await {
                    tracing::error!(%name, subject, %error, "could not unbind a deleted account");
                    left = Some(error);
                }
            }
            let may_name_it = unread.into_iter().filter(|u| may_bind(u, subject));
            unreadable.extend(may_name_it.map(|u| u.name));
        }
        left.map_or(Ok(unreadable), Err)
    }

    /// Share no image with this project any more.
    pub(super) async fn unshare_everywhere(&self, project: &ResourceName) -> ApiResult<()> {
        let (images, unread) = self.every_readable::<Value, Value>("images").await?;
        for image in &images {
            let without = |spec: &Value| {
                let left = shared_without(&spec["shared_with"], project)?;
                Some(json!({ "shared_with": left }))
            };
            self.take_out(&image.meta.name, &image.spec, without)
                .await?;
        }
        let left = unread.into_iter().filter(|u| may_be_shared(u, project));
        let left: Vec<String> = left.map(|u| u.name).collect();
        match left.is_empty() {
            true => Ok(()),
            false => Err(half_done::still_shared(&left, project)),
        }
    }

    /// Change an object by what `without` makes of its spec, unless that is nothing.
    async fn take_out(
        &self,
        name: &ResourceName,
        read: &Value,
        without: impl Fn(&Value) -> Option<Value>,
    ) -> ApiResult<()> {
        if without(read).is_none() {
            return Ok(());
        }
        let collection = self.collection(name.collection())?;
        for _ in 0..OVERTAKEN {
            let object = match self.typed::<Value, Value>(name).await {
                Err(error) if error.code == Code::NotFound => return Ok(()),
                object => object?,
            };
            let Some(spec) = without(&object.spec) else {
                return Ok(());
            };
            let patch = Patch {
                spec: Some(spec),
                labels: None,
                status: None,
            };
            match collection
                .patch(&name.to_string(), &patch, Some(object.meta.revision))
                .await
            {
                Ok(_) => {
                    tracing::info!(%name, "took a deleted name out");
                    return Ok(());
                }
                Err(error) if error.code == Code::Aborted => {}
                Err(error) => return Err(error),
            }
        }
        Err(ApiError::internal(format!("{name} is being changed")))
    }

    fn kept_at(&self, name: &ResourceName) -> String {
        key_for(&self.inner.placement.cell, KEPT_NAMES, &name.to_string())
    }

    /// Before the delete, so that it holds however the delete ends. While the object is
    /// there it says nothing.
    pub(super) async fn keep_the_name(&self, name: &ResourceName) -> ApiResult<()> {
        if !matches!(name.collection(), "users" | "projects") || name.parent().is_some() {
            return Ok(());
        }
        let kept = self.kept_at(name);
        let put = self.inner.store.put(&kept, b"{}".to_vec(), Expect::Any);
        put.await.map(|_| ()).map_err(ApiError::from)
    }

    /// Everything is taken away. If this fails, the next create does it once more.
    pub(super) async fn release_the_name(&self, name: &ResourceName) {
        let kept = self.kept_at(name);
        if let Err(error) = self.inner.store.delete(&kept, Expect::Any).await {
            tracing::warn!(%name, %error, "the name stays kept");
        }
    }

    /// Before a create: do what a delete under this name has left, if there is any.
    pub(super) async fn finish_with_the_name(&self, name: &ResourceName) -> ApiResult<()> {
        if !matches!(name.collection(), "users" | "projects") || name.parent().is_some() {
            return Ok(());
        }
        let kept = self.inner.store.get(&self.kept_at(name)).await?;
        // One that is there has what it has, and the create is refused anyway.
        let collection = self.collection(name.collection())?;
        if kept.is_none() || collection.get(&name.to_string()).await?.is_some() {
            return Ok(());
        }
        let done = match CellName::of("users", name) {
            Some(user) => self.offboard(&user).await,
            None => self.unshare_everywhere(name).await,
        };
        done.map_err(|error| half_done::name_is_kept(error, name))?;
        self.release_the_name(name).await;
        Ok(())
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
