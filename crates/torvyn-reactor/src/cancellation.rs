//! Flow cancellation with reason tracking.
//!
//! Per Doc 04 §6.2 and DI-10: implements a cancellation token using
//! `Arc<AtomicBool>` + `tokio::sync::Notify` with an
//! `Arc<OnceLock<CancellationReason>>` to carry the reason.
//!
//! The first reason recorded is kept, with one exception: a flow stopping
//! without failing can still fail on its way out — a component can fail as
//! the flow drains, or a sink be unable to flush — and
//! [`FlowCancellation::escalate`] records that failure in place of the
//! graceful reason.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::Notify;
use torvyn_types::{ComponentId, ProcessError};

// ---------------------------------------------------------------------------
// CancellationReason
// ---------------------------------------------------------------------------

/// The reason a flow was cancelled.
///
/// Per Doc 04 §6.1: cancellation sources include operator commands,
/// downstream errors, timeouts, resource exhaustion, and upstream completion.
#[derive(Clone, Debug, PartialEq)]
pub enum CancellationReason {
    /// Operator or API requested cancellation.
    OperatorRequest,
    /// Flow exceeded its wall-clock deadline.
    Timeout {
        /// The elapsed time when the timeout occurred.
        elapsed: Duration,
    },
    /// A component returned a fatal error.
    DownstreamError {
        /// The component that errored.
        component: ComponentId,
        /// The error that occurred.
        error: ProcessError,
    },
    /// The flow's resource budget was exhausted.
    ResourceExhaustion {
        /// Details about the exhaustion.
        detail: String,
    },
    /// An element was produced for a stream whose queue was full, and the
    /// stream's policy makes that a failure ([`BackpressurePolicy::Error`]).
    ///
    /// [`BackpressurePolicy::Error`]: torvyn_types::BackpressurePolicy::Error
    QueueOverflow {
        /// The component that produced the element.
        producer: ComponentId,
        /// The component that had fallen behind.
        consumer: ComponentId,
        /// How many elements the queue between them holds.
        capacity: usize,
    },
    /// The source signaled completion (graceful).
    SourceComplete,
    /// The flow was told to stop, and could not deliver everything it had in
    /// flight within its drain timeout. What was left was discarded.
    ///
    /// Its sinks were completed all the same, so what they did receive was
    /// flushed.
    DrainTimeout {
        /// How long the flow had to deliver what was in flight.
        timeout: Duration,
        /// How many queued elements were discarded. An element queued on two
        /// branches counts on each.
        discarded: usize,
    },
    /// The reactor was shutting down, and the flow had not stopped by the time
    /// it allowed, so its task was aborted.
    ///
    /// What the flow had in flight was dropped where it was: its sinks were
    /// not all completed, nor its components all torn down.
    ShutdownTimeout {
        /// How long the flow was given to stop.
        timeout: Duration,
    },
}

impl std::fmt::Display for CancellationReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CancellationReason::OperatorRequest => write!(f, "operator request"),
            CancellationReason::Timeout { elapsed } => {
                write!(f, "timeout after {elapsed:?}")
            }
            CancellationReason::DownstreamError { component, error } => {
                write!(f, "error in {component}: {error}")
            }
            CancellationReason::ResourceExhaustion { detail } => {
                write!(f, "resource exhaustion: {detail}")
            }
            CancellationReason::QueueOverflow {
                producer,
                consumer,
                capacity,
            } => {
                write!(
                    f,
                    "{producer} produced an element for {consumer} while the queue between \
                     them was full ({capacity} elements), and its backpressure policy is \
                     `error`"
                )
            }
            CancellationReason::SourceComplete => write!(f, "source completed"),
            CancellationReason::DrainTimeout { timeout, discarded } => {
                write!(
                    f,
                    "{discarded} element(s) in flight could not be delivered within \
                     {timeout:?} of it being told to stop, and were discarded"
                )
            }
            CancellationReason::ShutdownTimeout { timeout } => {
                write!(
                    f,
                    "it had not stopped {timeout:?} after shutdown began, and was aborted"
                )
            }
        }
    }
}

impl CancellationReason {
    /// Whether this reason is a failure, rather than one of the two ways a
    /// flow ends without failing: its sources completed, or it was asked to
    /// stop.
    ///
    /// A flow that ends for a failure terminates `Failed`; the other two end
    /// it `Completed` and `Cancelled`.
    #[must_use]
    pub fn is_failure(&self) -> bool {
        !matches!(self, Self::SourceComplete | Self::OperatorRequest)
    }
}

// ---------------------------------------------------------------------------
// FlowCancellation
// ---------------------------------------------------------------------------

/// Shared inner state for the cancellation token.
struct CancellationInner {
    /// Whether the token has been cancelled.
    cancelled: AtomicBool,
    /// Notify waiters when cancellation occurs.
    notify: Notify,
    /// The reason for cancellation (set once).
    reason: OnceLock<CancellationReason>,
    /// A failure that ended the flow after it had begun stopping without
    /// failing (set once, and only over a graceful `reason`).
    escalation: OnceLock<CancellationReason>,
}

/// Cancellation token for a flow, with reason tracking.
///
/// Per Doc 04 §6.2: combines an `AtomicBool` + `Notify` with
/// `OnceLock<CancellationReason>`.
///
/// # Invariants
/// - `cancel()` can be called multiple times; only the first reason is recorded.
/// - `escalate()` replaces a graceful first reason with a failure, once. A
///   failure is never replaced.
/// - `is_cancelled()` is safe to call from any task.
#[derive(Clone)]
pub struct FlowCancellation {
    inner: Arc<CancellationInner>,
}

impl FlowCancellation {
    /// Create a new `FlowCancellation`.
    ///
    /// # COLD PATH — called once per flow.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(CancellationInner {
                cancelled: AtomicBool::new(false),
                notify: Notify::new(),
                reason: OnceLock::new(),
                escalation: OnceLock::new(),
            }),
        }
    }

    /// Cancel the flow with the given reason.
    ///
    /// Only the first reason is recorded; subsequent calls are ignored.
    ///
    /// # WARM PATH — called at most once per flow (logically).
    pub fn cancel(&self, reason: CancellationReason) {
        let _ = self.inner.reason.set(reason);
        self.inner.cancelled.store(true, Ordering::Release);
        self.inner.notify.notify_waiters();
    }

    /// Record a failure that ended a flow which was already stopping without
    /// failing.
    ///
    /// A flow stopping because its sources completed, or because it was asked
    /// to, still has work to do on the way out: it delivers what is still in
    /// flight, and its sinks flush what they have buffered. Either can fail.
    /// When one does, the failure is how the flow ended, and
    /// [`reason`](Self::reason) reports it in place of the graceful reason. A
    /// failure already recorded is kept — it is the root cause, and anything
    /// after it a consequence — and so is the first escalation.
    ///
    /// On a token not yet cancelled, and for a `reason` that is not a failure,
    /// this is [`cancel`](Self::cancel).
    ///
    /// # COLD PATH — called only while a flow ends.
    pub fn escalate(&self, reason: CancellationReason) {
        if !reason.is_failure() {
            self.cancel(reason);
            return;
        }
        if let Err(failure) = self.inner.reason.set(reason) {
            let graceful = self
                .inner
                .reason
                .get()
                .is_some_and(|recorded| !recorded.is_failure());
            if graceful {
                let _ = self.inner.escalation.set(failure);
            }
        }
        self.inner.cancelled.store(true, Ordering::Release);
        self.inner.notify.notify_waiters();
    }

    /// Returns `true` if the flow has been cancelled.
    ///
    /// # HOT PATH — checked at the top of every flow driver iteration.
    #[inline]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Returns the cancellation reason, if cancelled: the first reason
    /// recorded, or the failure that [`escalate`](Self::escalate) recorded
    /// over it.
    pub fn reason(&self) -> Option<&CancellationReason> {
        self.inner
            .escalation
            .get()
            .or_else(|| self.inner.reason.get())
    }

    /// Returns a future that completes when the token is cancelled.
    /// Used in `select!` within the flow driver.
    pub async fn cancelled(&self) {
        // Fast path: already cancelled.
        if self.is_cancelled() {
            return;
        }
        // Slow path: wait for notification.
        loop {
            let notified = self.inner.notify.notified();
            // Re-check after registering the waiter to avoid races.
            if self.is_cancelled() {
                return;
            }
            notified.await;
            if self.is_cancelled() {
                return;
            }
        }
    }
}

impl Default for FlowCancellation {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for FlowCancellation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlowCancellation")
            .field("is_cancelled", &self.is_cancelled())
            .field("reason", &self.reason())
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_flow_cancellation_initial_state() {
        let cancel = FlowCancellation::new();
        assert!(!cancel.is_cancelled());
        assert!(cancel.reason().is_none());
    }

    #[test]
    fn test_flow_cancellation_cancel() {
        let cancel = FlowCancellation::new();
        cancel.cancel(CancellationReason::OperatorRequest);
        assert!(cancel.is_cancelled());
        assert!(matches!(
            cancel.reason(),
            Some(CancellationReason::OperatorRequest)
        ));
    }

    #[test]
    fn test_flow_cancellation_first_reason_wins() {
        let cancel = FlowCancellation::new();
        cancel.cancel(CancellationReason::OperatorRequest);
        cancel.cancel(CancellationReason::Timeout {
            elapsed: Duration::from_secs(30),
        });
        // First reason wins.
        assert!(matches!(
            cancel.reason(),
            Some(CancellationReason::OperatorRequest)
        ));
    }

    #[test]
    fn test_flow_cancellation_clone_shares_state() {
        let cancel1 = FlowCancellation::new();
        let cancel2 = cancel1.clone();
        cancel1.cancel(CancellationReason::OperatorRequest);
        assert!(cancel2.is_cancelled());
        assert!(cancel2.reason().is_some());
    }

    #[test]
    fn test_cancellation_reason_display() {
        assert!(format!("{}", CancellationReason::OperatorRequest).contains("operator"));
        assert!(format!(
            "{}",
            CancellationReason::Timeout {
                elapsed: Duration::from_secs(5)
            }
        )
        .contains("timeout"));
        assert!(format!("{}", CancellationReason::SourceComplete).contains("source"));
        let aborted = CancellationReason::ShutdownTimeout {
            timeout: Duration::from_secs(30),
        }
        .to_string();
        assert!(
            aborted.contains("30s") && aborted.contains("aborted"),
            "{aborted}"
        );
        let undelivered = CancellationReason::DrainTimeout {
            timeout: Duration::from_secs(5),
            discarded: 12,
        }
        .to_string();
        assert!(
            undelivered.contains("12 element(s)") && undelivered.contains("5s"),
            "{undelivered}"
        );
        let overflow = overflow().to_string();
        for part in ["component-1", "component-2", "full", "16", "`error`"] {
            assert!(overflow.contains(part), "{overflow:?} should say {part:?}");
        }
    }

    #[tokio::test]
    async fn test_flow_cancellation_async_cancelled() {
        let cancel = FlowCancellation::new();
        let cancel2 = cancel.clone();

        let handle = tokio::spawn(async move {
            cancel2.cancelled().await;
            true
        });

        cancel.cancel(CancellationReason::OperatorRequest);
        let result = handle.await.unwrap();
        assert!(result);
    }

    fn overflow() -> CancellationReason {
        CancellationReason::QueueOverflow {
            producer: ComponentId::new(1),
            consumer: ComponentId::new(2),
            capacity: 16,
        }
    }

    fn sink_failure() -> CancellationReason {
        CancellationReason::DownstreamError {
            component: ComponentId::new(3),
            error: ProcessError::Internal("could not flush".into()),
        }
    }

    #[test]
    fn test_only_completion_and_operator_requests_are_not_failures() {
        assert!(!CancellationReason::SourceComplete.is_failure());
        assert!(!CancellationReason::OperatorRequest.is_failure());
        assert!(CancellationReason::Timeout {
            elapsed: Duration::from_secs(1)
        }
        .is_failure());
        assert!(sink_failure().is_failure());
        assert!(overflow().is_failure());
        assert!(CancellationReason::ResourceExhaustion {
            detail: "fuel".into()
        }
        .is_failure());
        assert!(CancellationReason::ShutdownTimeout {
            timeout: Duration::from_secs(30)
        }
        .is_failure());
        assert!(CancellationReason::DrainTimeout {
            timeout: Duration::from_secs(5),
            discarded: 1,
        }
        .is_failure());
    }

    /// A flow whose sources completed, and whose sink then failed to flush,
    /// ended in that failure.
    #[test]
    fn test_escalate_replaces_source_completion() {
        let cancel = FlowCancellation::new();
        cancel.cancel(CancellationReason::SourceComplete);
        cancel.escalate(sink_failure());
        assert_eq!(cancel.reason(), Some(&sink_failure()));
        assert!(cancel.is_cancelled());
    }

    #[test]
    fn test_escalate_replaces_an_operator_request() {
        let cancel = FlowCancellation::new();
        cancel.cancel(CancellationReason::OperatorRequest);
        cancel.escalate(sink_failure());
        assert_eq!(cancel.reason(), Some(&sink_failure()));
    }

    /// The first failure is the root cause; a later one is its consequence.
    #[test]
    fn test_escalate_keeps_a_failure_already_recorded() {
        let root = CancellationReason::Timeout {
            elapsed: Duration::from_secs(2),
        };
        let cancel = FlowCancellation::new();
        cancel.cancel(root.clone());
        cancel.escalate(sink_failure());
        assert_eq!(cancel.reason(), Some(&root));
    }

    #[test]
    fn test_only_the_first_escalation_is_kept() {
        let second = CancellationReason::ResourceExhaustion {
            detail: "fuel".into(),
        };
        let cancel = FlowCancellation::new();
        cancel.cancel(CancellationReason::SourceComplete);
        cancel.escalate(sink_failure());
        cancel.escalate(second);
        assert_eq!(cancel.reason(), Some(&sink_failure()));
    }

    #[test]
    fn test_escalate_on_an_uncancelled_token_cancels_it() {
        let cancel = FlowCancellation::new();
        cancel.escalate(sink_failure());
        assert!(cancel.is_cancelled());
        assert_eq!(cancel.reason(), Some(&sink_failure()));
    }

    /// Escalating with a reason that is not a failure is an ordinary cancel:
    /// it cannot displace the reason already recorded.
    #[test]
    fn test_escalate_with_a_graceful_reason_does_not_replace_anything() {
        let cancel = FlowCancellation::new();
        cancel.cancel(CancellationReason::SourceComplete);
        cancel.escalate(CancellationReason::OperatorRequest);
        assert_eq!(cancel.reason(), Some(&CancellationReason::SourceComplete));
    }

    /// A later `cancel` never displaces an escalation.
    #[test]
    fn test_cancel_after_escalation_is_ignored() {
        let cancel = FlowCancellation::new();
        cancel.cancel(CancellationReason::SourceComplete);
        cancel.escalate(sink_failure());
        cancel.cancel(CancellationReason::OperatorRequest);
        assert_eq!(cancel.reason(), Some(&sink_failure()));
    }

    #[tokio::test]
    async fn test_escalate_wakes_waiters() {
        let cancel = FlowCancellation::new();
        let waiter = cancel.clone();
        let handle = tokio::spawn(async move { waiter.cancelled().await });
        cancel.escalate(sink_failure());
        tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("a waiter must wake when the token is escalated")
            .unwrap();
    }
}
