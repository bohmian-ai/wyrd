//! Shutdown signal watcher.
//!
//! - [`signal_watcher`] — parks until SIGINT or SIGTERM arrives (or the token
//!   is already cancelled), then cancels a shared [`CancellationToken`].

use std::future::Future;

use tokio_util::sync::CancellationToken;

/// Wait for SIGINT or SIGTERM and cancel the shared shutdown token.
///
/// The handlers are installed by this call, before the returned future is
/// first polled, so a signal arriving in between is not lost and does not kill
/// the process. The future parks until one of the two OS signals arrives **or** `shutdown` is already
/// cancelled (e.g. by a failing transport), then cancels the token and returns.
/// The cancellation-aware arm lets the supervisor drain this task immediately
/// on failure-triggered shutdown rather than waiting out the full drain budget.
///
/// # Panics
/// Panics outside a Tokio runtime, or when a handler cannot be installed.
pub fn signal_watcher(shutdown: CancellationToken) -> impl Future<Output = ()> {
    let signal = os_signal();
    async move {
        tokio::select! {
            () = signal => shutdown.cancel(),
            () = shutdown.cancelled() => {}
        }
    }
}

/// Installs the signal handlers and returns a future of the first signal.
///
/// # Panics
/// Panics outside a Tokio runtime, or when a handler cannot be installed.
fn os_signal() -> impl Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigint =
            signal(SignalKind::interrupt()).expect("SIGINT handler installation is an invariant");
        let mut sigterm =
            signal(SignalKind::terminate()).expect("SIGTERM handler installation is an invariant");

        async move {
            tokio::select! {
                _ = sigint.recv() => {
                    tracing::info!("SIGINT received; initiating shutdown");
                }
                _ = sigterm.recv() => {
                    tracing::info!("SIGTERM received; initiating shutdown");
                }
            }
        }
    }

    #[cfg(not(unix))]
    async {
        let _ = tokio::signal::ctrl_c().await;
        tracing::info!("shutdown signal received; initiating shutdown");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn signal_watcher_returns_on_cancel() {
        let token = CancellationToken::new();
        let token_clone = token.clone();

        let handle = tokio::spawn(signal_watcher(token_clone));

        // Cancel the token — signal_watcher should return promptly.
        token.cancel();

        tokio::time::timeout(std::time::Duration::from_millis(200), handle)
            .await
            .expect("signal_watcher did not return within 200ms after cancel")
            .expect("signal_watcher task panicked");
    }
}
