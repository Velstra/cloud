//! What ends this process: SIGTERM from systemd or a container runtime, or a
//! Ctrl-C from somebody at a terminal.
//!
//! Only the second was listened for, so `systemctl stop` — every planned
//! restart, every package upgrade, every reboot — killed the process where it
//! stood, and a leader that dies without releasing its lease leaves
//! the cell without a controller until the lease runs out.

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
