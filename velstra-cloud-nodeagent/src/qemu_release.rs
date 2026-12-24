//! What this machine's QEMU is: its release and the machine types it has.
//!
//! Asked again only when the file changed. An upgrade replaces the binary under
//! a running agent, and what the node reports has to follow it.

use std::sync::Mutex;

use velstra_cloud_model::hypervisor::{NodeHypervisor, board_version};

use crate::release_gate::{Stamp, stamp};

pub struct QemuRelease {
    binary: String,
    known: Mutex<Option<(Stamp, NodeHypervisor)>>,
}

impl QemuRelease {
    pub fn new(binary: &str) -> Self {
        Self {
            binary: binary.to_string(),
            known: Mutex::new(None),
        }
    }

    /// `None` when it is not there or does not answer. That is not kept, so the
    /// next pass asks again.
    pub async fn read(&self) -> Option<NodeHypervisor> {
        let stamp = stamp(&self.binary)?;
        if let Some((seen, known)) = self.known.lock().expect("never poisoned").as_ref()
            && *seen == stamp
        {
            return Some(known.clone());
        }
        let version = release(&self.ask("--version").await?)?;
        let listing = self.ask("-machine help").await?;
        let known = NodeHypervisor {
            version,
            machine_types: machine_types(&listing, false),
            deprecated_machine_types: machine_types(&listing, true),
        };
        tracing::info!(binary = %self.binary, version = %known.version, "hypervisor found");
        *self.known.lock().expect("never poisoned") = Some((stamp, known.clone()));
        Some(known)
    }

    async fn ask(&self, options: &str) -> Option<String> {
        let out = tokio::process::Command::new(&self.binary)
            .args(options.split(' '))
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(ANSWERS_WITHIN, out).await.ok()?.ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// It prints a page and exits.
const ANSWERS_WITHIN: std::time::Duration = std::time::Duration::from_secs(5);

/// `QEMU emulator version 10.0.13 (Debian 1:10.0.13+ds-0+deb13u1)`.
fn release(said: &str) -> Option<String> {
    let (_, rest) = said.lines().next()?.split_once(" version ")?;
    rest.split_whitespace().next().map(str::to_string)
}

/// The machine types guests are started with, out of `-machine help`: those that
/// stay, or those that are marked there because a later release drops them.
fn machine_types(listing: &str, is_deprecated: bool) -> Vec<String> {
    listing
        .lines()
        .filter(|line| line.contains("(deprecated)") == is_deprecated)
        .filter_map(|line| line.split_whitespace().next())
        .filter(|name| board_version(name).is_some())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = "\
Supported machines are:
microvm              microvm (i386)
pc                   Standard PC (i440FX + PIIX, 1996) (alias of pc-i440fx-10.0)
pc-i440fx-10.0       Standard PC (i440FX + PIIX, 1996) (default)
pc-i440fx-9.2        Standard PC (i440FX + PIIX, 1996)
pc-i440fx-4.2        Standard PC (i440FX + PIIX, 1996) (deprecated)
q35                  Standard PC (Q35 + ICH9, 2009) (alias of pc-q35-10.0)
pc-q35-10.0          Standard PC (Q35 + ICH9, 2009)
none                 empty machine
";

    #[test]
    fn the_board_is_listed_in_every_version_there_is() {
        assert_eq!(
            machine_types(LISTING, false),
            ["pc-i440fx-10.0", "pc-i440fx-9.2"].map(String::from)
        );
        assert_eq!(machine_types(LISTING, true), ["pc-i440fx-4.2"]);
    }

    #[test]
    fn the_release_is_the_number_and_not_the_packaging() {
        for (said, version) in [
            (
                "QEMU emulator version 10.0.13 (Debian 1:10.0.13+ds-0+deb13u1)\nCopyright",
                Some("10.0.13"),
            ),
            ("QEMU emulator version 11.1.2\n", Some("11.1.2")),
            ("something else", None),
            ("", None),
        ] {
            assert_eq!(release(said).as_deref(), version, "{said}");
        }
    }

    #[tokio::test]
    async fn a_machine_without_qemu_reports_none() {
        assert_eq!(QemuRelease::new("/nowhere/qemu").read().await, None);
    }
}
