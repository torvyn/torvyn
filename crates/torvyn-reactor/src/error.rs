//! Reactor-specific error types.
//!
//! These extend the shared [`torvyn_types::ReactorError`] with internal
//! detail needed by the flow driver and coordinator.

use std::fmt;
use std::time::Duration;
use torvyn_types::{ComponentId, ProcessError, ProcessErrorKind, StreamId};

// ---------------------------------------------------------------------------
// FlowCreationError
// ---------------------------------------------------------------------------

/// Errors that can occur when creating a new flow.
///
/// Returned by [`ReactorHandle::create_flow`](crate::ReactorHandle::create_flow).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowCreationError {
    /// The pipeline topology is invalid (cycles, disconnected components, etc.).
    InvalidTopology(String),
    /// A referenced component does not exist or cannot be instantiated.
    ComponentNotFound(ComponentId),
    /// Contract incompatibility between connected components.
    ContractMismatch {
        /// Source component.
        from: ComponentId,
        /// Destination component.
        to: ComponentId,
        /// Description of the mismatch.
        detail: String,
    },
    /// Capability requirements not satisfied.
    CapabilityDenied {
        /// The component that was denied.
        component: ComponentId,
        /// The denied capability.
        capability: String,
    },
    /// The reactor is shutting down and cannot accept new flows.
    ReactorShuttingDown,
    /// There is not the memory for one of the flow's queues. A queue is
    /// allocated in full, for as many elements as it can hold, when its flow
    /// is created.
    QueueTooLarge {
        /// The component that would produce into the queue.
        producer: ComponentId,
        /// The component that would consume from it.
        consumer: ComponentId,
        /// How many elements it was to hold.
        capacity: usize,
    },
    /// An internal error occurred during flow creation.
    Internal(String),
}

impl fmt::Display for FlowCreationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlowCreationError::InvalidTopology(reason) => {
                write!(
                    f,
                    "[E0410] Invalid flow topology: {reason}. \
                     Ensure the pipeline is a directed acyclic graph with valid connections."
                )
            }
            FlowCreationError::ComponentNotFound(id) => {
                write!(
                    f,
                    "[E0411] Component '{id}' not found. \
                     Verify the component is compiled and available to the host runtime."
                )
            }
            FlowCreationError::ContractMismatch { from, to, detail } => {
                write!(
                    f,
                    "[E0412] Contract mismatch between '{from}' and '{to}': {detail}. \
                     Run `torvyn link` to diagnose interface incompatibilities."
                )
            }
            FlowCreationError::CapabilityDenied {
                component,
                capability,
            } => {
                write!(
                    f,
                    "[E0413] Capability '{capability}' denied for '{component}'. \
                     Grant the capability in the pipeline configuration."
                )
            }
            FlowCreationError::ReactorShuttingDown => {
                write!(
                    f,
                    "[E0414] Reactor is shutting down; cannot create new flows. \
                     Wait for shutdown to complete before restarting."
                )
            }
            FlowCreationError::QueueTooLarge {
                producer,
                consumer,
                capacity,
            } => {
                write!(
                    f,
                    "[E0415] There is not the memory for a queue of {capacity} elements from \
                     '{producer}' to '{consumer}'. Reduce its queue depth."
                )
            }
            FlowCreationError::Internal(msg) => {
                write!(
                    f,
                    "[E0419] Internal reactor error during flow creation: {msg}"
                )
            }
        }
    }
}

impl std::error::Error for FlowCreationError {}

// ---------------------------------------------------------------------------
// FlowError
// ---------------------------------------------------------------------------

/// Errors that can occur during flow execution.
#[derive(Clone, Debug)]
pub enum FlowError {
    /// A component returned a processing error.
    ComponentError {
        /// The component that errored.
        component: ComponentId,
        /// The processing error.
        error: ProcessError,
    },
    /// The flow exceeded its wall-clock deadline.
    DeadlineExceeded {
        /// The configured deadline.
        deadline: Duration,
        /// The actual elapsed time.
        elapsed: Duration,
    },
    /// A single component invocation timed out.
    ComponentTimeout {
        /// The component that timed out.
        component: ComponentId,
        /// The configured timeout.
        timeout: Duration,
    },
    /// The flow's resource budget was exhausted.
    ResourceExhausted {
        /// Details about what was exhausted.
        detail: String,
    },
    /// The drain phase timed out after cancellation.
    DrainTimeout {
        /// The configured drain timeout.
        timeout: Duration,
    },
    /// An element was produced for a queue that was full, under the policy
    /// that makes that an error ([`BackpressurePolicy::Error`]).
    ///
    /// [`BackpressurePolicy::Error`]: torvyn_types::BackpressurePolicy::Error
    QueueOverflow {
        /// The stream whose queue was full.
        stream: StreamId,
        /// The component that produced the element.
        producer: ComponentId,
        /// The component that had fallen behind.
        consumer: ComponentId,
        /// How many elements the queue holds.
        capacity: usize,
    },
    /// An internal reactor error (bug).
    Internal(String),
}

impl FlowError {
    /// The component this error is attributable to, when it is attributable to
    /// one.
    ///
    /// # COLD PATH — called once when a flow terminates.
    #[must_use]
    pub fn component(&self) -> Option<ComponentId> {
        match self {
            FlowError::ComponentError { component, .. }
            | FlowError::ComponentTimeout { component, .. } => Some(*component),
            _ => None,
        }
    }

    /// The category this error should be recorded under.
    ///
    /// A component's error carries its own category; the reactor's own
    /// failures are internal to the runtime, except a component invocation
    /// timeout, which is the deadline the component missed, and a queue
    /// overflow, which is room downstream that was not available.
    ///
    /// Every error used to be recorded as `Internal` regardless of what the
    /// component returned, which made the five-variant error model
    /// unobservable: a malformed input and a runtime bug were indistinguishable
    /// in metrics and in traces.
    ///
    /// # HOT PATH — called once per failed invocation.
    #[must_use]
    pub fn kind(&self) -> ProcessErrorKind {
        match self {
            FlowError::ComponentError { error, .. } => ProcessErrorKind::from(error),
            FlowError::ComponentTimeout { .. } | FlowError::DeadlineExceeded { .. } => {
                ProcessErrorKind::DeadlineExceeded
            }
            FlowError::QueueOverflow { .. } => ProcessErrorKind::Unavailable,
            FlowError::ResourceExhausted { .. }
            | FlowError::DrainTimeout { .. }
            | FlowError::Internal(_) => ProcessErrorKind::Internal,
        }
    }
}

impl fmt::Display for FlowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FlowError::ComponentError { component, error } => {
                write!(f, "[E0420] Component '{component}' error: {error}")
            }
            FlowError::DeadlineExceeded { deadline, elapsed } => {
                write!(
                    f,
                    "[E0421] Flow deadline exceeded: allowed {deadline:?}, elapsed {elapsed:?}. \
                     Increase the flow deadline or optimize component processing."
                )
            }
            FlowError::ComponentTimeout { component, timeout } => {
                write!(
                    f,
                    "[E0422] Component '{component}' invocation timed out after {timeout:?}. \
                     Increase the per-component timeout or investigate the component's processing time."
                )
            }
            FlowError::ResourceExhausted { detail } => {
                write!(
                    f,
                    "[E0423] Resource exhaustion: {detail}. \
                     Release unused buffers or increase memory budgets."
                )
            }
            FlowError::DrainTimeout { timeout } => {
                write!(
                    f,
                    "[E0424] Drain phase timed out after {timeout:?}. \
                     Remaining elements were discarded. Increase drain timeout \
                     or investigate slow consumer components."
                )
            }
            FlowError::QueueOverflow {
                stream,
                producer,
                consumer,
                capacity,
            } => {
                write!(
                    f,
                    "[E0425] '{producer}' produced an element for a full queue: {stream}, to \
                     '{consumer}', holds {capacity}, and its backpressure policy is `error`. \
                     Increase its queue depth, or choose a policy that blocks or drops."
                )
            }
            FlowError::Internal(msg) => {
                write!(f, "[E0429] Internal reactor error: {msg}. This is a bug.")
            }
        }
    }
}

impl std::error::Error for FlowError {}

// ---------------------------------------------------------------------------
// ErrorPolicy
// ---------------------------------------------------------------------------

/// Policy for handling component errors during flow execution.
///
/// Per Doc 04, Section 14.2. Default is `FailFast`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorPolicy {
    /// Any component error immediately cancels the flow.
    FailFast,
    /// Retry the failed invocation up to N times with backoff.
    Retry {
        /// Maximum retry attempts.
        max_retries: u32,
        /// Delay between retries.
        backoff: Duration,
    },
    /// Skip the failed element and continue processing.
    SkipElement,
    /// Log the error and continue (ignoring the failure).
    LogAndContinue,
}

impl Default for ErrorPolicy {
    /// # COLD PATH — called during flow configuration.
    fn default() -> Self {
        ErrorPolicy::FailFast
    }
}

impl fmt::Display for ErrorPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ErrorPolicy::FailFast => write!(f, "FailFast"),
            ErrorPolicy::Retry {
                max_retries,
                backoff,
            } => write!(f, "Retry(max={max_retries}, backoff={backoff:?})"),
            ErrorPolicy::SkipElement => write!(f, "SkipElement"),
            ErrorPolicy::LogAndContinue => write!(f, "LogAndContinue"),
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
    fn test_flow_creation_error_invalid_topology_display() {
        let err = FlowCreationError::InvalidTopology("cycle at stage 2".into());
        let msg = format!("{err}");
        assert!(msg.contains("E0410"));
        assert!(msg.contains("cycle at stage 2"));
    }

    #[test]
    fn test_flow_creation_error_component_not_found_display() {
        let err = FlowCreationError::ComponentNotFound(ComponentId::new(42));
        let msg = format!("{err}");
        assert!(msg.contains("E0411"));
        assert!(msg.contains("component-42"));
    }

    #[test]
    fn test_flow_creation_error_shutting_down_display() {
        let err = FlowCreationError::ReactorShuttingDown;
        let msg = format!("{err}");
        assert!(msg.contains("E0414"));
        assert!(msg.contains("shutting down"));
    }

    #[test]
    fn test_flow_creation_error_queue_too_large_display() {
        let msg = FlowCreationError::QueueTooLarge {
            producer: ComponentId::new(1),
            consumer: ComponentId::new(2),
            capacity: 123_456,
        }
        .to_string();
        for part in ["E0415", "123456", "component-1", "component-2", "depth"] {
            assert!(msg.contains(part), "{msg:?} should say {part:?}");
        }
    }

    #[test]
    fn test_flow_error_deadline_display() {
        let err = FlowError::DeadlineExceeded {
            deadline: Duration::from_secs(30),
            elapsed: Duration::from_secs(31),
        };
        let msg = format!("{err}");
        assert!(msg.contains("E0421"));
        assert!(msg.contains("deadline"));
    }

    #[test]
    fn test_flow_error_component_timeout_display() {
        let err = FlowError::ComponentTimeout {
            component: ComponentId::new(5),
            timeout: Duration::from_secs(5),
        };
        let msg = format!("{err}");
        assert!(msg.contains("E0422"));
        assert!(msg.contains("component-5"));
    }

    #[test]
    fn test_flow_error_queue_overflow_says_which_queue_and_what_to_do() {
        let err = FlowError::QueueOverflow {
            stream: StreamId::new(3),
            producer: ComponentId::new(5),
            consumer: ComponentId::new(6),
            capacity: 16,
        };
        let msg = format!("{err}");
        for part in [
            "E0425",
            "stream-3",
            "component-5",
            "component-6",
            "16",
            "`error`",
            "queue depth",
        ] {
            assert!(msg.contains(part), "{msg:?} should say {part:?}");
        }
        // Room downstream was not available. No component returned this.
        assert_eq!(err.kind(), ProcessErrorKind::Unavailable);
        assert_eq!(err.component(), None);
    }

    #[test]
    fn test_flow_error_internal_display() {
        let err = FlowError::Internal("assertion failed".into());
        let msg = format!("{err}");
        assert!(msg.contains("E0429"));
        assert!(msg.contains("bug"));
    }

    #[test]
    fn test_error_policy_default_is_fail_fast() {
        assert!(matches!(ErrorPolicy::default(), ErrorPolicy::FailFast));
    }

    #[test]
    fn test_error_policy_display() {
        assert_eq!(format!("{}", ErrorPolicy::FailFast), "FailFast");
        assert_eq!(format!("{}", ErrorPolicy::SkipElement), "SkipElement");
        assert_eq!(format!("{}", ErrorPolicy::LogAndContinue), "LogAndContinue");
        let retry = ErrorPolicy::Retry {
            max_retries: 3,
            backoff: Duration::from_millis(100),
        };
        let msg = format!("{retry}");
        assert!(msg.contains("Retry"));
        assert!(msg.contains("max=3"));
    }
}
