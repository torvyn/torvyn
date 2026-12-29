//! OS signal handling for graceful shutdown.
//!
//! Listens for SIGINT (Ctrl-C) and SIGTERM and triggers the
//! host's graceful shutdown sequence.
//!
//! Behind the `signal` feature flag. Disabled for embedded/library use.

use tracing::info;

/// A signal that asks the process to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSignal {
    /// `SIGINT`: Ctrl-C at the terminal.
    Interrupt,
    /// `SIGTERM`: what a service manager or container runtime sends to stop a
    /// process, some time before it kills one that has not stopped.
    Terminate,
}

impl ShutdownSignal {
    /// The signal's number. A shell reports a process that a signal ended as
    /// exit code 128 plus this.
    #[must_use]
    pub fn number(self) -> i32 {
        match self {
            Self::Interrupt => 2,
            Self::Terminate => 15,
        }
    }
}

impl std::fmt::Display for ShutdownSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Interrupt => "SIGINT",
            Self::Terminate => "SIGTERM",
        })
    }
}

/// The shutdown signals this process receives from the moment it started
/// listening.
///
/// While one of these exists, and after, the signals no longer end the
/// process by themselves. A caller that takes one as a request to stop
/// gracefully should go on listening while it stops: a second signal is how
/// an operator says not to wait.
///
/// # Platform Support
/// - Unix: SIGINT and SIGTERM.
/// - Non-Unix: Ctrl-C only (SIGTERM is not available), heard from the first
///   call to [`recv`](Self::recv).
#[derive(Debug)]
pub struct ShutdownSignals {
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
}

impl ShutdownSignals {
    /// Start listening.
    ///
    /// A signal that arrives after this returns is not lost: the next
    /// [`recv`](Self::recv) returns it, even if nothing was waiting for it
    /// when it came.
    ///
    /// # COLD PATH
    ///
    /// # Errors
    /// Returns the operating system's error if a handler cannot be registered.
    ///
    /// # Panics
    /// Panics if called outside a Tokio runtime with IO enabled.
    pub fn listen() -> std::io::Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};

            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }

        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    /// Wait for the next signal.
    ///
    /// Cancel-safe: a signal is not lost if this is dropped before it returns.
    ///
    /// # COLD PATH — blocks until a signal is received.
    ///
    /// # Panics
    /// On a non-Unix platform, panics if the Ctrl-C handler cannot be
    /// registered.
    pub async fn recv(&mut self) -> ShutdownSignal {
        #[cfg(unix)]
        let received = tokio::select! {
            _ = self.interrupt.recv() => ShutdownSignal::Interrupt,
            _ = self.terminate.recv() => ShutdownSignal::Terminate,
        };

        #[cfg(not(unix))]
        let received = {
            tokio::signal::ctrl_c()
                .await
                .expect("failed to register Ctrl-C handler");
            ShutdownSignal::Interrupt
        };

        info!(signal = %received, "Received shutdown signal");
        received
    }
}

/// Wait for a shutdown signal (SIGINT or SIGTERM).
///
/// Returns when the first signal is received. The caller should
/// initiate graceful shutdown.
///
/// # COLD PATH — blocks until signal is received.
///
/// # Platform Support
/// As [`ShutdownSignals`], which this listens with.
///
/// # Panics
/// Panics if the OS signal handler cannot be registered.
pub async fn wait_for_shutdown_signal() {
    let mut signals = ShutdownSignals::listen().expect("failed to register signal handlers");
    signals.recv().await;
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // A signal is delivered to a whole process, and every test here shares
    // one, so none of these sends any. The CLI's scaffold tests send real
    // ones to a `torvyn run` in a process of its own.

    use super::{ShutdownSignal, ShutdownSignals};

    #[test]
    fn test_shutdown_signals_have_the_numbers_and_names_a_shell_uses() {
        assert_eq!(ShutdownSignal::Interrupt.number(), 2);
        assert_eq!(ShutdownSignal::Terminate.number(), 15);
        assert_eq!(ShutdownSignal::Interrupt.to_string(), "SIGINT");
        assert_eq!(ShutdownSignal::Terminate.to_string(), "SIGTERM");
    }

    #[tokio::test]
    async fn test_listening_waits_until_a_signal_comes() {
        let mut signals = ShutdownSignals::listen().expect("handlers can be registered");
        let waited =
            tokio::time::timeout(std::time::Duration::from_millis(20), signals.recv()).await;
        assert!(waited.is_err(), "no signal was sent, yet got {waited:?}");
    }

    #[test]
    fn test_signal_module_compiles() {
        // Compile-time check: the function exists and has the right signature.
        let _: fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
            || Box::pin(super::wait_for_shutdown_signal());
    }
}
