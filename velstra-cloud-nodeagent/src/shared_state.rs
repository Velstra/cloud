//! Which directory this machine's guests are in, when it is one that several nodes
//! share.
//!
//! A node is told that its state directory is shared. Whether another node reaches the
//! same one is not known from that: the storage may not be mounted there, or be another
//! one. So the directory has a name of its own, written in it by the first agent that
//! looks. A node without the mount finds none, and writes one that no other node has.

use std::{io::ErrorKind, path::Path};

use crate::{
    file_calls::on_file_within,
    host::{HostError, Result},
    hostfs::LOOK_TAKES,
};

/// Beside the guests, because their directory may be all that is shared. Hidden, so it
/// is not taken for one of them.
const FILE: &str = ".state-id";

/// The name of the directory the guests are in.
pub(crate) async fn id_of(run_dir: &Path) -> Result<String> {
    on_file_within(run_dir, LOOK_TAKES, read_or_write).await
}

fn read_or_write(dir: &Path) -> Result<String> {
    if let Some(id) = read(dir)? {
        return Ok(id);
    }
    std::fs::create_dir_all(dir)?;
    let own = new_id()?;
    // Linked and not renamed: of two agents that write at the same time, the second
    // leaves what the first has written, and nobody ever reads half of it.
    let draft = dir.join(format!("{FILE}.{own}"));
    let linked = write(&draft, &own).and_then(|()| std::fs::hard_link(&draft, dir.join(FILE)));
    let _ = std::fs::remove_file(&draft);
    match linked {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => Err(e.into()),
        _ => read(dir)?.ok_or_else(|| HostError::failed(format!("{FILE} is gone again"))),
    }
}

fn write(path: &Path, id: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create_new(path)?;
    file.write_all(id.as_bytes())?;
    file.sync_all()
}

fn read(dir: &Path) -> Result<Option<String>> {
    let path = dir.join(FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let id = text.trim();
    let is_id = id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    match is_id {
        true => Ok(Some(id.to_string())),
        false => Err(HostError::failed(format!(
            "{} does not hold the name of the directory; remove it, and one is written again",
            path.display()
        ))),
    }
}

fn new_id() -> Result<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/uuid")?;
    Ok(id.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn every_node_finds_the_same_name_in_one_directory() {
        let shared = tempfile::tempdir().unwrap();
        let dir = shared.path().join("instances");
        let looks = (0..16).map(|_| {
            let dir = dir.clone();
            std::thread::spawn(move || read_or_write(&dir).unwrap())
        });
        let looks: Vec<_> = looks.collect();
        let ids: Vec<String> = looks.into_iter().map(|t| t.join().unwrap()).collect();
        assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
        assert_eq!(id_of(&dir).await.unwrap(), ids[0]);
        // Nothing else is left there, and no guest is seen in it.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert!(crate::hostfs::read_dir_names(&dir).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_directory_that_is_not_the_shared_one_has_another_name() {
        let (one, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        assert_ne!(
            id_of(one.path()).await.unwrap(),
            id_of(other.path()).await.unwrap()
        );
    }

    #[tokio::test]
    async fn what_is_no_name_is_not_reported_as_one() {
        let dir = tempfile::tempdir().unwrap();
        for text in ["", "node-a\n"] {
            std::fs::write(dir.path().join(FILE), text).unwrap();
            let why = id_of(dir.path()).await.unwrap_err().to_string();
            assert!(why.contains("remove it"), "{why}");
        }
    }
}
