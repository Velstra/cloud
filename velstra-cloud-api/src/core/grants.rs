//! A role or an image is given to a name, and is meant for whoever has it.
//!
//! The delete of an account or a project takes away what its name was given. A change
//! that was judged before that and is stored after it would be left for the next one of
//! that name. So such a change takes its turn with the deletes, and one whose account
//! or project went in the meantime is refused. A name that nobody has can be given
//! something: that waits for the first one who gets it.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

use serde_json::Value;
use velstra_cloud_model::meta::ResourceName;
use velstra_cloud_store::{Admission, key_for};

use super::Api;
use crate::error::{ApiError, ApiResult, Code};

/// Whom a request named when it was judged first: the `meta.uid` behind each name, or
/// `None` for a name that nobody had.
#[derive(Default)]
pub(super) struct Meant(Mutex<BTreeMap<String, Option<String>>>);

impl Meant {
    /// Whether `now` is whom this name meant all along.
    fn is(&self, name: &ResourceName, now: &Option<String>) -> bool {
        let mut meant = self.0.lock().expect("never poisoned");
        meant.entry(name.to_string()).or_insert_with(|| now.clone()) == now
    }
}

/// The accounts and projects that a spec gives something, and in which field.
fn given_to(spec: &Value) -> BTreeSet<(ResourceName, &'static str)> {
    let texts = |value: &Value| -> Vec<String> {
        let texts = value.as_array().into_iter().flatten();
        texts
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    };
    let named = |kind: &str, id: &str, field: &'static str| {
        let name = ResourceName::parse(&format!("{kind}/{id}")).ok()?;
        Some((name, field))
    };
    let bindings = spec["bindings"].as_array().into_iter().flatten();
    let members = bindings.flat_map(|binding| texts(&binding["members"]));
    let users = members.filter_map(|id| named("users", &id, "spec.bindings"));
    let shared = texts(&spec["shared_with"]).into_iter();
    let projects = shared.filter_map(|entry| {
        let id = entry.strip_prefix("projects/").unwrap_or(&entry);
        named("projects", id, "spec.sharedWith")
    });
    users.chain(projects).collect()
}

impl Api {
    /// What a change that gives a name something has to commit against. `None` when it
    /// gives nothing.
    ///
    /// Every name in the list counts, also one that was in it before: the list is stored
    /// as a whole, and may be stored when the delete has been through this object.
    pub(super) async fn whom_it_lets_in(
        &self,
        spec: &Value,
        meant: &Meant,
    ) -> ApiResult<Option<Admission>> {
        let given = given_to(spec);
        if given.is_empty() {
            return Ok(None);
        }
        // Before anything it decides by is read.
        let turn = self.turn_of_the_names().await?;
        for (name, field) in given {
            let now = self.who_has(&name).await?;
            if !meant.is(&name, &now) {
                return Err(went(&name).at(field));
            }
            if now.is_none() && self.is_kept(&name).await? {
                return Err(is_going(&name).at(field));
            }
        }
        Ok(Some(turn))
    }

    /// Which account or project has this name. One that nobody can read has it too.
    async fn who_has(&self, name: &ResourceName) -> ApiResult<Option<String>> {
        let cell = &self.inner.placement.cell;
        let key = key_for(cell, name.collection(), &name.to_string());
        let stored = self.inner.store.get(&key).await?;
        Ok(stored.map(|entry| {
            let object: Value = serde_json::from_slice(&entry.value).unwrap_or_default();
            object["meta"]["uid"].as_str().unwrap_or_default().into()
        }))
    }
}

fn went(name: &ResourceName) -> ApiError {
    ApiError::new(
        Code::FailedPrecondition,
        format!(
            "{name} was deleted while this was carried out. Nothing was changed. Send it again \
             if the name is still meant, whoever gets it."
        ),
    )
}

fn is_going(name: &ResourceName) -> ApiError {
    ApiError::new(
        Code::FailedPrecondition,
        format!(
            "{name} was deleted, and what its name was given is not all taken away yet. Until \
             it is, nothing can name it. Nothing was changed. Leave the name out, or send this \
             again later."
        ),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn what_a_spec_gives_and_to_whom() {
        let spec = json!({
            "bindings": [
                { "role": "viewer", "members": ["ada", "bob@example.com", "a/b"] },
                { "role": "editor", "members": ["ada"] },
                { "role": "editor" },
            ],
            "shared_with": ["p1", "projects/p2", "*", 7],
        });
        let given: Vec<String> = given_to(&spec)
            .iter()
            .map(|(name, field)| format!("{name} {field}"))
            .collect();
        assert_eq!(
            given,
            [
                "projects/p1 spec.sharedWith",
                "projects/p2 spec.sharedWith",
                "users/ada spec.bindings"
            ]
        );
        assert!(given_to(&json!({ "quota": 7 })).is_empty());
    }
}
