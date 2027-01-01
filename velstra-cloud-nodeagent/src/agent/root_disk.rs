//! Whether the two nodes of a move have the same root disk of the guest.
//!
//! A move is asked for when both nodes have reported the same directory. Here each of
//! them looks once more, for this one move: the destination writes it down beside the
//! disk it has, and the source leaves the guest where it is until it has read that. So a
//! guest is not sent to a disk that is only called like its own.

use velstra_cloud_model::{
    giving_up, handover,
    meta::ConditionStatus,
    migration::{Migration, MigrationMode},
    resources::Instance,
    root_disk::{self as guests_disk, Seen},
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
        "{to} has not found the root disk this guest runs from; see that both nodes mount the \
         same storage, and that the node agent of {to} is as new as the one here. The guest \
         stays here",
        to = migration.destination()
    )
}

impl Agent {
    /// Whether the guest runs from a disk that both nodes of this move have to reach. A
    /// volume is asked about elsewhere, and a disk of the node alone is copied.
    fn moves_on_a_shared_disk(&self, migration: &Migration, instance: &Instance) -> bool {
        instance.spec.boot_volume.is_empty()
            && (handover::is_transfer(migration) || self.config.shared_state)
    }

    /// The source: whether the root disk can follow the guest by what this node is told. It
    /// has to share its storage, or to have a transfer to that node for a cold move. If it
    /// does neither, the destination may have no disk, or this node may take the one that
    /// both have for its own.
    pub(super) fn can_give_its_root_disk(
        &self,
        migration: &Migration,
        instance: &Instance,
    ) -> Result<(), String> {
        let is_cold = migration.mode() == MigrationMode::Reboot;
        let to = migration.destination();
        let transfer = self.config.disk_transfer.as_ref().filter(|_| is_cold);
        let is_copied = transfer.is_some_and(|transfer| transfer.peers.contains_key(to));
        if self.config.shared_state || is_copied || !instance.spec.boot_volume.is_empty() {
            return Ok(());
        }
        Err(giving_up::cannot_follow(migration, &self.config.node))
    }

    /// The source: whether the root disk that is to follow is still here. One that runs has
    /// the file open when that was removed, and would lose it if it were stopped for the
    /// move.
    pub(super) async fn still_has_its_root_disk(
        &self,
        guest: &Instance,
        is_running: bool,
    ) -> Result<(), String> {
        if !guest.spec.boot_volume.is_empty() {
            return Ok(());
        }
        match self.vmm.root_disk_gib(&guest.meta.name.to_string()).await {
            Ok(None) if is_running || guests_disk::is_elsewhere(guest, false) => {
                Err(guests_disk::what_is_wrong(guest, is_running))
            }
            Err(error) if is_running => Err(error.to_string()),
            _ => Ok(()),
        }
    }

    /// The source: say of a guest that is let go that it has a root disk, if it is seen. If
    /// not, nothing is said: the next node then makes none for a guest that has had one.
    pub(super) async fn note_the_root_disk(&self, guest: &mut Instance) {
        let name = guest.meta.name.to_string();
        if guest.spec.boot_volume.is_empty()
            && let Ok(Some(_)) = self.vmm.root_disk_gib(&name).await
        {
            guests_disk::note(guest, Seen::Here);
        }
    }

    /// The destination: find the root disk, and write this move down beside it. Nothing
    /// to do once the source has let the guest go.
    ///
    /// Nor once it has said that it sends, unless a receiver `is_to_listen` once more. The
    /// source reads nothing again then, so the move has to be written there already.
    pub(super) async fn has_the_root_disk(
        &self,
        migration: &Migration,
        instance: Option<&Instance>,
        is_to_listen: bool,
    ) -> Result<(), String> {
        let Some(instance) = instance.filter(|instance| {
            self.moves_on_a_shared_disk(migration, instance)
                && !migration.meta.is_deleting()
                && instance.status.node.as_deref() == Some(migration.source())
                && (is_to_listen || !is_said_to_be_sent(migration, instance))
        }) else {
            return Ok(());
        };
        let name = instance.meta.name.to_string();
        let not_here = || {
            format!(
                "the root disk of {name} is not in this node's state directory; see that the \
                 shared storage is mounted here"
            )
        };
        // On storage both machines mount. One that does not answer is an error here
        // as well.
        let disk = self.vmm.root_disk_gib(&name).await;
        if disk.map_err(|e| e.to_string())?.is_none() {
            // None is made. The guest arrives with what it has in memory of the disk
            // it runs from, and another one, new from its image, is not that.
            return Err(not_here());
        }
        let said = self.vmm.guest_expected(&name).await;
        if said.map_err(|e| e.to_string())?.as_deref() == Some(migration.meta.uid.as_str()) {
            return Ok(());
        }
        if is_said_to_be_sent(migration, instance) {
            return Err(not_here());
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
