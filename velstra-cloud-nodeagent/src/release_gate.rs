//! Whether the Cloud Hypervisor on this machine may start a guest, and has
//! something to boot it with.
//!
//! The rules are [`velstra_cloud_wire::hypervisor`]; this is when they are asked.
//! The binary is run again only when the file changed, so asking on every pass
//! costs one `stat`, and an operator who replaces it does not have to restart
//! the agent as well.

use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
};

use velstra_cloud_wire::hypervisor::{Version, check_cloud_hypervisor, check_firmware};

use crate::hostfs::Boot;

/// What tells one binary from the one that replaced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    path: PathBuf,
    device: u64,
    inode: u64,
    size: u64,
    changed: (i64, i64),
}

type Verdict = Result<Version, String>;

pub struct ReleaseGate {
    binary: String,
    known: Mutex<Option<(Stamp, Verdict)>>,
}

impl ReleaseGate {
    pub fn new(binary: &str) -> Self {
        Self {
            binary: binary.to_string(),
            known: Mutex::new(None),
        }
    }

    /// Why no guest may be started with this binary, or `None` if one may.
    pub async fn refusal(&self) -> Option<String> {
        self.verdict().await.err()
    }

    /// The release that guests are started with, when there is one.
    pub async fn accepted(&self) -> Option<Version> {
        self.verdict().await.ok()
    }

    async fn verdict(&self) -> Verdict {
        let Some(stamp) = stamp(&self.binary) else {
            return Err(format!(
                "{} is not on this machine; Cloud Hypervisor {} or later is needed",
                self.binary,
                velstra_cloud_wire::hypervisor::CLOUD_HYPERVISOR_MINIMUM
            ));
        };
        if let Some((seen, verdict)) = self.known.lock().expect("never poisoned").as_ref()
            && *seen == stamp
        {
            return verdict.clone();
        }
        let path = stamp.path.display().to_string();
        let verdict = tokio::task::spawn_blocking(move || check_cloud_hypervisor(&path))
            .await
            .unwrap_or_else(|e| Err(format!("could not check {}: {e}", self.binary)));
        match &verdict {
            Ok(version) => tracing::info!(binary = %self.binary, %version, "hypervisor accepted"),
            Err(why) => tracing::error!(%why, "hypervisor refused; no guest is started with it"),
        }
        *self.known.lock().expect("never poisoned") = Some((stamp, verdict.clone()));
        verdict
    }
}

/// Why no guest can boot with what this machine has for it, or `None` if one can.
pub(crate) fn boot_refusal(boot: &Boot) -> Option<String> {
    let missing = |file: &Path| {
        (!file.is_file()).then(|| {
            format!(
                "{} is not on this machine, and guests are to boot with it",
                file.display()
            )
        })
    };
    match boot {
        Boot::Firmware(Some(place)) => check_firmware(place).err(),
        Boot::Firmware(None) => Some(
            "Cloud Hypervisor has no firmware of its own, and this node agent was given \
             neither one nor a kernel to boot guests with"
                .to_string(),
        ),
        Boot::Kernel { kernel, initrd, .. } => {
            missing(kernel).or_else(|| initrd.as_deref().and_then(missing))
        }
    }
}

pub(crate) fn stamp(binary: &str) -> Option<Stamp> {
    let path = resolve(binary)?;
    let meta = std::fs::metadata(&path).ok()?;
    Some(Stamp {
        path,
        device: meta.dev(),
        inode: meta.ino(),
        size: meta.size(),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

/// A name with a slash is a path; one without is looked up as a shell would.
fn resolve(binary: &str) -> Option<PathBuf> {
    if binary.contains('/') {
        return Some(Path::new(binary).to_path_buf()).filter(|p| p.is_file());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(binary))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that answers `--version` with `said`, and counts being asked.
    ///
    /// Written by a shell and not by this process: a file this process has open
    /// for writing while another test forks cannot be executed.
    fn install(dir: &Path, said: &str) -> String {
        let binary = dir.join("cloud-hypervisor");
        let script = format!(
            "#!/bin/sh\necho asked >> {}\necho '{said}'\n",
            dir.join("asked").display()
        );
        let done = std::process::Command::new("sh")
            .arg("-c")
            .arg("printf '%s' \"$1\" > \"$2.new\" && chmod 755 \"$2.new\" && mv \"$2.new\" \"$2\"")
            .args(["sh", &script, &binary.display().to_string()])
            .status()
            .unwrap();
        assert!(done.success());
        binary.display().to_string()
    }

    fn times_asked(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("asked"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    #[tokio::test]
    async fn an_unchanged_binary_is_asked_once() {
        let dir = tempfile::tempdir().unwrap();
        let gate = ReleaseGate::new(&install(dir.path(), "cloud-hypervisor v54.2"));
        assert_eq!(gate.refusal().await, None);
        assert_eq!(gate.refusal().await, None);
        assert_eq!(times_asked(dir.path()), 1);
    }

    #[tokio::test]
    async fn replacing_the_binary_changes_the_answer_both_ways() {
        let dir = tempfile::tempdir().unwrap();
        let gate = ReleaseGate::new(&install(dir.path(), "cloud-hypervisor v53.1"));
        let why = gate.refusal().await.expect("too old");
        assert!(why.contains("v53.1") && why.contains("v54.2"), "{why}");

        install(dir.path(), "cloud-hypervisor v54.2");
        assert_eq!(gate.refusal().await, None);

        install(dir.path(), "cloud-hypervisor v45.0");
        assert!(gate.refusal().await.is_some());
    }

    #[tokio::test]
    async fn a_machine_without_the_binary_refuses_and_names_it() {
        let gate = ReleaseGate::new("/nowhere/cloud-hypervisor");
        let why = gate.refusal().await.expect("not there");
        assert!(why.contains("/nowhere/cloud-hypervisor"), "{why}");
    }

    #[test]
    fn a_guest_needs_something_to_boot_with() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("there");
        std::fs::write(&there, "bytes").unwrap();
        let missing = dir.path().join("missing");
        let kernel = |kernel: &Path, initrd: Option<&Path>| Boot::Kernel {
            kernel: kernel.into(),
            cmdline: String::new(),
            initrd: initrd.map(Into::into),
        };

        assert_eq!(boot_refusal(&Boot::Firmware(Some(there.clone()))), None);
        assert_eq!(boot_refusal(&kernel(&there, None)), None);
        assert_eq!(boot_refusal(&kernel(&there, Some(&there))), None);

        let nothing = boot_refusal(&Boot::Firmware(None)).expect("nothing named");
        assert!(nothing.contains("no firmware of its own"), "{nothing}");
        for boot in [
            Boot::Firmware(Some(missing.clone())),
            kernel(&missing, None),
            kernel(&there, Some(&missing)),
        ] {
            let why = boot_refusal(&boot).expect("a file that is not there");
            assert!(why.contains(&missing.display().to_string()), "{why}");
        }
    }
}
