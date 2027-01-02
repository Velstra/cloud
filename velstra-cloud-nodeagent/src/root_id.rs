//! The file beside a root disk that says which one it is. What it means is decided in
//! [`velstra_cloud_model::disk_id`].

use std::{io::ErrorKind, path::Path};

use velstra_cloud_model::disk_id::{self, FILE};

use crate::{file_calls::on_file_within, host::Result, hostfs::LOOK_TAKES};

/// What is written first, and then gets the name.
pub(crate) const DRAFT: &str = "root.id.new";

/// The id in this directory. One that is empty or makes no sense is none. An error when the
/// storage does not say: that is no word about the disk.
pub(crate) async fn read(dir: &Path) -> Result<Option<String>> {
    on_file_within(dir, LOOK_TAKES, |dir| Ok(read_here(dir)?)).await
}

/// The same for a call that is off the worker threads already.
pub(crate) fn read_here(dir: &Path) -> std::io::Result<Option<String>> {
    match std::fs::read(dir.join(FILE)) {
        Ok(found) => {
            let text = String::from_utf8_lossy(&found);
            Ok(disk_id::read(&text).map(str::to_string))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Write it, as a whole or not at all.
pub(crate) async fn write(dir: &Path, id: &str) -> Result<()> {
    let id = id.to_string();
    on_file_within(dir, LOOK_TAKES, move |dir| {
        use std::io::Write;
        std::fs::create_dir_all(dir)?;
        let draft = dir.join(DRAFT);
        let mut file = std::fs::File::create(&draft)?;
        writeln!(file, "{id}")?;
        file.sync_all()?;
        std::fs::rename(&draft, dir.join(FILE))?;
        Ok(std::fs::File::open(dir)?.sync_all()?)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn what_was_written_is_read_and_anything_else_is_no_id() {
        let all = tempfile::tempdir().unwrap();
        let dir = all.path().join("guest");
        assert_eq!(read(&dir).await.unwrap(), None);
        for id in ["uid.node-a", "another"] {
            write(&dir, id).await.unwrap();
            assert_eq!(read(&dir).await.unwrap().as_deref(), Some(id));
        }
        for broken in [&b""[..], b"\n", b"two words", b"\xff\xfe", &[b'a'; 5000]] {
            std::fs::write(dir.join(FILE), broken).unwrap();
            assert_eq!(read(&dir).await.unwrap(), None, "{broken:?}");
        }
        let files = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(files, 1, "the draft is gone");
    }

    /// Storage that fails says nothing about the disk.
    #[tokio::test]
    async fn one_that_cannot_be_read_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(FILE)).unwrap();
        read(dir.path()).await.unwrap_err();
        write(dir.path(), "uid.node-a").await.unwrap_err();
    }
}
