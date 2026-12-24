//! The guests' hypervisors as the kernel has them, without asking anybody.
//!
//! A node that has to end its guests may be one on which nothing answers any
//! more: its storage hangs, and with it whatever has a file open there, and
//! systemd waits a minute and a half for a process that does not end. The
//! control groups the guests run in are files in the kernel's memory. They are
//! listed and killed without any of that.

use std::path::{Path, PathBuf};

use crate::{
    host::{HostError, Result},
    hostfs::{Scope, from_unit_slug, unit_slug},
};

const CGROUPS: &str = "/sys/fs/cgroup";

/// Written to, it ends every process of a group at once.
const KILL: &str = "cgroup.kill";

/// The units a guest's hypervisor runs in: started here, or arrived here.
pub const PREFIXES: [&str; 2] = ["velstra-vm-", "velstra-in-"];

/// The control group of the slice that all of them are in.
pub struct GuestCgroups {
    slice: PathBuf,
}

impl GuestCgroups {
    pub fn new(scope: Scope, slice: &str) -> Self {
        let manager = managers_group(scope);
        let manager = manager.trim_start_matches('/');
        let slice = Path::new(CGROUPS).join(manager).join(path_of_slice(slice));
        Self { slice }
    }

    /// Every guest that has a process here.
    pub fn alive(&self) -> Vec<String> {
        self.guests(|_| true)
    }

    /// Those of them that [`Self::kill`] can do nothing about: kernels before 5.14
    /// have no such file, and others may have been built without. So the file is
    /// asked for, and not the version.
    pub fn out_of_reach(&self) -> Vec<String> {
        self.guests(|unit| !unit.join(KILL).exists())
    }

    fn guests(&self, which: impl Fn(&Path) -> bool) -> Vec<String> {
        let Ok(units) = std::fs::read_dir(&self.slice) else {
            // Made with the first guest and removed with the last.
            return Vec::new();
        };
        let mut guests: Vec<String> = units
            .flatten()
            .filter(|unit| has_processes(&unit.path()) && which(&unit.path()))
            .filter_map(|unit| guest_of(&unit.file_name().to_string_lossy()))
            .collect();
        guests.sort();
        guests.dedup();
        guests
    }

    /// SIGKILL to everything this guest has here. Does not wait for the end.
    pub fn kill(&self, instance: &str) -> Result<()> {
        for prefix in PREFIXES {
            let unit = format!("{prefix}{}.service", unit_slug(instance));
            match std::fs::write(self.slice.join(unit).join(KILL), "1") {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(HostError::failed(format!("killing {instance}: {e}"))),
            }
        }
        Ok(())
    }
}

/// Where systemd itself is, which is what all its groups are below.
fn managers_group(scope: Scope) -> String {
    match scope {
        // Not always the root: a container may see the host's tree.
        Scope::System => std::fs::read_to_string("/proc/1/cgroup")
            .ok()
            .and_then(|text| {
                let path = text.lines().find_map(|line| line.strip_prefix("0::"))?;
                Some(path.strip_suffix("/init.scope")?.to_string())
            })
            .unwrap_or_default(),
        Scope::User => {
            use std::os::unix::fs::MetadataExt;
            let uid = std::fs::metadata("/proc/self").map_or(0, |me| me.uid());
            format!("user.slice/user-{uid}.slice/user@{uid}.service")
        }
    }
}

/// `a-b.slice` is in `a.slice`.
fn path_of_slice(slice: &str) -> PathBuf {
    let name = slice.trim_end_matches(".slice");
    name.match_indices('-')
        .map(|(at, _)| &name[..at])
        .chain([name])
        .map(|part| format!("{part}.slice"))
        .collect()
}

fn guest_of(unit: &str) -> Option<String> {
    let unit = unit.strip_suffix(".service")?;
    let slug = PREFIXES
        .iter()
        .find_map(|prefix| unit.strip_prefix(prefix))?;
    Some(from_unit_slug(slug))
}

fn has_processes(group: &Path) -> bool {
    std::fs::read_to_string(group.join("cgroup.events"))
        .is_ok_and(|events| events.lines().any(|line| line == "populated 1"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slice_is_found_where_systemd_puts_it() {
        for (slice, path) in [
            ("velstra-vm.slice", "velstra.slice/velstra-vm.slice"),
            ("guests.slice", "guests.slice"),
            ("a-b-c.slice", "a.slice/a-b.slice/a-b-c.slice"),
        ] {
            assert_eq!(path_of_slice(slice), Path::new(path));
        }
    }

    #[test]
    fn the_guests_with_a_process_are_listed_and_each_is_killed_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let units = GuestCgroups {
            slice: dir.path().to_path_buf(),
        };
        let unit = |name: &str, populated| {
            let unit = dir.path().join(name);
            std::fs::create_dir(&unit).unwrap();
            let events = format!("populated {populated}\nfrozen 0\n");
            std::fs::write(unit.join("cgroup.events"), events).unwrap();
            std::fs::write(unit.join("cgroup.kill"), "").unwrap();
        };
        unit("velstra-vm-projects_p_instances_a.service", 1);
        unit("velstra-in-projects_p_instances_b.service", 1);
        unit("velstra-vm-projects_p_instances_ended.service", 0);
        unit("velstra-send-projects_p_instances_c.service", 1);
        let [a, b] = ["projects/p/instances/a", "projects/p/instances/b"];
        assert_eq!(units.alive(), [a, b]);

        assert!(units.out_of_reach().is_empty());
        let old = "projects/p/instances/old";
        unit("velstra-vm-projects_p_instances_old.service", 1);
        let its = dir
            .path()
            .join("velstra-vm-projects_p_instances_old.service");
        std::fs::remove_file(its.join("cgroup.kill")).unwrap();
        assert_eq!(units.alive(), [a, b, old]);
        assert_eq!(units.out_of_reach(), [old]);

        units.kill(b).unwrap();
        let killed = |name: &str| std::fs::read(dir.path().join(name).join("cgroup.kill")).unwrap();
        assert_eq!(killed("velstra-in-projects_p_instances_b.service"), b"1");
        assert_eq!(killed("velstra-vm-projects_p_instances_a.service"), b"");
        units.kill("projects/p/instances/gone").unwrap();
    }

    /// On a machine that has systemd. The unit ignores SIGTERM, as a hypervisor
    /// that hangs does.
    #[test]
    fn a_real_unit_that_ignores_being_asked_is_gone_at_once() {
        let scope = Scope::User;
        let slice = "velstra-test.slice";
        let guest = format!("projects/p/instances/t{}", std::process::id());
        let unit = format!("velstra-vm-{}", unit_slug(&guest));
        let started = std::process::Command::new("systemd-run")
            .args(["--user", "--collect", "--quiet"])
            .args([format!("--unit={unit}"), format!("--slice={slice}")])
            .args(["--", "sh", "-c", "trap '' TERM; while :; do sleep 1; done"])
            .status();
        if !started.is_ok_and(|status| status.success()) {
            println!("skipping: no systemd for this user");
            return;
        }
        let units = GuestCgroups::new(scope, slice);
        assert_eq!(units.alive(), std::slice::from_ref(&guest));
        units.kill(&guest).unwrap();
        let began = std::time::Instant::now();
        while !units.alive().is_empty() {
            assert!(began.elapsed().as_secs() < 5, "it is still there");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
