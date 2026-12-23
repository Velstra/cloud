//! `systemctl stop` reaches the agents as SIGTERM, and they stop on it.

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

/// Start `program`, wait until it says `up`, send SIGTERM, and require it to say
/// `stopping` and exit 0 — rather than be killed wherever it happened to be.
fn stops_on_sigterm(program: &str, args: &[&str], up: &str) {
    let mut child = Command::new(program)
        .args(args)
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .spawn()
        .expect("the agent starts");
    let (line_in, lines) = mpsc::channel();
    let output = BufReader::new(child.stdout.take().unwrap());
    std::thread::spawn(move || {
        for line in output.lines().map_while(Result::ok) {
            let _ = line_in.send(line);
        }
    });
    let mut said = Vec::new();
    let mut saw = |what: &str| -> bool {
        while let Ok(line) = lines.recv_timeout(Duration::from_secs(20)) {
            let found = line.contains(what);
            said.push(line);
            if found {
                return true;
            }
        }
        false
    };
    let ready = saw(up);
    let sent = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("kill runs");
    let stopping = saw("stopping");
    let status = child.wait().unwrap();
    let said = said.join("\n");
    assert!(ready && sent.success(), "never said {up:?}:\n{said}");
    assert!(stopping, "{status}, without a word about stopping:\n{said}");
    assert_eq!(status.code(), Some(0), "{status}:\n{said}");
}

#[test]
fn the_node_agent_stops_when_systemd_asks_it_to() {
    let state = tempfile::tempdir().unwrap();
    stops_on_sigterm(
        env!("CARGO_BIN_EXE_velstra-cloud-nodeagent"),
        &[
            "--node=n1",
            "--cell=cell-1",
            "--region=eu-central",
            "--vmm=fake",
            "--dhcp=false",
            "--dns=false",
            "--metadata-listen=127.0.0.1:0",
            "--state-dir",
            state.path().to_str().unwrap(),
        ],
        "agent up",
    );
}

#[test]
fn the_pool_agent_stops_when_systemd_asks_it_to() {
    stops_on_sigterm(
        env!("CARGO_BIN_EXE_velstra-cloud-poolagent"),
        &[
            "--pool=p1",
            "--cell=cell-1",
            "--region=eu-central",
            "--backend=fake",
        ],
        "pool agent running",
    );
}
