//! `systemctl stop` is a hand-over, not a crash.

use std::{
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

/// Both signals end the process the same way: the lease given back, exit 0.
///
/// The lease is the point. A leader killed without releasing it is, to every
/// other controller, a leader that crashed — so a planned restart cost the cell
/// a whole lease of nobody acting.
#[test]
fn either_signal_gives_up_leadership_before_the_process_ends() {
    for signal in ["TERM", "INT"] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_velstra-cloud-controller"))
            .args(["--store", "memory", "--metrics-addr", "off"])
            .args(["--identity", "stopping-test"])
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .stdout(Stdio::piped())
            .spawn()
            .expect("the controller starts");
        let (line_in, lines) = mpsc::channel();
        let output = BufReader::new(child.stdout.take().unwrap());
        std::thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let _ = line_in.send(line);
            }
        });
        let mut said = Vec::new();
        let mut wait_for = |what: &str| -> Result<(), String> {
            loop {
                match lines.recv_timeout(Duration::from_secs(20)) {
                    Ok(line) => {
                        let found = line.contains(what);
                        said.push(line);
                        if found {
                            return Ok(());
                        }
                    }
                    Err(_) => return Err(format!("never said {what:?}:\n{}", said.join("\n"))),
                }
            }
        };

        let led = wait_for("elected: this process now acts for the cell");
        let sent = Command::new("kill")
            .args([format!("-{signal}"), child.id().to_string()])
            .status()
            .expect("kill runs");
        assert!(sent.success());
        let released = wait_for("released the lease on the way out");
        let status = child.wait().unwrap();
        led.unwrap();
        released.unwrap_or_else(|why| panic!("SIG{signal}: {why}"));
        assert_eq!(status.code(), Some(0), "SIG{signal}: {status}");
    }
}
