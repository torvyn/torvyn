//! What a host shutdown did to the flows that were running.
//!
//! The shutdown itself is [`TorvynHost::shutdown`](crate::TorvynHost::shutdown).

use torvyn_reactor::ShutdownResult;

// ---------------------------------------------------------------------------
// ShutdownOutcome
// ---------------------------------------------------------------------------

/// How the flows that were running when the host shut down ended, each
/// counted once.
///
/// A flow that had ended before the shutdown began is not counted.
/// [`TorvynHost::flow_outcome`](crate::TorvynHost::flow_outcome) says how any
/// one flow ended, and why.
///
/// # Examples
/// ```
/// use torvyn_host::ShutdownOutcome;
///
/// let outcome = ShutdownOutcome {
///     completed: 3,
///     cancelled: 1,
///     failed: 1,
///     timed_out: 0,
/// };
/// assert_eq!(outcome.total(), 5);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownOutcome {
    /// Flows whose sources finished before the shutdown reached them, and
    /// that then completed.
    pub completed: usize,

    /// Flows that stopped as they were asked to.
    pub cancelled: usize,

    /// Flows that failed, whether before the shutdown reached them or as they
    /// stopped.
    pub failed: usize,

    /// Flows that did not stop within the timeout and were force-terminated.
    ///
    /// Always zero in an outcome [`TorvynHost::shutdown`] returns: it reports
    /// these as [`HostError::ShutdownTimeout`].
    ///
    /// [`TorvynHost::shutdown`]: crate::TorvynHost::shutdown
    /// [`HostError::ShutdownTimeout`]: crate::HostError::ShutdownTimeout
    pub timed_out: usize,
}

impl ShutdownOutcome {
    /// Returns the total number of flows affected.
    #[must_use]
    pub fn total(&self) -> usize {
        self.completed + self.cancelled + self.failed + self.timed_out
    }

    /// Returns an outcome for when the host was already stopped.
    #[must_use]
    pub fn already_stopped() -> Self {
        Self {
            completed: 0,
            cancelled: 0,
            failed: 0,
            timed_out: 0,
        }
    }
}

impl From<ShutdownResult> for ShutdownOutcome {
    fn from(result: ShutdownResult) -> Self {
        Self {
            completed: result.completed,
            cancelled: result.cancelled,
            failed: result.failed,
            timed_out: result.timed_out,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shutdown_outcome_total_counts_every_ending() {
        let outcome = ShutdownOutcome {
            completed: 3,
            cancelled: 1,
            failed: 4,
            timed_out: 2,
        };
        assert_eq!(outcome.total(), 10);
    }

    #[test]
    fn test_shutdown_outcome_already_stopped() {
        let outcome = ShutdownOutcome::already_stopped();
        assert_eq!(outcome.total(), 0);
    }

    #[test]
    fn test_shutdown_outcome_carries_each_of_the_reactors_counts() {
        let outcome = ShutdownOutcome::from(ShutdownResult {
            completed: 1,
            cancelled: 2,
            failed: 3,
            timed_out: 4,
        });
        assert_eq!(
            outcome,
            ShutdownOutcome {
                completed: 1,
                cancelled: 2,
                failed: 3,
                timed_out: 4,
            }
        );
    }
}
