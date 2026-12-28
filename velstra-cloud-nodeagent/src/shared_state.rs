//! Which directory this machine's guests are in, when it is one that several nodes
//! share.
//!
//! A node is told that its state directory is shared. Whether another node reaches the
//! same one is not known from that: the storage may not be mounted there, or be another
//! one. So the directory has a name of its own, written in it by the first agent that
//! looks. A node without the mount finds none, and writes one that no other node has.
//!
//! That name can be copied with the directory, and the storage can come off after it was
//! read. So a move is asked about once more: its destination writes the move down beside
//! the guest's root disk, and the source sends nothing before it has read that there.

use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use crate::{
    file_calls::on_file_within,
    host::{HostError, Result},
    hostfs::LOOK_TAKES,
};

/// Beside the guests, because their directory may be all that is shared. Hidden, so it
/// is not taken for one of them.
const FILE: &str = ".state-id";

/// Beside a guest's root disk: the move that brings it to whoever wrote this.
const ARRIVING: &str = ".arriving";

/// The name of the directory the guests are in.
pub(crate) async fn id_of(run_dir: &Path) -> Result<String> {
    on_file_within(run_dir, LOOK_TAKES, read_or_write).await
}

/// Say beside the root disk in `dir` that this node takes the guest with `migration`.
pub(crate) async fn expect(dir: PathBuf, migration: &str) -> Result<()> {
    let migration = migration.to_string();
    on_file_within(&dir, LOOK_TAKES, move |dir| {
        // Its directory is not made: without it there is no disk here either.
        let draft = dir.join(format!("{ARRIVING}.{}", new_id()?));
        let written =
            write(&draft, &migration).and_then(|()| std::fs::rename(&draft, dir.join(ARRIVING)));
        if written.is_err() {
            let _ = std::fs::remove_file(&draft);
        }
        Ok(written?)
    })
    .await
}

/// The move somebody has written down beside the root disk in `dir`.
pub(crate) async fn expected(dir: PathBuf) -> Result<Option<String>> {
    on_file_within(&dir, LOOK_TAKES, |dir| {
        match std::fs::read_to_string(dir.join(ARRIVING)) {
            Ok(migration) => Ok(Some(migration)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    })
    .await
}

fn read_or_write(dir: &Path) -> Result<String> {
    read_or_write_with(dir, |draft, name| std::fs::hard_link(draft, name))
}

fn read_or_write_with(
    dir: &Path,
    link: impl Fn(&Path, &Path) -> std::io::Result<()>,
) -> Result<String> {
    if let Some(id) = read(dir)? {
        return Ok(id);
    }
    std::fs::create_dir_all(dir)?;
    let own = new_id()?;
    // Linked and not renamed: of two agents that write at the same time, the second
    // leaves what the first has written, and nobody ever reads half of it.
    let draft = dir.join(format!("{FILE}.{own}"));
    let name = dir.join(FILE);
    let linked = write(&draft, &own).and_then(|()| link(&draft, &name));
    let _ = std::fs::remove_file(&draft);
    let named = match linked {
        // Not every share has hard links. There the name is written where it belongs. The
        // second of two agents leaves it as well, and may read it before it is whole:
        // then it has none for now.
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::Unsupported | ErrorKind::PermissionDenied
            ) =>
        {
            write(&name, &own)
        }
        linked => linked,
    };
    match named {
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
            "{} does not hold the whole name of the directory. If it stays so, remove it, and \
             one is written again",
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

    /// What a share answers that has no hard links.
    fn no_links(errno: i32) -> impl Fn(&Path, &Path) -> std::io::Result<()> {
        move |_, _| Err(std::io::Error::from_raw_os_error(errno))
    }

    #[test]
    fn a_share_without_hard_links_has_one_name_as_well() {
        const EPERM: i32 = 1;
        const ENOSYS: i32 = 38;
        const EOPNOTSUPP: i32 = 95;
        for errno in [EPERM, ENOSYS, EOPNOTSUPP] {
            let shared = tempfile::tempdir().unwrap();
            let dir = shared.path().join("instances");
            let looks = (0..16).map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || {
                    // Half a name is an error, and the next look is one pass later.
                    let mut looks = std::iter::repeat_with(|| {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                        read_or_write_with(&dir, no_links(errno))
                    });
                    looks.by_ref().take(1000).find_map(|id| id.ok()).unwrap()
                })
            });
            let looks: Vec<_> = looks.collect();
            let ids: Vec<String> = looks.into_iter().map(|t| t.join().unwrap()).collect();
            assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        }
    }

    #[test]
    fn a_name_that_cannot_be_written_is_an_error() {
        const EIO: i32 = 5;
        let dir = tempfile::tempdir().unwrap();
        read_or_write_with(dir.path(), no_links(EIO)).unwrap_err();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_move_is_read_where_it_was_written_down() {
        let dir = tempfile::tempdir().unwrap();
        let guest = dir.path().join("p~i1");
        // No directory of the guest is no disk of it, and none is made.
        expect(guest.clone(), "one").await.unwrap_err();
        assert!(!guest.exists());

        std::fs::create_dir(&guest).unwrap();
        assert_eq!(expected(guest.clone()).await.unwrap(), None);
        for migration in ["one", "two"] {
            expect(guest.clone(), migration).await.unwrap();
            let read = expected(guest.clone()).await.unwrap();
            assert_eq!(read.as_deref(), Some(migration));
        }
        assert_eq!(std::fs::read_dir(&guest).unwrap().count(), 1);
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
        for text in ["", "node-a\n", "6f1c2d3e-0f"] {
            std::fs::write(dir.path().join(FILE), text).unwrap();
            let why = id_of(dir.path()).await.unwrap_err().to_string();
            assert!(why.contains("remove it"), "{why}");
        }
    }
}
