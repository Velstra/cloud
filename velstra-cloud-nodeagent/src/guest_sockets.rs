//! Where the guests of this machine are spoken to.
//!
//! A guest's VMM listens on a handful of sockets: its monitor, the lines into
//! the guest, the transfer that arrives. They belong to a process, so they
//! belong to the machine the process runs on. The guest's directory does not.
//! It holds the disk, and a cell that moves guests keeps it on storage all of
//! its machines mount.
//!
//! The sockets used to be in that directory. A socket file is visible wherever
//! the directory is and answers only where its process runs, so every machine
//! took the guests of all the others for its own dead ones, and the destination
//! of a migration asked the source's monitor for the receiver it had just
//! started. No move with a shared directory ever began.
//!
//! Guests outlive the agent, so one that was started before has its sockets in
//! the old place until it is next started. There they are believed only on the
//! word of this machine's service manager: see [`crate::hostfs::unit_names`].

use std::{
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use crate::hostfs::{self, Layout, slug};

/// Beside `/run/velstra` and not below it: that one belongs to a unit, and
/// systemd takes it away whenever the unit stops.
pub const DIRECTORY: &str = "/run/velstra-guests";

pub const MONITOR: &str = "qmp.sock";
pub const INCOMING_MONITOR: &str = "incoming-qmp.sock";
pub const MIGRATE: &str = "migrate.sock";
pub const CONSOLE: &str = "console.sock";
pub const VNC: &str = "vnc.sock";
/// Cloud Hypervisor's own monitor.
pub const API: &str = "api.sock";
pub const INCOMING_API: &str = "incoming.sock";
/// Not a socket: what a receiver of this machine listens on, for as long as it
/// does. It is about a process like they are, so it is kept with them.
pub const RECEIVER_URL: &str = "receiver.url";

/// Not a socket either: the guest was being sent away.
pub const SENT: &str = "sent";

/// The sockets that say, by being there, that a VMM was asked for here.
const MONITORS: [&str; 4] = [MONITOR, INCOMING_MONITOR, API, INCOMING_API];

impl Layout {
    /// The directory a guest's sockets are made in.
    pub fn sockets(&self, instance: &str) -> PathBuf {
        match &self.sockets_dir {
            Some(dir) => dir.join(slug(instance)),
            None => self.dir(instance),
        }
    }

    /// Where a VMM started now listens.
    pub fn socket(&self, instance: &str, name: &str) -> PathBuf {
        self.sockets(instance).join(name)
    }

    /// Where a VMM of an earlier agent listens, if that is somewhere else.
    pub fn earlier_socket(&self, instance: &str, name: &str) -> Option<PathBuf> {
        self.sockets_dir
            .is_some()
            .then(|| self.dir(instance).join(name))
    }

    /// The socket `unit` answers on, which is where one started now would,
    /// unless the unit is one that an earlier agent started.
    pub async fn socket_of(&self, instance: &str, name: &str, unit: &str) -> PathBuf {
        let here = self.socket(instance, name);
        if let Some(earlier) = self.earlier_socket(instance, name)
            && !here.exists()
            && hostfs::is_there(&earlier).await
            && hostfs::unit_names(self.scope, unit, &earlier).await != Some(false)
        {
            return earlier;
        }
        here
    }

    /// The line into a guest to attach to. A socket of another machine that is
    /// found this way refuses the connection, which is what a guest that does
    /// not run here should answer.
    pub fn line(&self, instance: &str, name: &str) -> PathBuf {
        let here = self.socket(instance, name);
        match self.earlier_socket(instance, name) {
            Some(earlier) if !here.exists() && earlier.exists() => earlier,
            _ => here,
        }
    }

    /// Root's alone. Whoever reaches a monitor can do anything to the guest,
    /// and whoever reaches its serial line sits at its console.
    pub fn make_sockets_dir(&self, instance: &str) -> io::Result<()> {
        make_private(&self.sockets(instance), self.sockets_dir.is_some())
    }

    /// What a node has to know about its guests while the cell does not answer.
    ///
    /// Kept where the sockets are, for the same reason: `run_dir` can be every
    /// machine's, and its storage can be what does not answer. It outlives the
    /// agent and not the machine, and so do the guests it is about. Named after
    /// the node, because one machine can have several.
    pub fn guests_file(&self, node: &str) -> PathBuf {
        let name = format!("guests-{}.json", slug(node));
        match &self.sockets_dir {
            Some(dir) => dir.join(name),
            // Beside it: what is in it is taken for a guest.
            None => self.run_dir.with_file_name(name),
        }
    }

    /// After the guest's VMMs have ended. A socket file outlives its process,
    /// and one that is left reads as a guest that has died.
    pub fn forget_sockets(&self, instance: &str) {
        if self.sockets_dir.is_some() {
            let _ = std::fs::remove_dir_all(self.sockets(instance));
        } else {
            for name in MONITORS.into_iter().chain([RECEIVER_URL, SENT]) {
                let _ = std::fs::remove_file(self.socket(instance, name));
            }
        }
    }
}

pub(crate) fn make_private(dir: &Path, private: bool) -> io::Result<()> {
    let mode = if private { 0o700 } else { 0o777 };
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(mode)
        .create(dir)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const GUEST: &str = "projects/p1/instances/i1";

    fn layout(name: &str) -> (PathBuf, Layout) {
        let root = std::env::temp_dir().join(format!("velstra-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let layout = Layout {
            run_dir: root.join("shared"),
            sockets_dir: Some(root.join("run/guests")),
            ..Default::default()
        };
        (root, layout)
    }

    #[test]
    fn the_sockets_of_a_guest_are_not_on_the_storage_of_its_disk() {
        let (_, layout) = layout("apart");
        for name in [MONITOR, INCOMING_MONITOR, MIGRATE, CONSOLE, VNC] {
            assert!(!layout.socket(GUEST, name).starts_with(&layout.run_dir));
        }
        assert!(layout.disk(GUEST).starts_with(&layout.run_dir));
    }

    #[test]
    fn what_a_node_knows_about_its_guests_is_its_own() {
        let (_, layout) = layout("known");
        let file = layout.guests_file("node-a");
        assert!(!file.starts_with(&layout.run_dir), "{}", file.display());
        assert_ne!(file, layout.guests_file("node-b"));
        let layout = Layout {
            sockets_dir: None,
            ..layout
        };
        let file = layout.guests_file("node-a");
        assert!(!file.starts_with(&layout.run_dir), "{}", file.display());
        assert_ne!(file, layout.guests_file("node-b"));
    }

    #[test]
    fn nobody_but_the_agent_reaches_them() {
        let (root, layout) = layout("private");
        layout.make_sockets_dir(GUEST).unwrap();
        for dir in [layout.sockets(GUEST), root.join("run/guests")] {
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_guest_started_by_an_earlier_agent_keeps_its_console() {
        let (root, layout) = layout("earlier");
        std::fs::create_dir_all(layout.dir(GUEST)).unwrap();
        layout.make_sockets_dir(GUEST).unwrap();
        let earlier = layout.dir(GUEST).join(CONSOLE);
        std::fs::write(&earlier, b"").unwrap();
        assert_eq!(layout.line(GUEST, CONSOLE), earlier);

        std::fs::write(layout.socket(GUEST, CONSOLE), b"").unwrap();
        assert_eq!(layout.line(GUEST, CONSOLE), layout.socket(GUEST, CONSOLE));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_guest_that_has_ended_leaves_no_socket_and_keeps_its_disk() {
        let (root, layout) = layout("forget");
        std::fs::create_dir_all(layout.dir(GUEST)).unwrap();
        std::fs::write(layout.disk(GUEST), b"disk").unwrap();
        layout.make_sockets_dir(GUEST).unwrap();
        std::fs::write(layout.socket(GUEST, MONITOR), b"").unwrap();
        layout.forget_sockets(GUEST);
        assert!(!layout.sockets(GUEST).exists());
        assert!(layout.disk(GUEST).exists());
        std::fs::remove_dir_all(root).unwrap();
    }
}
