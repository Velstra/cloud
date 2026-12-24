//! A change that is stored while something that goes with it is not.
//!
//! The store can go away between two writes of one request. What was stored by
//! then is there, so "it was not carried out" would be wrong, and a client that
//! believes it makes a second one.

use serde_json::Value;
use velstra_cloud_model::{
    idempotency::{CLAIM_LIFETIME_MS, Replay},
    meta::ResourceName,
    place::CellName,
};
use velstra_cloud_store::{Expect, StoreError};

use super::{Api, Begun, Created, IDEMPOTENCY_HEADER, Identity};
use crate::error::{ApiError, ApiResult, Code};

/// The answer to a create whose object is stored, and the operation or the
/// credential of it not.
pub(super) fn made_without(error: ApiError, name: &ResourceName) -> ApiError {
    let left = match name.collection() {
        "nodes" | "pools" => format!(
            "it has no credential that anybody was given. Issue one with \
             POST /api/v1/{name}:issueCredential"
        ),
        _ => "it has no operation to follow. Read the object to see how far it is".to_string(),
    };
    ApiError::new(
        error.code,
        format!(
            "{name} exists now, but {} and {left}.",
            error.of_the_store()
        ),
    )
}

/// And to a change that is stored and could not be read back.
pub(super) fn changed_unread(error: ApiError, name: &ResourceName) -> ApiError {
    ApiError::new(
        error.code,
        format!(
            "{name} is changed, but it could not be read back, because {}. Read it again before \
             you send the change once more.",
            error.of_the_store()
        ),
    )
}

/// To the delete of a user of whom something may still be stored.
pub(super) fn account_left(error: ApiError, name: &CellName) -> ApiError {
    ApiError::new(
        error.code,
        format!(
            "The delete of {name} is carried out, but a password, sessions, tokens or roles \
             under that name may still be stored, because {}. Send the delete again. Nobody \
             gets the name before that is done.",
            error.of_the_store()
        ),
    )
}

/// And of one that something nobody can read may still name.
pub(super) fn account_named(unread: &[String], name: &CellName) -> ApiError {
    ApiError::new(
        Code::FailedPrecondition,
        format!(
            "The delete of {name} is carried out, but {} cannot be read and may still give that \
             name a role. Repair or delete it, and send this delete again. Nobody gets the \
             name before that is done.",
            unread.join(", ")
        ),
    )
}

/// To the create of an account or a project under a name of which something is left.
pub(super) fn name_is_kept(error: ApiError, name: &ResourceName) -> ApiError {
    ApiError::new(
        error.code,
        format!(
            "{name} cannot be made yet: another one had that name, and what it was given is not \
             taken away. {}",
            error.message
        ),
    )
}

/// The same, when nothing is left but the note that keeps the name.
pub(super) fn name_is_not_released(error: ApiError, name: &ResourceName) -> ApiError {
    ApiError::new(
        error.code,
        format!(
            "{name} cannot be made yet: another one had that name. What it was given is taken \
             away, and the name could not be released. {}",
            error.message
        ),
    )
}

/// To a create that found the name kept by one delete after the other.
pub(super) fn name_is_kept_again(name: &ResourceName) -> ApiError {
    ApiError::new(
        Code::Aborted,
        format!(
            "{name} cannot be made yet: it was deleted again each time that what was left of \
             the one before was taken away. Send this again."
        ),
    )
    .retry_after(1000)
}

/// To whoever asks for a project whose name an image may still be shared with.
pub(super) fn still_shared(unread: &[String], name: &ResourceName) -> ApiError {
    ApiError::new(
        Code::FailedPrecondition,
        format!(
            "{} cannot be read and may still be shared with {name}. Repair or delete it.",
            unread.join(", ")
        ),
    )
}

/// To the delete of a node or a pool whose credential may still be good.
pub(super) fn credential_left(error: ApiError, name: &ResourceName) -> ApiError {
    ApiError::new(
        error.code,
        format!(
            "The delete of {name} is carried out, but a credential of it may still be good, \
             because {}. See GET /api/v1/{name}/credentials, and delete there what is left.",
            error.of_the_store()
        ),
    )
}

/// The answer to a create whose key could not be claimed.
pub(super) fn unclaimed(error: StoreError) -> ApiError {
    let answer = match error {
        StoreError::Exists { .. } | StoreError::Conflict { .. } | StoreError::Missing { .. } => {
            ApiError::new(
                Code::Aborted,
                "a create with this idempotency key is still in flight; retry in a moment and \
                 you will be given its answer",
            )
        }
        // The claim may be stored, and then it holds the key until it is too old.
        StoreError::Unavailable { may_be_done, .. } if may_be_done => ApiError {
            message: format!(
                "The cloud state service stopped answering before the create began, and this \
                 attempt made nothing. Send it again with the same key. If the answer is that a \
                 create is still in flight, the key is free again after {} minutes.",
                CLAIM_LIFETIME_MS / 60_000
            ),
            ..ApiError::from(error)
        },
        _ => return error.into(),
    };
    answer.at(IDEMPOTENCY_HEADER)
}

/// The name a create without one gets, when nobody else can have it: then an
/// object of that name is this create's. An image is named after its bytes, and
/// that name may be taken.
pub(super) fn own_name(kind: &str, body: &Value, name: &ResourceName) -> String {
    let stated = body.get("meta").and_then(|m| m.get("name")).is_some();
    let id = body.get("id").and_then(Value::as_str).unwrap_or_default();
    if kind == "images" || stated || !id.is_empty() {
        return String::new();
    }
    name.to_string()
}

impl Begun {
    pub(super) fn named(name: &str) -> Self {
        Self {
            name: ResourceName::parse(name).ok(),
            ports: None,
        }
    }
}

impl Api {
    /// Whether `who` may still have what a cut-off create under this key made.
    ///
    /// Asked with the rights of now, like the create itself: the two are minutes
    /// or hours apart, and what the caller could do then is no answer.
    pub(super) async fn may_finish(
        &self,
        target: &str,
        parent: &str,
        kind: &str,
        who: &Identity,
    ) -> ApiResult<()> {
        let home = self.may_create(parent, kind, who).await?;
        let Some(object) = self.made_by(target).await? else {
            return Ok(());
        };
        self.authorize_references(who, kind, &object["spec"], home.as_deref())
            .await
    }

    /// The answer to a create that an earlier attempt with the same key made and
    /// never got to answer. `None` when it made nothing.
    pub(super) async fn finish(
        &self,
        claim: &Replay,
        who: &Identity,
    ) -> ApiResult<Option<Created>> {
        let Some(object) = self.made_by(&claim.target).await? else {
            return Ok(None);
        };
        let name = ResourceName::parse(&claim.target)?;
        let generation = object["meta"]["generation"].as_u64().unwrap_or(1);
        let operation = self
            .mint_operation(&name, generation, "create", who)
            .await
            .map_err(|e| made_without(e, &name))?;
        Ok(Some(Created {
            operation,
            target: name.to_string(),
            node_token: None,
            pool_token: None,
            join_token: None,
        }))
    }

    async fn made_by(&self, target: &str) -> ApiResult<Option<Value>> {
        let Ok(name) = ResourceName::parse(target) else {
            return Ok(None);
        };
        self.collection(name.collection())?.get(target).await
    }

    /// Give a key back after a create that failed, so that a corrected request
    /// may use it.
    ///
    /// Not when the object is there after all, and not when nobody can say. That
    /// is so after a write whose answer was lost, whatever a read finds: the store
    /// may still be about to make it. The next attempt with the key then finds the
    /// claim and goes on with it, and makes no second object.
    pub(super) async fn give_back(&self, key: &str, claim: &Replay, error: &ApiError) {
        if error.may_be_done || !matches!(self.made_by(&claim.target).await, Ok(None)) {
            return;
        }
        // Best effort: the caller has their error, and a claim nobody comes back
        // for is taken over.
        let _ = self.inner.store.delete(key, Expect::Any).await;
    }

    /// Remember the answer for the next attempt.
    ///
    /// Best effort, and deliberately: the object exists. Failing the create here
    /// would tell the caller nothing happened when something did.
    pub(super) async fn remember(&self, key: &str, claim: &Replay, created: &Created) {
        let answered = Replay {
            operation: Some(created.operation.clone()),
            target: created.target.clone(),
            ..claim.clone()
        };
        let value = serde_json::to_vec(&answered).expect("a replay record always serialises");
        if let Err(e) = self.inner.store.put(key, value, Expect::Any).await {
            tracing::warn!(error = %e, "a create was made but its idempotency key was not recorded");
        }
    }
}
