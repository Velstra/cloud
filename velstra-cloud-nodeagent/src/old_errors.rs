//! What a machine still has to say about a disk whose last guest is gone.
//!
//! A write can fail after the VMM that made it was ended, for example because
//! the machine was cut off from its storage and lost its lock on the file. The
//! kernel keeps that for whoever syncs the file next. A VMM takes it for a disk
//! that has just failed and fails every write from then on, and its guest makes
//! its filesystem read-only. So it is heard here, before a VMM opens the disk.

use std::{fs::File, io, path::Path};

use tracing::warn;

use crate::{
    file_calls::on_file,
    host::{HostError, Result},
};

/// Hear what is left of an earlier guest about the disk at `place`. An error if
/// the disk cannot be synced now.
///
/// Only once no VMM of that guest is left on this machine: what one writes after
/// this is not known yet.
pub async fn hear(place: &str) -> Result<()> {
    // A VMM that is its own client of the storage keeps nothing in this kernel.
    if !place.starts_with('/') {
        return Ok(());
    }
    let old = on_file(Path::new(place), |disk| {
        let file = match File::open(disk) {
            Ok(file) => file,
            // The VMM says that better.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(cannot(disk, &e)),
        };
        left_over(|| file.sync_all()).map_err(|e| cannot(disk, &e))
    })
    .await?;
    if let Some(old) = old {
        warn!(disk = place, %old,
            "the last writes of an earlier guest to this disk failed on this machine; its next \
             guest begins with what is stored");
    }
    Ok(())
}

fn cannot(disk: &Path, why: &io::Error) -> HostError {
    HostError::failed(format!(
        "{} cannot be synced, so no guest is given it: {why}",
        disk.display()
    ))
}

/// The error that is told once, if there is one. The kernel forgets it with
/// that, so one that is told again is about the disk as it is now.
fn left_over(mut sync: impl FnMut() -> io::Result<()>) -> io::Result<Option<io::Error>> {
    match sync() {
        Ok(()) => Ok(None),
        Err(old) => sync().map(|()| Some(old)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failing(times: usize) -> impl FnMut() -> io::Result<()> {
        let mut told = 0;
        move || {
            told += 1;
            match told <= times {
                true => Err(io::Error::from_raw_os_error(5)),
                false => Ok(()),
            }
        }
    }

    #[test]
    fn an_error_that_is_told_once_is_old_and_one_that_stays_is_not() {
        assert!(left_over(failing(0)).unwrap().is_none());
        let old = left_over(failing(1)).unwrap().expect("it is told");
        assert_eq!(old.raw_os_error(), Some(5));
        assert!(left_over(failing(2)).is_err());
    }

    #[tokio::test]
    async fn a_disk_is_left_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("root.raw");
        std::fs::write(&disk, b"what the guest wrote").unwrap();
        hear(disk.to_str().unwrap()).await.unwrap();
        assert_eq!(std::fs::read(&disk).unwrap(), b"what the guest wrote");

        // Neither is a reason to keep a guest from starting.
        let none = dir.path().join("none").display().to_string();
        hear(&none).await.unwrap();
        hear("rbd:velstra-volumes/root-1").await.unwrap();
    }
}
