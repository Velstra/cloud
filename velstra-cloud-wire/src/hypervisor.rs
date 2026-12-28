//! Which Cloud Hypervisor this platform starts guests with.
//!
//! One answer, asked by the node agent before it starts a guest and by
//! `velstra-cloud-node setup` before it writes a seed. The Debian package asks
//! it too, before an upgrade, from `nix/debian-preinst.sh`; that one is a shell
//! script because nothing of the new package is on the machine yet, and a test
//! there holds its number to this one.

use std::{fmt, path::Path};

use crate::probe;

/// The oldest release a guest is started with, and the one that is shipped.
pub const CLOUD_HYPERVISOR_MINIMUM: Version = Version {
    major: 54,
    minor: 2,
};

/// Later than the minimum and refused all the same. The next one after it counts
/// again.
pub const CLOUD_HYPERVISOR_REFUSED: Version = Version {
    major: 55,
    minor: 0,
};

/// Where a node has the firmware that Cloud Hypervisor boots guests with.
///
/// The same place on every machine, also on NixOS. A guest takes the path along
/// when it is moved, and the hypervisor opens the file again whenever the guest
/// reboots.
pub const CLOUD_HYPERVISOR_FIRMWARE: &str = "/usr/share/cloud-hypervisor/CLOUDHV.fd";

/// The line of the seed that names another place.
pub const CLOUD_HYPERVISOR_FIRMWARE_KEY: &str = "VELSTRA_CLOUD_HYPERVISOR_FIRMWARE";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}.{}", self.major, self.minor)
    }
}

/// Run `binary --version` and judge the answer.
///
/// The error is a sentence for an operator. A binary that is missing, does not
/// answer or answers something else is refused like an old one: nobody can say
/// what it would do with a guest.
pub fn check_cloud_hypervisor(binary: &str) -> Result<Version, String> {
    judge(&ask(binary)?).map_err(|why| format!("{binary}: {why}"))
}

/// Whether there is a firmware at `place`. The error is a sentence for an operator.
pub fn check_firmware(place: &Path) -> Result<(), String> {
    match std::fs::metadata(place) {
        Ok(file) if file.is_file() && file.len() > 0 => Ok(()),
        _ => Err(format!(
            "{} is no firmware, and Cloud Hypervisor has none of its own to boot a guest with; \
             docs/install.md says where to get one",
            place.display()
        )),
    }
}

fn ask(binary: &str) -> Result<String, String> {
    let output = probe::run(binary, &["--version"], "")?;
    if !output.status.success() {
        return Err(format!("`{binary} --version` failed: {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Judge what `cloud-hypervisor --version` said.
pub fn judge(said: &str) -> Result<Version, String> {
    let first = said.lines().next().unwrap_or_default().trim();
    let Some(version) = parse(first) else {
        return Err(format!(
            "`{first}` does not name a Cloud Hypervisor release; \
             {CLOUD_HYPERVISOR_MINIMUM} or later is needed"
        ));
    };
    if version < CLOUD_HYPERVISOR_MINIMUM {
        return Err(format!(
            "Cloud Hypervisor {version} has known holes between guest and host; \
             {CLOUD_HYPERVISOR_MINIMUM} or later is needed"
        ));
    }
    if version == CLOUD_HYPERVISOR_REFUSED {
        return Err(format!(
            "Cloud Hypervisor {version} is not supported; use {CLOUD_HYPERVISOR_MINIMUM}, or a \
             release after {version}"
        ));
    }
    Ok(version)
}

/// `cloud-hypervisor v54.2`, with or without the `v` and a third number.
///
/// Anything after the numbers makes it unknown. A build between two releases
/// says `v54.2-31-gabc123`, and which fixes that one has is not in its name.
fn parse(line: &str) -> Option<Version> {
    let named = line.strip_prefix("cloud-hypervisor ")?.trim();
    let numbers = named
        .strip_prefix('v')
        .unwrap_or(named)
        .split('.')
        .map(|n| n.parse::<u32>().ok())
        .collect::<Option<Vec<u32>>>()?;
    match numbers[..] {
        [major, minor] | [major, minor, _] => Some(Version { major, minor }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_release_from_the_minimum_on_is_accepted() {
        for said in [
            "cloud-hypervisor v54.2\n",
            "cloud-hypervisor v54.2\nMigration Protocol Versions: 0\n",
            "cloud-hypervisor v54.10",
            "cloud-hypervisor v55.1",
            "cloud-hypervisor 54.2.0",
            "cloud-hypervisor v100.0",
        ] {
            assert!(judge(said).is_ok(), "{said:?}: {:?}", judge(said));
        }
    }

    #[test]
    fn an_older_release_is_refused_and_the_sentence_says_what_is_needed() {
        for said in [
            "cloud-hypervisor v54.1",
            "cloud-hypervisor v53.1",
            "cloud-hypervisor v50.0",
            "cloud-hypervisor 45.0.0",
            "cloud-hypervisor v9.9",
        ] {
            let why = judge(said).expect_err(said);
            assert!(why.contains("v54.2 or later"), "{why}");
        }
    }

    #[test]
    fn the_one_release_after_it_that_is_not_supported_is_refused() {
        for said in ["cloud-hypervisor v55.0", "cloud-hypervisor 55.0.0"] {
            let why = judge(said).expect_err(said);
            assert!(why.contains("v55.0 is not supported"), "{why}");
            assert!(why.contains("use v54.2"), "{why}");
        }
    }

    #[test]
    fn an_unknown_version_is_refused_like_an_old_one() {
        for said in [
            "",
            "cloud-hypervisor",
            "cloud-hypervisor unknown",
            "cloud-hypervisor v55",
            "cloud-hypervisor v55.x",
            "cloud-hypervisor v54.2-31-gabc123",
            "cloud-hypervisor v55.0-dirty",
            "cloud-hypervisor v55.0.0.1",
            "QEMU emulator version 99.0",
        ] {
            let why = judge(said).expect_err(said);
            assert!(why.contains("does not name"), "{why}");
        }
    }

    #[test]
    fn a_binary_that_is_missing_or_is_something_else_is_refused_by_name() {
        let missing = check_cloud_hypervisor("/nowhere/cloud-hypervisor").unwrap_err();
        assert!(missing.contains("/nowhere/cloud-hypervisor"), "{missing}");
        let other = check_cloud_hypervisor("echo").unwrap_err();
        assert!(other.contains("does not name"), "{other}");
        let failing = check_cloud_hypervisor("false").unwrap_err();
        assert!(failing.contains("failed"), "{failing}");
    }

    #[test]
    fn firmware_is_a_file_with_something_in_it() {
        let dir = std::env::temp_dir().join(format!("velstra-firmware-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let place = dir.join("CLOUDHV.fd");

        for (what, make) in [("missing", false), ("empty", true)] {
            if make {
                std::fs::write(&place, "").unwrap();
            }
            let why = check_firmware(&place).expect_err(what);
            assert!(why.contains(&place.display().to_string()), "{why}");
            assert!(why.contains("docs/install.md"), "{why}");
        }
        assert!(check_firmware(&dir).is_err(), "a directory");

        std::fs::write(&place, "bytes").unwrap();
        assert_eq!(check_firmware(&place), Ok(()));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
