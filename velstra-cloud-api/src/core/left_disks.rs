//! What is said on a migration about a root disk that is left where the guest was.

use velstra_cloud_model::{
    meta::{Condition, ConditionStatus},
    migration::Migration,
    migration_record::old_disk_is_left,
};

use super::Api;
use crate::error::{ApiResult, Code};

impl Api {
    /// The condition of a finished move whose source still has the guest's old disk.
    ///
    /// Only a hint. A source that cannot be read takes nothing away from the answer; a
    /// store that is away is said by the whole of it.
    pub(super) async fn old_disk_left_by(
        &self,
        migration: &Migration,
    ) -> ApiResult<Option<Condition>> {
        if migration.status.completed_at.is_none() {
            return Ok(None);
        }
        let from = migration.source();
        let source = match self.node(from).await {
            Err(error) if error.code != Code::Unavailable => {
                tracing::warn!(node = %from, %error, "whether it still has the disk of a guest that has left cannot be read");
                None
            }
            read => read?,
        };
        let is_left = source.is_some_and(|node| old_disk_is_left(migration, &node));
        Ok(is_left.then(|| {
            Condition::new(
                "OldDiskGone",
                ConditionStatus::False,
                "StillThere",
                &format!("{from} still has the guest's old root disk; its agent logs why"),
                migration.meta.generation,
            )
        }))
    }
}
