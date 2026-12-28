//! Asked by name before this pool's storage is changed.
//!
//! A pass works from lists, and a list may be older than what this pool did since. The
//! storage is found by name, and a name can be given again: the volume that a list says
//! is being deleted may be gone, and another one of that name be here. So the object is
//! read itself first, compared by its uid, and what is done follows from what was read.
//!
//! Without an answer nothing is changed, and it is asked again in the next pass.
//!
//! Nor is anything made for an object before a controller has put the finalizer on it. One
//! that goes before that would leave behind what was made, under a name that is free.

use std::time::Duration;

use serde::{Serialize, de::DeserializeOwned};
use velstra_cloud_model::{
    backup::BackupStatus,
    meta::{Condition, ConditionStatus, Meta, Timestamp, condition, set_condition},
    resources::{Assigned, Backup, Observed, Resource, Snapshot, Volume},
};
use velstra_cloud_store::TypedStore;

use super::{PoolAgent, RELEASE};
use crate::{agent::Pass, host::Result, reporting};

impl PoolAgent {
    pub(super) async fn volume_now(&self, listed: &Volume, pass: &mut Pass) -> Option<Volume> {
        let now = self.cell.volume(&listed.meta.name.to_string()).await;
        let now = the_same(listed, now, pass)?;
        (now.status.pool.as_ref() == Some(&self.config.pool)).then_some(now)
    }

    pub(super) async fn snapshot_now(
        &self,
        listed: &Snapshot,
        pass: &mut Pass,
    ) -> Option<Snapshot> {
        let now = self.cell.snapshot(&listed.meta.name.to_string()).await;
        let now = the_same(listed, now, pass)?;
        (now.status.pool.as_ref() == Some(&self.config.pool)).then_some(now)
    }

    pub(super) async fn backup_now(&self, listed: &Backup, pass: &mut Pass) -> Option<Backup> {
        let now = self.cell.backup(&listed.meta.name.to_string()).await;
        let now = the_same(listed, now, pass)?;
        (now.status.agent.as_ref() == Some(&self.config.pool)).then_some(now)
    }

    /// Nothing is made for this object in this pass. Said on it once it takes longer than
    /// it should: the controller that puts the finalizer on writes to the same object.
    pub(super) async fn waits_to_be_held<S, T>(
        &self,
        store: &TypedStore<S, T>,
        object: &Resource<S, T>,
        say: impl FnOnce(&mut T, Condition),
        pass: &mut Pass,
    ) where
        S: Serialize + DeserializeOwned + PartialEq + Clone + Assigned + Send + Sync,
        T: Serialize + DeserializeOwned + PartialEq + Observed + Clone + Send + Sync,
    {
        if object.meta.created_at.age(Timestamp::now()) < USUALLY_HELD_BY {
            return;
        }
        tracing::warn!(name = %object.meta.name,
            "not made yet: no controller has put its finalizer on. Is one running?");
        let mut next = object.clone();
        let waits = Condition::new(
            "Ready",
            ConditionStatus::Unknown,
            "NotHeldYet",
            "nothing is made before a controller has put its finalizer on, and none has so far",
            object.meta.generation,
        );
        say(&mut next.status, waits);
        reporting::report(store, self.sink.as_ref(), object, next, &self.writer, pass).await;
    }

    pub(super) async fn backup_waits_to_be_held(&self, backup: &Backup, pass: &mut Pass) {
        let say = |status: &mut BackupStatus, waits| set_condition(&mut status.conditions, waits);
        self.waits_to_be_held(&self.backups, backup, say, pass)
            .await;
    }
}

/// A controller puts the finalizer on as soon as it sees the object. A pass or two later
/// something is wrong.
const USUALLY_HELD_BY: Duration = Duration::from_secs(15);

/// Whether something may still be made for this object, and not yet.
pub(super) fn is_not_held_yet(meta: &Meta) -> bool {
    !meta.is_deleting() && !meta.has_finalizer(RELEASE)
}

/// The object as it is now, if it is still the one that was listed.
fn the_same<S, T>(
    listed: &Resource<S, T>,
    now: Result<Option<Resource<S, T>>>,
    pass: &mut Pass,
) -> Option<Resource<S, T>> {
    let name = &listed.meta.name;
    match now {
        Ok(Some(now)) if now.meta.uid == listed.meta.uid => Some(now),
        Ok(_) => {
            tracing::warn!(%name,
                "left alone: it is in this pool's list, and the cell says that it is gone or \
                 that another one has its name");
            None
        }
        Err(error) => {
            tracing::warn!(%name, %error, "left alone: could not ask what it is now");
            pass.failures += 1;
            None
        }
    }
}

/// Whether nothing else can be given the name of this object before this pool lets go
/// of it.
///
/// The object stays for as long as its finalizer does, and the controller takes that off
/// only after the pool has said `Released`. So once it was read like this, what is found
/// under its name is its own until this pool says otherwise.
pub(super) fn holds_its_name<S, T>(object: &Resource<S, T>, conditions: &[Condition]) -> bool {
    let is_released =
        condition(conditions, "Released").is_some_and(|c| c.status == ConditionStatus::True);
    object.meta.has_finalizer(RELEASE) && !is_released
}
