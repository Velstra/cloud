//! Ask a program of this machine one short question.

use std::{
    io::Write,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};

/// How long an answer may take. Each of them is a line or two.
const TIMEOUT: Duration = Duration::from_secs(5);
const INTERVAL: Duration = Duration::from_millis(10);

/// Run `binary` with `args` and give it `input`, which has to fit into a pipe.
/// The error is a sentence for an operator.
pub(crate) fn run(binary: &str, args: &[&str], input: &str) -> Result<Output, String> {
    let asked = format!("{binary} {}", args.join(" "));
    let failed = |e: std::io::Error| format!("could not run `{asked}`: {e}");
    let mut child = Command::new(binary)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)?;
    if let Some(mut stdin) = child.stdin.take() {
        // One that does not read it says so with its status.
        let _ = stdin.write_all(input.as_bytes());
    }
    let deadline = Instant::now() + TIMEOUT;
    while child.try_wait().map_err(failed)?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "`{asked}` did not finish within {} seconds",
                TIMEOUT.as_secs()
            ));
        }
        std::thread::sleep(INTERVAL);
    }
    child.wait_with_output().map_err(failed)
}
