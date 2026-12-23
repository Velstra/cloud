//! What ends this process: SIGTERM from systemd or a container runtime, or a
//! Ctrl-C from somebody at a terminal.
//!
//! Only the second was listened for, so `systemctl stop` — every planned
//! restart, every package upgrade, every reboot — killed the process where it
//! stood, in the middle of whatever it was
//! writing.

use std::time::Duration;

/// How long work in hand may go on after this process was asked to stop.
///
/// Enough for a pass: a guest being started, a rule set being written, a status
/// on its way to the cell. Not enough for a backup or an image, and nothing is:
/// those took until systemd lost its patience, a minute and a half later, and
/// were killed all the same. What is broken off here is begun again by the next
/// start, exactly as after a power cut.
pub const GRACE: Duration = Duration::from_secs(10);

/// [`asked_to_stop`], and from then on this process ends within `grace`,
/// whatever it is doing.
///
/// The end is not left to the runtime: dropping one waits for every copy it is
/// in the middle of, however long that takes.
pub fn stop_within(grace: Duration) -> impl Future<Output = &'static str> {
    let asked = asked_to_stop();
    let (tell, told) = tokio::sync::oneshot::channel();
    // Its own task, because the loop only looks up between two passes.
    tokio::spawn(async move {
        let signal = asked.await;
        std::thread::spawn(move || {
            std::thread::sleep(grace);
            tracing::warn!(
                signal,
                "stopping in the middle of something; it is begun again at the next start"
            );
            std::process::exit(0);
        });
        let _ = tell.send(signal);
    });
    async move { told.await.unwrap_or("a stop") }
}

/// Listen from this call on; the future resolves, naming the signal, when this
/// process has been asked to stop.
///
/// Not an `async fn`: the handler has to be in place when this returns, not
/// when somebody first polls the answer.
pub fn asked_to_stop() -> impl Future<Output = &'static str> {
    use tokio::signal::unix::{Signal, SignalKind, signal};
    /// When it cannot be listened for, never: that is not a reason to refuse to
    /// run, it means only the other one ends this process politely.
    async fn heard(name: &'static str, on: std::io::Result<Signal>) -> &'static str {
        match on {
            Ok(mut received) => {
                received.recv().await;
            }
            Err(error) => {
                tracing::warn!(%error, "cannot listen for {name}; such a stop will be abrupt");
                std::future::pending::<()>().await;
            }
        }
        name
    }
    let terminate = signal(SignalKind::terminate());
    let interrupt = signal(SignalKind::interrupt());
    async move {
        tokio::select! {
            name = heard("SIGINT", interrupt) => name,
            name = heard("SIGTERM", terminate) => name,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHILD: &str = "VELSTRA_TEST_STOP_CHILD";

    /// The process of [`a_stop_does_not_wait_for_a_copy`]: a loop in the middle
    /// of something that neither ends nor can be cancelled.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_process_in_the_middle_of_a_copy() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let asked = stop_within(Duration::from_millis(500));
        println!("listening");
        let _ = tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(60))).await;
        asked.await;
    }

    #[tokio::test]
    async fn a_stop_does_not_wait_for_a_copy() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("signals::tests::a_process_in_the_middle_of_a_copy")
            .env(CHILD, "1")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        while let Some(line) = lines.next_line().await.unwrap() {
            if line.contains("listening") {
                break;
            }
        }
        let pid = child.id().unwrap().to_string();
        let sent = tokio::process::Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .await
            .unwrap();
        assert!(sent.success());
        let ended = tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .expect("it waited for the copy")
            .unwrap();
        // A stop that was asked for is not a failure for systemd to repair.
        assert!(ended.success(), "{ended:?}");
    }
}
