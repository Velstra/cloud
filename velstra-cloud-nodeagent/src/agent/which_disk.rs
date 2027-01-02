//! Whether the file that is called like the root disk of a guest is that disk.
//!
//! What counts is decided in [`disk_id`]. Here the node looks at the file, and writes down
//! beside it what was decided. A file that is not known to be the guest's is left as it is:
//! no guest starts from it, no move copies it, and the delete of a guest does not reach it.

use std::{collections::BTreeSet, path::PathBuf};

use velstra_cloud_model::{
    disk_id::{self, Found, Whose},
    handover::is_open,
    migration::MigrationMode,
    resources::Instance,
    root_disk::{self as guests_disk, Seen},
};

use super::{Agent, reading::CellView};
use crate::{
    disk_transfer::DiskHere,
    host::{HostError, HostState, Result},
};

/// What has become of the files of a guest that is being deleted.
pub(super) enum Files {
    Untouched,
    Deleted,
    /// They are still there, and why.
    Left(String),
}

/// What is in the place of the root disk of a guest.
#[derive(Clone, Debug)]
pub(super) enum InPlace {
    /// Its disk, of this many gibibytes. Without an id if none could be written beside it.
    Its(u64, Option<String>),
    /// Something that is not known to be it. It becomes that with this id beside it.
    Another(String),
    Nothing(Seen),
}

impl InPlace {
    pub(super) fn gib(&self) -> Option<u64> {
        match self {
            Self::Its(gib, _) => Some(*gib),
            _ => None,
        }
    }

    pub(super) fn note_on(&self, guest: &mut Instance) {
        match self {
            Self::Its(_, Some(id)) => disk_id::note(guest, id),
            Self::Its(_, None) => guests_disk::note(guest, Seen::Here),
            Self::Another(_) => disk_id::note_another(guest),
            Self::Nothing(seen) => guests_disk::note(guest, *seen),
        }
    }
}

/// The guests of this node with such a file, by name.
#[derive(Debug, Default)]
pub(super) struct OtherDisks(std::sync::Mutex<BTreeSet<String>>);

impl OtherDisks {
    fn note(&self, guest: &str, is_another: bool) {
        let mut all = self.0.lock().expect("never poisoned");
        match is_another {
            true => all.insert(guest.to_string()),
            false => all.remove(guest),
        };
    }

    /// Once this pass has looked at all guests of this node.
    pub(super) fn keep_only(&self, guests: &BTreeSet<String>) {
        let mut all = self.0.lock().expect("never poisoned");
        all.retain(|guest| guests.contains(guest));
    }

    pub(super) fn named(&self) -> BTreeSet<String> {
        self.0.lock().expect("never poisoned").clone()
    }
}

impl Agent {
    /// Look for the root disk of this guest, which is this node's.
    pub(super) async fn look_for_its_disk(
        &self,
        guest: &Instance,
        host: &HostState,
        cell: &CellView,
    ) -> Result<InPlace> {
        let name = guest.meta.name.to_string();
        let found = match self.vmm.root_disk_gib(&name).await? {
            Some(gib) => match self.whose_disk(guest, host, cell).await? {
                Whose::Its(id) => InPlace::Its(gib, self.write_beside(guest, host, id).await?),
                Whose::NotIts(id) => InPlace::Another(id),
            },
            None if host.may_run(&name) => InPlace::Nothing(Seen::NotWhileItRuns),
            None if cell.has_moved_here(guest, &self.config.node) => {
                InPlace::Nothing(Seen::NotAfterAMove)
            }
            None => InPlace::Nothing(Seen::Not),
        };
        let is_another = matches!(found, InPlace::Another(_));
        self.other_disks.note(&name, is_another);
        Ok(found)
    }

    /// Whose the file is that is there. Reads only.
    pub(super) async fn whose_disk(
        &self,
        guest: &Instance,
        host: &HostState,
        cell: &CellView,
    ) -> Result<Whose> {
        let name = guest.meta.name.to_string();
        let node = &self.config.node;
        let id = self.vmm.root_disk_id(&name).await?;
        let by_its_id = Found {
            id: id.as_deref(),
            may_run: host.may_run(&name),
            has_arrived: cell.has_moved_here(guest, node),
            is_shared: self.config.shared_state,
            ..Default::default()
        };
        let whose = disk_id::whose(guest, node, by_its_id);
        // Where all have one directory, no move copies anything.
        if matches!(whose, Whose::Its(_)) || self.config.shared_state {
            return Ok(whose);
        }
        let here = self.vmm.disk_here(&name).await?.unwrap_or_default();
        let sent_by: Vec<String> = here.sent_by.iter().cloned().collect();
        let by_its_moves = Found {
            copied_by: self.brought_by(guest, &here, cell),
            sent_by: &sent_by,
            ..by_its_id
        };
        Ok(disk_id::whose(guest, node, by_its_moves))
    }

    /// The open move to this node that has copied what is here to its end.
    fn brought_by<'a>(
        &self,
        guest: &Instance,
        here: &DiskHere,
        cell: &'a CellView,
    ) -> Option<&'a str> {
        let name = guest.meta.name.to_string();
        let mut moves = cell.migrations.iter().filter(|migration| {
            migration.guest() == name
                && migration.destination() == self.config.node
                && migration.mode() == MigrationMode::Reboot
                && is_open(migration)
                && !migration.meta.is_deleting()
        });
        let by = moves.find(|migration| here.copied_by.contains(&migration.meta.uid));
        by.map(|migration| migration.meta.uid.as_str())
    }

    /// Write the id beside the disk before it is said of the guest. One that runs is not
    /// left alone because that did not work: it gets its id later.
    async fn write_beside(
        &self,
        guest: &Instance,
        host: &HostState,
        id: String,
    ) -> Result<Option<String>> {
        let name = guest.meta.name.to_string();
        let is_written = self.vmm.root_disk_id(&name).await?.as_deref() == Some(id.as_str());
        if is_written {
            return Ok(Some(id));
        }
        // One that is to be deleted does not wait for room on a full disk.
        if guest.meta.is_deleting() {
            return Ok(None);
        }
        match self.vmm.write_root_disk_id(&name, &id).await {
            Ok(()) => Ok(Some(id)),
            Err(error) if host.may_run(&name) => {
                tracing::warn!(instance = %name, %error, "the id of its root disk could not be written beside it");
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The source: whether what would follow the guest is its disk.
    pub(super) async fn is_its_disk(
        &self,
        guest: &Instance,
        host: &HostState,
        cell: &CellView,
    ) -> std::result::Result<(), String> {
        match self.whose_disk(guest, host, cell).await {
            Ok(Whose::Its(_)) => Ok(()),
            Ok(Whose::NotIts(id)) => Err(self.says_it_is_another(guest, host, &id)),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Whether what is here may become an image of this guest: nothing that is not known to
    /// be its disk, also not because that cannot be read now.
    pub(super) async fn may_be_captured(
        &self,
        guest: &Instance,
        host: &HostState,
        cell: &CellView,
    ) -> bool {
        let name = guest.meta.name.to_string();
        if !guest.spec.boot_volume.is_empty() {
            return true;
        }
        match self.vmm.root_disk_gib(&name).await {
            Ok(None) => true,
            Ok(Some(_)) => self.is_its_disk(guest, host, cell).await.is_ok(),
            Err(_) => false,
        }
    }

    pub(super) fn says_it_is_another(
        &self,
        guest: &Instance,
        host: &HostState,
        id: &str,
    ) -> String {
        let name = guest.meta.name.to_string();
        let path = self.vmm.disk_path(&name);
        let path = path.map_or("the root.raw in its directory".into(), |path| {
            path.display().to_string()
        });
        disk_id::what_is_wrong(guest, &self.config.node, &path, id, host.may_run(&name))
    }

    /// What the source says of the disk in the write that lets the guest go: the id of the
    /// copy, if the move has made one. Until that write its own disk is the valid one.
    ///
    /// Without a disk here nothing is said. The next node then makes none for a guest that
    /// has had one.
    pub(super) async fn note_the_root_disk(
        &self,
        guest: &mut Instance,
        copied_by: Option<&String>,
        host: &HostState,
        cell: &CellView,
    ) {
        if !guest.spec.boot_volume.is_empty() {
            return;
        }
        if let Some(by) = copied_by {
            return disk_id::note(guest, by);
        }
        match self.look_for_its_disk(guest, host, cell).await {
            Ok(found @ InPlace::Its(..)) => found.note_on(guest),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(instance = %guest.meta.name, %error, "its root disk cannot be looked at");
            }
        }
    }

    /// The file with the root disk of this guest, if there is one.
    async fn disk_file(&self, guest: &str) -> Result<Option<PathBuf>> {
        let is_there = self.vmm.root_disk_gib(guest).await?.is_some();
        Ok(self.vmm.disk_path(guest).filter(|_| is_there))
    }

    /// The same for a capture, which reads it. The project reads what this says, so why the
    /// storage does not say is only in the log.
    pub(super) async fn disk_to_read(&self, guest: &str) -> std::result::Result<PathBuf, String> {
        match self.disk_file(guest).await {
            Ok(Some(path)) => Ok(path),
            Ok(None) => Err(format!(
                "{guest} has no disk this node can read. A guest whose root disk is a pool volume \
                 is captured from the pool, not from here."
            )),
            Err(error) => {
                tracing::warn!(instance = %guest, %error, "its root disk cannot be read for a capture");
                Err(format!(
                    "the root disk of {guest} cannot be read at the moment"
                ))
            }
        }
    }

    /// The same for a move, which copies it.
    pub(super) async fn disk_to_copy(&self, guest: &str) -> std::result::Result<PathBuf, String> {
        let file = self.disk_file(guest).await.map_err(|e| e.to_string())?;
        file.ok_or_else(|| "local root disk is missing".into())
    }

    /// Make no disk before its id is written down: one that is there without it would not be
    /// known as the guest's if this agent stopped in between.
    pub(super) async fn is_to_get_a_disk(&self, guest: &Instance) -> Result<()> {
        let name = guest.meta.name.to_string();
        if self.vmm.root_disk_gib(&name).await?.is_some() {
            return Err(HostError::failed(format!(
                "a root disk of {name} has come here in the meantime"
            )));
        }
        let id = disk_id::given_by(guest, &self.config.node);
        self.vmm.write_root_disk_id(&name, &id).await
    }

    /// End this guest and remove what it has here. If that cannot be removed, or its disk
    /// could not be looked at (`found`), it is ended all the same, so that its ports can go.
    pub(super) async fn end_and_delete(
        &self,
        stored: &Instance,
        found: std::result::Result<Option<&InPlace>, String>,
    ) -> Result<Files> {
        let why = match found {
            Ok(disk) => match self.delete_known(stored, disk).await {
                Ok(()) => return Ok(Files::Deleted),
                Err(e) => e.to_string(),
            },
            Err(why) => why,
        };
        self.vmm.kill(&stored.meta.name.to_string()).await?;
        Ok(Files::Left(why))
    }

    /// A disk that is not there is deleted only if this node has written down that it deletes
    /// it. Without that, its storage is not mounted or somebody has removed it.
    async fn delete_known(&self, stored: &Instance, disk: Option<&InPlace>) -> Result<()> {
        let id = disk_id::given_by(stored, &self.config.node);
        let is_missing = matches!(disk, Some(InPlace::Nothing(_))) && guests_disk::was_made(stored);
        if is_missing && !self.vmm.has_deleted(&id).await? {
            return Err(HostError::failed(
                "its root disk is not there, and this node has not deleted it: either the \
                 storage with it is not mounted, or somebody has removed it by hand",
            ));
        }
        if !matches!(disk, Some(InPlace::Its(..))) {
            return self.delete_guest(stored, disk).await;
        }
        // On a full disk there is room for the note only afterwards, also after a delete that
        // ended halfway: its disk goes first.
        let noted = self.vmm.note_deleted(&id).await;
        let deleted = self.delete_guest(stored, disk).await;
        if noted.is_err()
            && let Err(error) = self.vmm.note_deleted(&id).await
        {
            tracing::warn!(instance = %stored.meta.name, %error, "that this node deletes its root disk could not be written down");
        }
        deleted
    }

    /// The notes of guests that are gone from the cell have done their part.
    pub(super) async fn forget_deleted_disks(&self, cell: &CellView) {
        // Whose uid cannot be read may be one of them.
        if cell.has_unread_guests() {
            return;
        }
        let here = cell.instances.iter().map(|guest| guest.meta.uid.clone());
        let forgot = self.vmm.forget_deleted(&self.config.node, here.collect());
        if let Err(error) = forgot.await {
            tracing::debug!(%error, "the notes about deleted disks could not be looked through");
        }
    }

    /// End this guest and remove what it has here, except a file that may be another's.
    /// One that boots from a volume has never had a root disk of its own there.
    async fn delete_guest(&self, stored: &Instance, disk: Option<&InPlace>) -> Result<()> {
        let guest = stored.meta.name.to_string();
        let guest = guest.as_str();
        let is_anothers = match stored.spec.boot_volume.is_empty() {
            true => matches!(disk, Some(InPlace::Another(_))),
            false => self.vmm.root_disk_gib(guest).await?.is_some(),
        };
        if !is_anothers {
            return self.vmm.delete(guest).await;
        }
        tracing::warn!(instance = %guest, path = ?self.vmm.disk_path(guest), "this guest is deleted, and the root.raw in its directory is left: it is not known to be its disk");
        self.vmm.kill(guest).await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use velstra_cloud_model::meta::{Meta, Placement, ResourceName};
    use velstra_cloud_store::MemoryStore;

    use super::*;
    use crate::{AgentConfig, FakeDatapath, FakeNetwork, Vmm};

    /// A copy can arrive after this pass has looked. It is not written over, and does not
    /// get the id of the disk that was to be made.
    #[tokio::test]
    async fn no_disk_is_made_where_one_has_come_in_the_meantime() {
        let vmm = FakeNetwork::new().host("node-a");
        let config = AgentConfig::new("node-a", "eu", "cell-1");
        let (store, wires) = (Arc::new(MemoryStore::new()), Arc::new(FakeDatapath::new()));
        let agent = Agent::new(store, config, Arc::new(vmm.clone()), wires);
        let name = "projects/p1/instances/i1";
        let meta = Meta::new(
            ResourceName::parse(name).unwrap(),
            Placement::new("eu", "cell-1"),
        );
        let guest = Instance::new(meta, Default::default(), Default::default());

        vmm.has_a_copy(name, "a-move");
        assert!(agent.is_to_get_a_disk(&guest).await.is_err());
        let id = vmm.root_disk_id(name).await.unwrap();
        assert_eq!(id.as_deref(), Some("a-move"));

        vmm.delete(name).await.unwrap();
        agent.is_to_get_a_disk(&guest).await.unwrap();
        let id = vmm.root_disk_id(name).await.unwrap();
        assert_eq!(id, Some(disk_id::given_by(&guest, "node-a")));
    }

    /// A project reads it at its capture: no directory, and nothing about the storage.
    #[tokio::test]
    async fn why_a_disk_is_not_captured_names_nothing_of_the_node() {
        let vmm = FakeNetwork::new().host("node-a");
        let config = AgentConfig::new("node-a", "eu", "cell-1");
        let (store, wires) = (Arc::new(MemoryStore::new()), Arc::new(FakeDatapath::new()));
        let agent = Agent::new(store, config, Arc::new(vmm.clone()), wires);
        let name = "projects/p1/instances/i1";
        let file = std::path::Path::new("/srv/guests/i1/root.raw");
        vmm.with_disk_file(name, file.into());
        vmm.has_a_copy(name, "a-move");
        assert_eq!(agent.disk_to_read(name).await.unwrap(), file);

        vmm.disk_answers(name, false);
        let why = agent.disk_to_read(name).await.unwrap_err();
        let said = "the root disk of projects/p1/instances/i1 cannot be read at the moment";
        assert_eq!(why, said);
    }
}
