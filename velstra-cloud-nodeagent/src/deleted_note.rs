//! What a node writes down before it deletes the root disk of a guest, so that a disk that is
//! not there later is known as one that it has deleted, also by the next agent.
//!
//! It is a file in the directory of the guests, so it is on the storage that has the disks:
//! where that is not mounted, neither is there, and the guest waits.

use std::{collections::BTreeSet, io::ErrorKind, path::Path};

use crate::{file_calls::on_file_within, host::Result, hostfs::LOOK_TAKES};

/// Hidden, as what is not a guest is in that directory. After it comes the id of a disk that
/// this node has given the guest: `<guest uid>.<node>`.
const BEGINS: &str = ".deleted.";

pub(crate) async fn write(run_dir: &Path, id: &str) -> Result<()> {
    let note = format!("{BEGINS}{id}");
    on_file_within(run_dir, LOOK_TAKES, move |run_dir| {
        std::fs::File::create(run_dir.join(note))?.sync_all()?;
        Ok(std::fs::File::open(run_dir)?.sync_all()?)
    })
    .await
}

/// An error when the storage does not say.
pub(crate) async fn is_there(run_dir: &Path, id: &str) -> Result<bool> {
    let note = format!("{BEGINS}{id}");
    on_file_within(run_dir, LOOK_TAKES, move |run_dir| {
        Ok(run_dir.join(note).try_exists()?)
    })
    .await
}

/// Remove the notes of this node about guests that are not in the cell any more.
pub(crate) async fn keep_only(run_dir: &Path, node: &str, guests: BTreeSet<String>) -> Result<()> {
    let node = node.to_string();
    on_file_within(run_dir, LOOK_TAKES, move |run_dir| {
        let files = match std::fs::read_dir(run_dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            files => files?,
        };
        for file in files {
            let file = file?;
            let name = file.file_name();
            let id = name.to_str().and_then(|name| name.strip_prefix(BEGINS));
            let is_over = id
                .and_then(|id| id.split_once('.'))
                .is_some_and(|(guest, by)| by == node && !guests.contains(guest));
            if is_over {
                std::fs::remove_file(file.path())?;
            }
        }
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_note_stays_as_long_as_its_guest_and_only_its_node_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path();
        let all = ["one.node.a", "two.node.a", "two.node-b"];
        for id in all {
            assert!(!is_there(run_dir, id).await.unwrap());
            write(run_dir, id).await.unwrap();
        }
        std::fs::write(run_dir.join("a-guest"), "").unwrap();
        keep_only(run_dir, "node.a", ["one".to_string()].into())
            .await
            .unwrap();
        for (id, is) in all.into_iter().zip([true, false, true]) {
            assert_eq!(is_there(run_dir, id).await.unwrap(), is, "{id}");
        }
        // No guest, and no disk, is called like that.
        let seen = crate::hostfs::read_dir_names(run_dir).unwrap();
        assert_eq!(seen, ["a-guest".to_string()].into());
    }

    #[tokio::test]
    async fn without_the_directory_there_is_no_note_and_none_is_made() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("none");
        assert!(!is_there(&run_dir, "one.node-a").await.unwrap());
        assert!(write(&run_dir, "one.node-a").await.is_err());
        keep_only(&run_dir, "node-a", BTreeSet::new())
            .await
            .unwrap();
    }
}
