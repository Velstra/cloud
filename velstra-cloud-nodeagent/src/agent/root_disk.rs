//! Whether the two nodes of a move have the same root disk of the guest.
//!
//! A move is asked for when both nodes have reported the same directory. Here each of
//! them looks once more, for this one move: the destination writes it down beside the
//! disk it has, and the source leaves the guest where it is until it has read that. So a
//! guest is not sent to a disk that is only called like its own.

use velstra_cloud_model::{
    handover, meta::ConditionStatus, migration::Migration, resources::Instance,
};

use super::Agent;

/// Whether the source has written down that it sends, and so has read what it needs.
fn is_said_to_be_sent(migration: &Migration, instance: &Instance) -> bool {
    let said = instance.status.transfer.as_ref();
    said.is_some_and(|t| t.migration == migration.meta.uid)
}

/// Whether the destination has said that it did its part: then it has written this move
/// down beside the disk it has.
pub(super) fn has_looked(migration: &Migration) -> bool {
    let mut said = migration.status.conditions.iter();
    said.any(|c| c.kind == "HostActions" && c.status == ConditionStatus::True)
}

/// What the source says when its disk is not the one the destination has found.
pub(super) fn is_another(migration: &Migration) -> String {
    format!(
        "{} has another disk at the place of this guest's root disk; see that both nodes mount \
         the same storage. The guest stays here",
        migration.destination()
    )
}

impl Agent {
    /// Whether the guest runs from a disk that both nodes of this move have to reach. A
    /// volume is asked about elsewhere, and a disk of the node alone is copied.
    fn moves_on_a_shared_disk(&self, migration: &Migration, instance: &Instance) -> bool {
        instance.spec.boot_volume.is_empty()
            && (handover::is_transfer(migration) || self.config.shared_state)
    }

    /// The destination: find the root disk, and write this move down beside it. Nothing
    /// to do once the source has let the guest go or has begun to send it.
    pub(super) async fn has_the_root_disk(
        &self,
        migration: &Migration,
        instance: Option<&Instance>,
    ) -> Result<(), String> {
        let Some(instance) = instance.filter(|instance| {
            self.moves_on_a_shared_disk(migration, instance)
                && !migration.meta.is_deleting()
                && instance.status.node.as_deref() == Some(migration.source())
                && !is_said_to_be_sent(migration, instance)
        }) else {
            return Ok(());
        };
        let name = instance.meta.name.to_string();
        // On storage both machines mount. One that does not answer is an error here
        // as well.
        let disk = self.vmm.root_disk_gib(&name).await;
        if disk.map_err(|e| e.to_string())?.is_none() {
            // None is made. The guest arrives with what it has in memory of the disk
            // it runs from, and another one, new from its image, is not that.
            return Err(format!(
                "the root disk of {name} is not in this node's state directory; see that the \
                 shared storage is mounted here"
            ));
        }
        let said = self.vmm.guest_expected(&name).await;
        if said.map_err(|e| e.to_string())?.as_deref() == Some(migration.meta.uid.as_str()) {
            return Ok(());
        }
        let written = self.vmm.expect_guest(&name, &migration.meta.uid).await;
        written.map_err(|e| e.to_string())
    }

    /// The source: whether the destination has found the disk this guest runs from.
    pub(super) async fn has_its_root_disk_there(
        &self,
        migration: &Migration,
        instance: &Instance,
    ) -> Result<bool, String> {
        if !self.moves_on_a_shared_disk(migration, instance) {
            return Ok(true);
        }
        let name = instance.meta.name.to_string();
        let said = self.vmm.guest_expected(&name).await;
        let said = said.map_err(|e| e.to_string())?;
        Ok(said.as_deref() == Some(migration.meta.uid.as_str()))
    }
}
