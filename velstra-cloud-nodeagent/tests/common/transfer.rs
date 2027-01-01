//! A disk transfer whose other side is a directory of this machine.
//!
//! `ssh` and `rsync` are scripts here that do on this machine what they are asked for.

use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use velstra_cloud_nodeagent::disk_transfer::{Config, Peer};

pub fn script(dir: &Path, name: &str, body: &str) {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
}

/// Put both in `PATH`, which is that of the whole process: every test of it has to do so
/// before it starts anything, and only the first may have an effect.
pub fn stand_ins(dir: &Path) {
    // The last argument is the command for the other side.
    script(dir, "ssh", "for last; do :; done\nexec sh -c \"$last\"");
    script(
        dir,
        "rsync",
        "while [ \"$1\" != -- ]; do shift; done\nexec cp \"$2\" \"${3#*:}\"",
    );
    let path = std::env::var("PATH").unwrap_or_default();
    // SAFETY: no test of this process has started anything yet, see above.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", dir.display())) };
}

/// The same for a process with several tests. Each calls it before anything else.
pub fn stand_ins_once() {
    static PUT: std::sync::Once = std::sync::Once::new();
    PUT.call_once(|| {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(env!("CARGO_CRATE_NAME"));
        std::fs::create_dir_all(&dir).unwrap();
        stand_ins(&dir);
    });
}

/// To this node, whose guests are in `run_dir`.
pub fn copies_to(node: &str, run_dir: PathBuf) -> Config {
    let peer = Peer {
        host: "there".into(),
        user: "migration".into(),
        run_dir,
    };
    Config {
        identity_file: "/unused".into(),
        known_hosts_file: "/unused".into(),
        peers: BTreeMap::from([(node.into(), peer)]),
    }
}
