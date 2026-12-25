//! Which Cloud Hypervisor this platform starts guests with.
//!
//! One answer, asked by the node agent before it starts a guest and by
//! `velstra-cloud-node setup` before it writes a seed. The Debian package asks
//! it too, before an upgrade, from `nix/debian-preinst.sh`; that one is a shell
//! script because nothing of the new package is on the machine yet, and a test
//! there holds its number to this one.

use std::{
    fmt,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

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

/// How long `--version` may take. It prints one line and exits.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_INTERVAL: Duration = Duration::from_millis(10);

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

fn ask(binary: &str) -> Result<String, String> {
    let failed = |e: std::io::Error| format!("could not run `{binary} --version`: {e}");
    let mut child = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(failed)?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    while child.try_wait().map_err(failed)?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "`{binary} --version` did not finish within {} seconds",
                PROBE_TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(PROBE_INTERVAL);
    }
    let output = child.wait_with_output().map_err(failed)?;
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
}
