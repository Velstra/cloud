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
    use tokio::signal::unix::{SignalKind, signal};
    let terminate = signal(SignalKind::terminate());
    async move {
        let terminate = async {
            match terminate {
                Ok(mut received) => {
                    received.recv().await;
                }
                // Not a reason to refuse to run: it means only Ctrl-C ends this
                // process politely, which is what every version before did.
                Err(error) => {
                    tracing::warn!(%error, "cannot listen for SIGTERM; a stop will be abrupt");
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            () = terminate => "SIGTERM",
        }
    }
}
