//! Whether a guest may be started on another node than the one it is on.
//!
//! [`ha::may_recover`] judges the node and the guest. This adds what a migration
//! says about where the guest is, so that the controller that acts on it and the
//! API that explains it have one answer.

use crate::{
    ha::{self, GuestView, NodeView, NotRecoverable},
    handover::{
        HANDED_OVER_LABEL, holds_back_recovery, may_be_open, may_hand_back, proven_dead, unsettled,
    },
    meta::{ConditionStatus, Timestamp, condition},
    migration::Migration,
    reach::Tied,
    resources::{DesiredState, Instance, InstanceState, Node},
    root_disk,
    storage::DISKS_IN_PLACE,
    unread::{Told, Unread},
};

/// The migrations of a cell, and those that cannot be read.
///
/// Of every project: a node carries out what names it, wherever that is stored.
#[derive(Clone, Debug, Default)]
pub struct Migrations {
    pub readable: Vec<Migration>,
    pub unreadable: Vec<Unread>,
}

impl Migrations {
    /// One that cannot be read and may be about this guest.
    ///
    /// One that does not say which guest it is of concerns those of its own project
    /// and no other's: a single object must not stop the work of the whole cell.
    pub fn unreadable_of(&self, guest: &str) -> Option<&Unread> {
        self.unreadable
            .iter()
            .find(|unread| may_be_open(unread) && may_name(unread, guest))
    }
}

/// Whether the migrations and the volumes have to be read at all. They decide nothing
/// about a guest whose node is not confirmed to be off.
pub fn needs_migrations(node: &Node) -> bool {
    proven_dead(node).is_some()
}

/// Whether this guest may be started elsewhere now, and if not, why.
///
/// `node` is the one it is assigned to. `tied` is what [`crate::reach::tied`] says of its
/// volumes.
pub fn may_recover(
    instance: &Instance,
    node: &Node,
    migrations: &Migrations,
    tied: &Result<Vec<Tied>, String>,
    now: Timestamp,
    margin_s: u32,
) -> Result<(), NotRecoverable> {
    let on = instance.spec.node.as_deref().unwrap_or_default();
    let view = NodeView {
        name: on.to_string(),
        ..NodeView::of(node)
    };
    ha::may_recover(&guest(instance), &view, now, margin_s)?;
    if starts_without_its_disk(instance) {
        return Err(NotRecoverable::DiskOutOfPlace {
            node: on.to_string(),
        });
    }

    let name = instance.meta.name.to_string();
    if let Some(unread) = migrations.unreadable_of(&name) {
        return Err(NotRecoverable::MigrationUnreadable {
            migration: unread.name.clone(),
        });
    }
    let of_it = || migrations.readable.iter().filter(|m| m.guest() == name);
    if let Some(migration) = of_it().find(|m| may_hand_back(m, on)) {
        return Err(NotRecoverable::MigrationNotSettled {
            migration: migration.meta.name.to_string(),
            node: on.to_string(),
        });
    }
    // The other node has not said that it does not have it. Starting it on a
    // third would be the second copy.
    if let Some(migration) = of_it().find(|m| m.source() == on && holds_back_recovery(m)) {
        return Err(NotRecoverable::MayRunAtTheDestination {
            migration: migration.meta.name.to_string(),
            destination: migration.destination().to_string(),
        });
    }
    if has_its_root_disk_only_there(instance, node.status.shared_state) {
        return Err(NotRecoverable::RootDiskOutOfReach {
            node: on.to_string(),
        });
    }
    // One that is only on a third node is no reason to wait for this one.
    let tied = tied.as_ref().map_err(|object| {
        let object = object.clone();
        NotRecoverable::VolumesUnreadable { object }
    })?;
    match tied.iter().find(|volume| volume.only_on.is_reached_by(on)) {
        Some(volume) => Err(NotRecoverable::VolumeOutOfReach {
            volume: volume.clone(),
        }),
        None => Ok(()),
    }
}

/// Whether recovery is certain to refuse this guest because of its root disk, also if it is
/// changed after this was asked: no change of the spec takes back that the disk was made.
///
/// Its node leaves it running on the strength of this when nobody hears it. So
/// [`may_recover`] has to go on asking the same, and `is_shared` has to be what the cell
/// has been told of that node.
pub fn is_kept_by_its_root_disk(instance: &Instance, is_shared: bool) -> bool {
    !is_shared && root_disk::is_known_to_be_made(instance)
}

/// The same, or nobody has said anything of its disk and it does not boot from a volume.
fn has_its_root_disk_only_there(instance: &Instance, is_shared: bool) -> bool {
    let may_have_one = instance.spec.boot_volume.is_empty() && !root_disk::has_none_yet(instance);
    is_kept_by_its_root_disk(instance, is_shared) || (!is_shared && may_have_one)
}

/// Whether it had a disk open at a place that is not its volume's, and would be started
/// from the volume without anybody having decided that.
fn starts_without_its_disk(instance: &Instance) -> bool {
    let said = condition(&instance.status.conditions, DISKS_IN_PLACE);
    said.is_some_and(|c| c.status == ConditionStatus::False)
        && instance.spec.desired_state != DesiredState::Stopped
}

fn guest(instance: &Instance) -> GuestView {
    let on = instance.spec.node.as_ref();
    let handed_over = on.is_some() && instance.meta.labels.get(HANDED_OVER_LABEL) == on;
    GuestView {
        name: instance.meta.name.to_string(),
        on_node_loss: instance.spec.on_node_loss,
        // In the middle of a transfer its node could not say where it was.
        was_running: instance.status.state == InstanceState::Running
            || unsettled(instance).is_some()
            || handed_over,
        devices: instance.status.devices.clone(),
        deleting: instance.meta.is_deleting(),
    }
}

fn may_name(migration: &Unread, guest: &str) -> bool {
    match migration.text("spec/instance") {
        Told::Is(named) => named == guest,
        Told::Nothing | Told::Unknown => migration
            .project()
            .is_some_and(|project| project_of(guest) == Some(project)),
    }
}

fn project_of(name: &str) -> Option<&str> {
    let end = name.match_indices('/').nth(1)?.0;
    Some(&name[..end])
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod tests;
