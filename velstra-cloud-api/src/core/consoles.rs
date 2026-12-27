//! Whether a console may be opened with what somebody holds.
//!
//! A session records a permission as it was a moment ago. Before a stream is
//! opened on it the question is asked again, of the person as they are now.

use velstra_cloud_model::{ResourceName, authz::Verb, console, resources::ConsoleSession};

use super::{Api, places};
use crate::{
    auth::Identity,
    error::{ApiError, ApiResult, Code},
};

impl Api {
    /// Refuse a stream of `guest` on `session` to `who`, unless it is theirs and
    /// they may still have it.
    ///
    /// The ticket itself is the node's to check and to spend.
    pub async fn judge_console(
        &self,
        session: &ResourceName,
        guest: &ResourceName,
        who: &Identity,
    ) -> ApiResult<()> {
        places::one_of("console-sessions", session)?;
        places::one_of("instances", guest)?;
        let stored: ConsoleSession = self.typed(session).await?;
        if stored.spec.instance != guest.to_string() || !console::is_beside(session, guest) {
            return Err(ApiError::forbidden(
                "that ticket was minted for another guest",
            ));
        }
        let made_at = stored.meta.created_at;
        if !who.is_who(&stored.spec.subject, &stored.spec.subject_uid, made_at) {
            return Err(ApiError::forbidden(
                "that ticket was minted for somebody else",
            ));
        }
        let person = self
            .inner
            .identity
            .as_they_are(&stored.spec.subject, &stored.spec.subject_uid)
            .await?
            .ok_or_else(|| {
                ApiError::new(
                    Code::Unauthenticated,
                    "that account is disabled, or it is gone",
                )
            })?;
        let verb = if stored.spec.read_only {
            Verb::Read
        } else {
            Verb::Operate
        };
        self.authorize(&person, verb, guest).await
    }
}
