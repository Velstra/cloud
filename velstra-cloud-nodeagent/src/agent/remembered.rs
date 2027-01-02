//! What this node still knows about itself when it can ask nobody.
//!
//! An agent that is restarted has forgotten when it was last heard from, after
//! how long it has to stop its guests, and which of them can be started on
//! another node. The cell knows all of it, and the moment it matters is the
//! moment the cell does not answer. So it is kept in a file, and written before
//! it is needed.
//!
//! The file can be missing, as on the first start of this version, or
//! unreadable. Then nothing is known, and a guest nothing is known about counts
//! as one that may have been started elsewhere.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Mutex,
};

use serde::{Deserialize, Serialize};
use velstra_cloud_model::meta::{Revision, Timestamp};

use crate::{
    clock::{self, Moment},
    guest_sockets::make_private,
};

/// The time in which a node does not know whose its guests are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Doubt {
    /// When it began. The guests in doubt are stopped a deadline later.
    pub since: Moment,
    /// The heartbeat the cell had stored then. A confirmation that the node was
    /// fenced at another one is news.
    pub heartbeat: Timestamp,
    /// Whether a heartbeat was taken since. Before that the guests can still be
    /// given away, however recently they were read.
    pub heard: bool,
    /// The guests in doubt, or `None` for all of them.
    pub guests: Option<BTreeSet<String>>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Record {
    /// The cell and the node this is about. A machine that was made from a copy
    /// of another one's disk has that one's file, which says nothing about it.
    pub cell: String,
    pub node: String,
    /// The start of the machine that the moments in here belong to. Those of an
    /// earlier one mean nothing, and its guests have ended with it.
    pub start: String,
    /// The last heartbeat the cell has taken. 0 is none.
    pub heartbeat: Timestamp,
    /// When it was sent, if that was seen.
    pub heard_at: Option<Moment>,
    pub fence_after_s: u32,
    /// Each guest that is this node's, and whether it can be started on another
    /// one while this one is away.
    pub guests: BTreeMap<String, bool>,
    /// For those that can, the revision at which that was read. Only something
    /// newer can say that it is over.
    pub elsewhere_at: BTreeMap<String, Revision>,
    /// Those of the guests that have a root disk of their own here, as the cell knows.
    /// Recovery refuses them for as long as the cell also knows that this node does not
    /// share it. In `guests` they still count as ones that can be started elsewhere,
    /// which is all an older agent reads.
    pub by_their_disk: BTreeSet<String>,
    /// For the others, the revision at which that was read, as above.
    pub not_by_their_disk_at: BTreeMap<String, Revision>,
    /// Whether the cell has taken from this node that it does not share the directory of
    /// its guests, and was told nothing else since.
    pub does_not_share: bool,
    pub doubt: Option<Doubt>,
    /// The guests that were stopped because of the doubt.
    pub stopped: BTreeSet<String>,
}

pub(super) struct Remembered {
    file: Option<PathBuf>,
    record: Mutex<Record>,
    /// What the file says, as far as this agent knows. Held while it is written,
    /// and `record` is not: whoever ends guests reads that one.
    kept: Mutex<Record>,
}

impl Remembered {
    pub fn open(file: Option<PathBuf>, cell: &str, node: &str) -> Self {
        let record: Option<Record> = file.as_ref().and_then(|path| {
            let bytes = match std::fs::read(path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
                Err(e) => {
                    tracing::warn!(file = %path.display(), error = %e, "could not read what this node knew about its guests");
                    return None;
                }
            };
            serde_json::from_slice(&bytes)
                .inspect_err(|e| {
                    tracing::warn!(file = %path.display(), error = %e, "could not understand what this node knew about its guests");
                })
                .ok()
        });
        let start = clock::this_start();
        let record = record.filter(|record| !start.is_empty() && record.start == start);
        let ours = |record: &Record| record.cell == cell && record.node == node;
        if let Some(other) = record.as_ref().filter(|record| !ours(record)) {
            tracing::warn!(
                cell = %other.cell, node = %other.node,
                "what is kept here about guests is another node's; it is not used"
            );
        }
        let record = record.filter(ours).unwrap_or_else(|| Record {
            cell: cell.to_string(),
            node: node.to_string(),
            start,
            ..Default::default()
        });
        Self {
            file,
            kept: Mutex::new(record.clone()),
            record: Mutex::new(record),
        }
    }

    pub fn get(&self) -> Record {
        self.record
            .lock()
            .expect("the record is never poisoned")
            .clone()
    }

    pub fn change(&self, with: impl FnOnce(&mut Record)) {
        self.note(with);
        self.keep();
    }

    /// Without writing it down, for a moment that has no time for it. Whatever
    /// comes to [`Self::keep`] next does that.
    pub fn note(&self, with: impl FnOnce(&mut Record)) {
        with(&mut self.record.lock().expect("the record is never poisoned"));
    }

    /// Whether this is so in the file as well, or there is none to read it from later.
    pub fn is_kept(&self, what: impl FnOnce(&Record) -> bool) -> bool {
        self.file.is_none() || what(&self.kept.lock().expect("the record is never poisoned"))
    }

    /// Write down what is not written yet, also what could not be the last time.
    pub fn keep(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let mut kept = self.kept.lock().expect("the record is never poisoned");
        let record = self.get();
        if record == *kept {
            return;
        }
        // Beside it and then over it, so that a reader finds the old one or the
        // new one. Not flushed to the disk: after a power cut there are no
        // guests left that this could be about.
        let next = file.with_extension("next");
        let bytes = serde_json::to_vec(&record).expect("a record always serialises");
        // The first to need the directory, on a machine that has had no guest.
        let made = file.parent().map_or(Ok(()), |dir| make_private(dir, true));
        let written = made
            .and_then(|()| std::fs::write(&next, bytes))
            .and_then(|()| std::fs::rename(&next, file));
        match written {
            Ok(()) => *kept = record,
            Err(e) => {
                tracing::warn!(file = %file.display(), error = %e, "could not keep what this node knows about its guests; it is tried again");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_outlives_the_agent_and_a_broken_one_says_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not/there/yet/guests.json");
        let open = |cell, node| Remembered::open(Some(file.clone()), cell, node);
        let known = open("cell-1", "node-a");
        assert_eq!(known.get().heartbeat, Timestamp(0));
        known.change(|r| {
            r.fence_after_s = 60;
            r.guests.insert("g".into(), false);
        });
        assert_eq!(open("cell-1", "node-a").get(), known.get());
        // The disk was copied to another machine, or into another cell.
        for (cell, node) in [("cell-1", "node-b"), ("cell-2", "node-a")] {
            let other = open(cell, node).get();
            assert_eq!((other.fence_after_s, other.guests.len()), (0, 0));
        }

        // The machine was started again, and this was not cleared away.
        let kept = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, kept.replace(&clock::this_start(), "earlier")).unwrap();
        assert_eq!(open("cell-1", "node-a").get().fence_after_s, 0);

        std::fs::write(&file, b"{\"guests\":").unwrap();
        assert_eq!(open("cell-1", "node-a").get().fence_after_s, 0);
    }

    /// The next pass may have nothing new to say, and the restart that needs the
    /// file can come before anything has.
    #[test]
    fn what_could_not_be_written_is_written_later() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("run/guests.json");
        let open = || Remembered::open(Some(file.clone()), "cell-1", "node-a");
        // Something is in the way of the directory.
        std::fs::write(dir.path().join("run"), b"").unwrap();
        let known = open();
        known.change(|r| r.fence_after_s = 60);
        assert_eq!(open().get().fence_after_s, 0);

        std::fs::remove_file(dir.path().join("run")).unwrap();
        known.keep();
        assert_eq!(open().get().fence_after_s, 60);

        known.note(|r| r.fence_after_s = 90);
        assert_eq!(open().get().fence_after_s, 60);
        known.keep();
        assert_eq!(open().get().fence_after_s, 90);
    }
}
