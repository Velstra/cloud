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

use crate::guest_sockets::make_private;

/// The time in which a node does not know whose its guests are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Doubt {
    /// When it began. The guests in doubt are stopped a deadline later.
    pub since: Timestamp,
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
    /// The last heartbeat the cell has taken. 0 is none.
    pub heartbeat: Timestamp,
    pub fence_after_s: u32,
    /// Each guest that is this node's, and whether it can be started on another
    /// one while this one is away.
    pub guests: BTreeMap<String, bool>,
    /// For those that can, the revision at which that was read. Only something
    /// newer can say that it is over.
    pub elsewhere_at: BTreeMap<String, Revision>,
    pub doubt: Option<Doubt>,
    /// The guests that were stopped because of the doubt.
    pub stopped: BTreeSet<String>,
}

pub(super) struct Remembered {
    file: Option<PathBuf>,
    record: Mutex<Record>,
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
            ..Default::default()
        });
        Self {
            file,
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
        let mut record = self.record.lock().expect("the record is never poisoned");
        let before = record.clone();
        with(&mut record);
        if *record == before {
            return;
        }
        let Some(file) = &self.file else {
            return;
        };
        // Beside it and then over it, so that a reader finds the old one or the
        // new one. Not flushed to the disk: after a power cut there are no
        // guests left that this could be about.
        let next = file.with_extension("next");
        let bytes = serde_json::to_vec(&*record).expect("a record always serialises");
        // The first to need the directory, on a machine that has had no guest.
        let made = file.parent().map_or(Ok(()), |dir| make_private(dir, true));
        let written = made
            .and_then(|()| std::fs::write(&next, bytes))
            .and_then(|()| std::fs::rename(&next, file));
        if let Err(e) = written {
            tracing::warn!(file = %file.display(), error = %e, "could not keep what this node knows about its guests");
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

        std::fs::write(&file, b"{\"guests\":").unwrap();
        assert_eq!(open("cell-1", "node-a").get().fence_after_s, 0);
    }
}
