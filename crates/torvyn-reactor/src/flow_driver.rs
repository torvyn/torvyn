//! Flow driver: the hot-path task for a single flow.
//!
//! Per Doc 04 §1.3: one Tokio task per flow. The flow driver owns all
//! stream state and runs the scheduling loop.

use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

use torvyn_types::{
    BackpressurePolicy, BackpressureSignal, BufferHandle, ComponentId, ComponentRole, ElementMeta,
    EventSink, FlowId, FlowState, InvocationStatus, ProcessError, StreamId,
};

use torvyn_engine::{
    ComponentInstance, ComponentInvoker, OutputElement, ProcessResult, StreamElement,
};

use crate::backpressure::check_backpressure_transition;
use crate::cancellation::{CancellationReason, FlowCancellation};
use crate::config::{FlowConfig, TimeoutConfig};
use crate::demand::{consume_demand, replenish_demand};
use crate::error::{ErrorPolicy, FlowError};
use crate::events::ReactorEvent;
use crate::fairness::YieldController;
use crate::metrics::{ComponentMetrics, FlowCompletionStats};
use crate::queue::PushResult;
use crate::scheduling::{
    DemandDrivenPolicy, SchedulingPolicy, StageAction, StageExecution, StreamIndex,
};
use crate::sink_pause::SinkPauses;
use crate::stream::{StreamElementRef, StreamState};
use crate::topology::FlowTopology;

/// How long the driver waits before looking again when no stage is ready and
/// no sink is paused.
const IDLE_POLL: Duration = Duration::from_micros(50);

// ---------------------------------------------------------------------------
// FlowOutcome
// ---------------------------------------------------------------------------

/// How a flow ended, and why.
///
/// A terminal [`FlowState`] alone does not say what went wrong: `Failed` is
/// reported identically for a component error, a missed deadline, and an
/// exhausted resource budget. The reason carries the difference, and for a
/// component error it names the component and the error it returned.
///
/// The reactor holds this after the flow's task is reaped, because the only
/// caller who needs it — whatever is waiting for the flow to finish — asks
/// after it has finished.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowOutcome {
    /// The state the flow terminated in.
    pub state: FlowState,
    /// Why it terminated. `None` for a flow that is still running, and for a
    /// flow that ran to completion without any cancellation being recorded.
    pub reason: Option<CancellationReason>,
    /// How long the flow ran, from entering `Running` to its terminal state,
    /// as its driver measured it.
    ///
    /// Anyone timing a flow from outside — polling until it has finished —
    /// measures the polling as well: `torvyn run` waits in 25 ms steps, which
    /// more than doubled the duration of a flow that took 26 ms and halved its
    /// throughput. `None` until the flow's task has been reaped, and for a
    /// flow whose driver panicked or was aborted.
    pub duration: Option<Duration>,
}

impl FlowOutcome {
    /// Whether the flow ended in a state the operator should treat as a
    /// failure.
    #[must_use]
    pub fn failed(&self) -> bool {
        matches!(self.state, FlowState::Failed)
    }

    /// The component this outcome blames, when it blames one.
    #[must_use]
    pub fn failing_component(&self) -> Option<ComponentId> {
        match &self.reason {
            Some(CancellationReason::DownstreamError { component, .. }) => Some(*component),
            _ => None,
        }
    }

    /// The error a component returned, when the flow ended because one did.
    #[must_use]
    pub fn component_error(&self) -> Option<&ProcessError> {
        match &self.reason {
            Some(CancellationReason::DownstreamError { error, .. }) => Some(error),
            _ => None,
        }
    }
}

impl std::fmt::Display for FlowOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.reason {
            Some(reason) => write!(f, "{} ({reason})", self.state),
            None => write!(f, "{}", self.state),
        }
    }
}

// ---------------------------------------------------------------------------
// Failure attribution
// ---------------------------------------------------------------------------

/// The cancellation reason a flow error warrants.
///
/// The reason is the only account of a failure that outlives the flow: the
/// coordinator retains it, and it is what `torvyn run` reports to the user.
/// It used to be built by stringifying the error into
/// `ProcessError::Internal`, which discarded the variant — so a component
/// reporting malformed input and one hitting a runtime bug produced the same
/// post-mortem.
///
/// `executing` is the stage that was running, used only for errors that are
/// not themselves attributable to a component.
///
/// # COLD PATH — called once, when a flow terminates.
fn cancellation_reason(error: &FlowError, executing: ComponentId) -> CancellationReason {
    match error {
        FlowError::ComponentError { component, error } => CancellationReason::DownstreamError {
            component: *component,
            error: error.clone(),
        },
        // The component missed its deadline, which is what `deadline-exceeded`
        // means in the contract. Keeping it inside the five-variant model beats
        // flattening a timeout into an internal error.
        FlowError::ComponentTimeout { component, .. } => CancellationReason::DownstreamError {
            component: *component,
            error: ProcessError::DeadlineExceeded,
        },
        FlowError::DeadlineExceeded { elapsed, .. } => {
            CancellationReason::Timeout { elapsed: *elapsed }
        }
        FlowError::ResourceExhausted { detail } => CancellationReason::ResourceExhaustion {
            detail: detail.clone(),
        },
        FlowError::QueueOverflow {
            producer,
            consumer,
            capacity,
            ..
        } => CancellationReason::QueueOverflow {
            producer: *producer,
            consumer: *consumer,
            capacity: *capacity,
        },
        FlowError::DrainTimeout { .. } | FlowError::Internal(_) => {
            CancellationReason::DownstreamError {
                component: executing,
                error: ProcessError::Internal(format!("{error}")),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// FlowDriverHandle
// ---------------------------------------------------------------------------

/// Handle for the coordinator to communicate with a running flow driver.
///
/// Obtained from [`FlowDriver::handle`] before the driver is run, and kept by
/// the coordinator while it runs.
#[derive(Debug)]
pub struct FlowDriverHandle {
    /// The flow's unique identifier.
    pub flow_id: FlowId,
    /// Cancellation token for this flow.
    pub cancellation: FlowCancellation,
    /// The flow's state, as its driver publishes it.
    pub(crate) state: watch::Receiver<FlowState>,
}

impl FlowDriverHandle {
    /// The state the flow is in now: `Instantiated` until its driver is first
    /// polled, then `Running`, then `Draining` from when it begins to stop.
    ///
    /// Never a terminal state. That is what [`FlowDriver::run`] returns, with
    /// how long the flow ran, so whoever holds this handle learns that a flow
    /// is over and how it went together.
    ///
    /// # COLD PATH
    #[must_use]
    pub fn state(&self) -> FlowState {
        *self.state.borrow()
    }
}

// ---------------------------------------------------------------------------
// FlowDriver
// ---------------------------------------------------------------------------

/// The core execution unit: runs one flow as a Tokio task.
///
/// Owns the pipeline topology, stream states, component instances,
/// and metrics for a single flow. Invokes components via
/// `ComponentInvoker`.
///
/// # HOT PATH — the main loop processes one element per iteration.
pub struct FlowDriver<I: ComponentInvoker, E: EventSink> {
    /// Flow identifier.
    flow_id: FlowId,
    /// Pipeline topology.
    topology: FlowTopology,
    /// Stream states (one per connection in the topology).
    streams: Vec<StreamState>,
    /// Stream index for O(1) input/output lookup.
    stream_index: StreamIndex,
    /// Component instances (one per stage).
    instances: Vec<ComponentInstance>,
    /// Component metrics (one per stage).
    component_metrics: Vec<ComponentMetrics>,
    /// The scheduling policy.
    scheduler: DemandDrivenPolicy,
    /// The component invoker.
    invoker: I,
    /// Observability event sink.
    event_sink: E,
    /// Cancellation token.
    cancellation: FlowCancellation,
    /// Timeout configuration.
    timeouts: TimeoutConfig,
    /// Error policy.
    error_policy: ErrorPolicy,
    /// Yield controller.
    yield_ctrl: YieldController,
    /// Reactor event sender.
    event_tx: mpsc::Sender<ReactorEvent>,
    /// Current flow state.
    state: FlowState,
    /// Where `state` is published for [`FlowDriverHandle::state`] to read.
    live_state: watch::Sender<FlowState>,
    /// For each stage, whether it is a source that was last told to pause.
    ///
    /// A source feeding several streams is told about their congestion
    /// together, so the driver remembers what it last said rather than
    /// relaying each stream's transitions. `false` for every other stage.
    sources_paused: Vec<bool>,
    /// Sinks that answered a push with `pause`, and when each may next
    /// receive an element. The scheduler passes over a sink while it is
    /// paused here.
    sink_pauses: SinkPauses,
    /// Timestamp when the flow entered Running state.
    started_at: Option<Instant>,
    /// Sequence counter for element metadata assignment.
    /// Per C01-4: the reactor assigns sequence numbers.
    next_global_sequence: u64,
    /// Anchor pairing a monotonic `Instant` with the wall-clock nanosecond it
    /// was taken at, captured once when the flow starts running.
    ///
    /// Spans have to carry absolute timestamps to be exportable, but reading
    /// the wall clock per invocation would put a `SystemTime::now` on the hot
    /// path. Anchoring once and converting monotonic instants against it
    /// costs only arithmetic per invocation, and keeps the ordering
    /// guarantees of a monotonic clock — a wall clock can step backwards, and
    /// a span whose end precedes its start is worse than no span.
    epoch_anchor: Option<(Instant, u64)>,
    /// Sequence number of the element the stage currently executing is
    /// handling, if any.
    ///
    /// Set by each stage executor as soon as the element is known — before
    /// the guest is invoked, so that a failed invocation still produces a
    /// span attributed to the right element — and read by `execute_stage`
    /// once the invocation returns.
    current_element_sequence: Option<u64>,
}

impl<I: ComponentInvoker, E: EventSink> FlowDriver<I, E> {
    /// Create a new `FlowDriver`.
    ///
    /// # COLD PATH — called once per flow.
    ///
    /// # Preconditions
    /// - `topology` has been validated.
    /// - `instances` contains one instance per stage.
    /// - `streams` contains one stream per connection.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        flow_id: FlowId,
        config: FlowConfig,
        instances: Vec<ComponentInstance>,
        streams: Vec<StreamState>,
        invoker: I,
        event_sink: E,
        cancellation: FlowCancellation,
        event_tx: mpsc::Sender<ReactorEvent>,
    ) -> Self {
        let stream_index = StreamIndex::build(&config.topology, &streams);
        let scheduler = DemandDrivenPolicy::new(&config.topology);
        let component_metrics = vec![ComponentMetrics::new(); config.topology.stages.len()];
        let sources_paused = vec![false; config.topology.stages.len()];
        let sink_pauses = SinkPauses::new(config.topology.stages.len(), config.sink_pause);
        let yield_ctrl = YieldController::new(
            config.priority.elements_per_yield(),
            config.yield_config.time_quantum,
        );

        Self {
            flow_id,
            topology: config.topology,
            streams,
            stream_index,
            instances,
            component_metrics,
            scheduler,
            invoker,
            event_sink,
            cancellation,
            timeouts: config.timeouts,
            error_policy: config.error_policy,
            yield_ctrl,
            event_tx,
            state: FlowState::Instantiated,
            live_state: watch::Sender::new(FlowState::Instantiated),
            sources_paused,
            sink_pauses,
            started_at: None,
            next_global_sequence: 0,
            epoch_anchor: None,
            current_element_sequence: None,
        }
    }

    /// A handle through which to stop this flow and see what state it is in
    /// once [`run`](Self::run) has taken the driver.
    ///
    /// # COLD PATH — called once per flow.
    #[must_use]
    pub fn handle(&self) -> FlowDriverHandle {
        FlowDriverHandle {
            flow_id: self.flow_id,
            cancellation: self.cancellation.clone(),
            state: self.live_state.subscribe(),
        }
    }

    /// Convert a monotonic instant to nanoseconds since the Unix epoch, using
    /// the anchor captured at flow start.
    ///
    /// Falls back to reading the wall clock if the anchor is missing, which
    /// can only happen if a stage runs before `run` sets it.
    ///
    /// # HOT PATH — arithmetic only.
    #[inline]
    fn epoch_ns(&self, at: Instant) -> u64 {
        match self.epoch_anchor {
            Some((anchor_instant, anchor_ns)) => anchor_ns
                .saturating_add(at.saturating_duration_since(anchor_instant).as_nanos() as u64),
            None => torvyn_types::current_timestamp_ns(),
        }
    }

    /// Run the flow driver main loop.
    ///
    /// This method is spawned as a Tokio task by the coordinator.
    /// It returns when the flow completes, is cancelled, or fails.
    ///
    /// # HOT PATH — the inner loop processes elements.
    pub async fn run(mut self) -> (FlowId, FlowState, FlowCompletionStats) {
        // Transition to Running.
        let start_instant = Instant::now();
        self.started_at = Some(start_instant);
        self.epoch_anchor = Some((start_instant, torvyn_types::current_timestamp_ns()));
        self.enter_state(FlowState::Running);

        info!(flow_id = %self.flow_id, "flow started");

        // When the flow must have ended by, if it has a deadline. One too far
        // off for the clock to represent is none.
        let deadline = self
            .timeouts
            .flow_deadline
            .and_then(|limit| tokio::time::Instant::now().checked_add(limit));

        // === Main processing loop ===
        loop {
            // 1. Check cancellation.
            if self.cancellation.is_cancelled() {
                debug!(flow_id = %self.flow_id, "cancellation detected");
                break;
            }

            // The deadline is looked at here, and not only while the flow
            // waits, because a flow need never wait: one that keeps up always
            // has a stage ready, and so does one whose full queues drop.
            if deadline.is_some_and(|at| tokio::time::Instant::now() >= at) {
                let elapsed = start_instant.elapsed();
                error!(
                    flow_id = %self.flow_id,
                    elapsed = ?elapsed,
                    "flow deadline exceeded"
                );
                self.cancellation
                    .cancel(CancellationReason::Timeout { elapsed });
                break;
            }

            // 2. Select next ready stage, once any sink whose pause is over
            //    may be chosen again.
            self.resume_due_sinks();
            match self
                .scheduler
                .next_ready_stage(&self.topology, &self.streams, &self.stream_index)
            {
                Some(execution) => {
                    // 3. Execute the stage.
                    let result = self.execute_stage(&execution).await;

                    // 4. Handle result.
                    if let Err(flow_err) = result {
                        match &self.error_policy {
                            ErrorPolicy::FailFast => {
                                error!(
                                    flow_id = %self.flow_id,
                                    error = %flow_err,
                                    "FailFast: flow terminating"
                                );
                                self.cancellation
                                    .cancel(cancellation_reason(&flow_err, execution.component_id));
                                break;
                            }
                            ErrorPolicy::SkipElement | ErrorPolicy::LogAndContinue => {
                                warn!(
                                    flow_id = %self.flow_id,
                                    error = %flow_err,
                                    policy = %self.error_policy,
                                    "element error handled by policy"
                                );
                            }
                            ErrorPolicy::Retry {
                                max_retries: _,
                                backoff: _,
                            } => {
                                // Simplified retry: just log for now.
                                // Full retry logic with backoff is Phase 1.
                                warn!(
                                    flow_id = %self.flow_id,
                                    error = %flow_err,
                                    "retry policy active (simplified for Phase 0)"
                                );
                            }
                        }
                    }

                    // 5. Check backpressure transitions for all streams.
                    let transitions = self.check_backpressure_all();
                    if !transitions.is_empty() {
                        self.notify_producers(transitions).await;
                    }

                    // 6. Yield check.
                    self.yield_ctrl.record_element();
                    if self.yield_ctrl.should_yield() {
                        let elements = self.yield_ctrl.elements_since_yield();
                        self.yield_ctrl.reset();
                        let _ = self.event_tx.try_send(ReactorEvent::FlowYielded {
                            flow_id: self.flow_id,
                            elements_since_last_yield: elements,
                        });
                        tokio::task::yield_now().await;
                    }
                }
                None => {
                    // No stage is ready. Propagate source completion through
                    // the pipeline, then check if all streams are done.
                    self.propagate_producer_complete();

                    if self.all_streams_complete() {
                        info!(flow_id = %self.flow_id, "all streams complete");
                        self.cancellation.cancel(CancellationReason::SourceComplete);
                        break;
                    }

                    // Wait for something to happen. With a sink paused,
                    // nothing can until its pause ends: no stage is ready,
                    // and only the driver runs components. The deadline can
                    // pass meanwhile.
                    let resume_at = self
                        .sink_pauses
                        .earliest()
                        .unwrap_or_else(|| tokio::time::Instant::now() + IDLE_POLL);
                    let wake_at = deadline.map_or(resume_at, |at| at.min(resume_at));
                    tokio::select! {
                        _ = self.cancellation.cancelled() => {
                            debug!(flow_id = %self.flow_id, "cancelled while waiting");
                            break;
                        }
                        // In a real implementation, we'd wait on a Notify
                        // from the resource manager or external I/O.
                        // For v1, we yield briefly and re-check.
                        _ = tokio::time::sleep_until(wake_at) => {
                            continue;
                        }
                    }
                }
            }
        }

        // === Draining phase ===
        self.enter_state(FlowState::Draining);

        // Mark all source outputs as complete to prevent further pulls during drain.
        for stage_idx in 0..self.topology.stages.len() {
            if self.stream_index.inputs[stage_idx].is_empty() {
                for &si in &self.stream_index.outputs[stage_idx] {
                    self.streams[si].producer_complete = true;
                }
            }
        }

        debug!(flow_id = %self.flow_id, "entering drain phase");
        let discarded = self.drain_queues().await;

        // === Completion ===
        // No element will reach a sink now, so each is told its stream is over
        // and flushes what it holds — unless the flow is failing, in which case
        // the stream did not complete and saying so would be false. A sink
        // that cannot flush fails the flow: what it accepted may not have
        // reached its destination.
        let failing = self
            .cancellation
            .reason()
            .is_some_and(CancellationReason::is_failure);
        // Elements discarded are lost, which no flow that was only asked to
        // stop should pass over. Its sinks flush what did reach them all the
        // same: that is no reason to lose more.
        if discarded > 0 {
            self.cancellation
                .escalate(CancellationReason::DrainTimeout {
                    timeout: self.timeouts.drain_timeout,
                    discarded,
                });
        }
        if !failing {
            self.complete_sinks().await;
        }

        // === Teardown ===
        // Every component releases what it holds, however the flow ended.
        self.teardown_components().await;

        // === Compute final stats ===
        let total_duration = self.started_at.unwrap().elapsed();
        let mut stats = FlowCompletionStats::new(total_duration);
        let stream_data: Vec<_> = self
            .streams
            .iter()
            .map(|s| (s.id, s.metrics.clone()))
            .collect();
        stats.aggregate_from_streams(&stream_data);
        for (idx, cm) in self.component_metrics.iter().enumerate() {
            stats
                .component_stats
                .insert(self.topology.stages[idx].component_id, cm.clone());
        }

        // === Determine terminal state ===
        // Read after completion, which can turn a graceful end into a failure.
        let terminal_state = match self.cancellation.reason() {
            Some(CancellationReason::SourceComplete) => FlowState::Completed,
            Some(CancellationReason::OperatorRequest) => FlowState::Cancelled,
            Some(_) => FlowState::Failed,
            None => FlowState::Completed,
        };

        self.enter_state(terminal_state);

        let _ = self.event_tx.try_send(ReactorEvent::FlowCompleted {
            flow_id: self.flow_id,
            stats: stats.clone(),
        });

        info!(
            flow_id = %self.flow_id,
            state = %terminal_state,
            duration = ?total_duration,
            total_elements = stats.total_elements,
            "flow finished"
        );

        (self.flow_id, terminal_state, stats)
    }

    /// Execute a single stage action.
    ///
    /// # HOT PATH — called per element.
    async fn execute_stage(&mut self, execution: &StageExecution) -> Result<(), FlowError> {
        let start = Instant::now();
        let stage_idx = execution.stage_index;
        let component_id = execution.component_id;
        self.current_element_sequence = None;

        let result = match &execution.action {
            StageAction::PullFromSource => self.execute_pull(stage_idx, component_id).await,
            StageAction::ProcessElement { input_stream } => {
                self.execute_process(stage_idx, component_id, *input_stream)
                    .await
            }
            StageAction::PushToSink { input_stream } => {
                self.execute_push(stage_idx, component_id, *input_stream)
                    .await
            }
        };

        let end = Instant::now();
        let (start_ns, end_ns, status) =
            self.record_invocation(stage_idx, component_id, start, end, &result);

        if let Some(element_sequence) = self.current_element_sequence {
            self.event_sink.record_element_span(
                self.flow_id,
                component_id,
                element_sequence,
                start_ns,
                end_ns,
                status,
            );
        }

        result
    }

    /// Record one invocation of a stage's component, in the driver's own
    /// metrics and with the event sink, and return the epoch timestamps and
    /// status it was recorded with.
    ///
    /// # HOT PATH — called once per invocation.
    #[inline]
    fn record_invocation(
        &mut self,
        stage_idx: usize,
        component_id: ComponentId,
        start: Instant,
        end: Instant,
        result: &Result<(), FlowError>,
    ) -> (u64, u64, InvocationStatus) {
        let duration = end.saturating_duration_since(start);
        self.component_metrics[stage_idx].record_invocation(duration, result.is_err());

        // Record what the component actually returned. Every error used to be
        // filed as `Internal` regardless of variant, which collapsed the
        // five-category error model into one: a malformed input and a runtime
        // bug were indistinguishable in metrics and in traces.
        let status = match result {
            Ok(()) => InvocationStatus::Ok,
            Err(flow_err) => InvocationStatus::Error(flow_err.kind()),
        };

        // `record_invocation` takes absolute epoch timestamps, and the sink
        // derives the invocation's duration from `end_ns - start_ns`. Both
        // instants are converted through the flow's epoch anchor, so the
        // difference is exactly `duration` and the values are meaningful as
        // points in time — which is what makes them exportable as spans.
        let start_ns = self.epoch_ns(start);
        let end_ns = self.epoch_ns(end);
        self.event_sink
            .record_invocation(self.flow_id, component_id, start_ns, end_ns, status);

        (start_ns, end_ns, status)
    }

    /// Tell every sink that its stream is over, so that it flushes what it
    /// has buffered.
    ///
    /// Called once, when the flow is ending without failing and its queues
    /// have drained, so no element reaches a sink after it. Every sink is
    /// completed, in topological order, even after one fails: one sink's
    /// failed flush is no reason to discard what another holds. A failure is
    /// recorded as the reason the flow failed when it happens, the first of
    /// them standing, so that it is known even if a later sink never returns
    /// and the flow has to be aborted.
    ///
    /// Each call is an invocation of the sink like any other — timed, bounded
    /// by the component invocation timeout, and recorded — but it carries no
    /// element, so it has no element span.
    ///
    /// # COLD PATH — once per flow.
    async fn complete_sinks(&mut self) {
        let timeout = self.timeouts.component_invocation_timeout;

        for stage_idx in self.topology.topological_order() {
            if self.topology.stages[stage_idx].role != ComponentRole::Sink {
                continue;
            }
            let component_id = self.topology.stages[stage_idx].component_id;

            let start = Instant::now();
            let completion = tokio::time::timeout(
                timeout,
                self.invoker
                    .invoke_complete(&mut self.instances[stage_idx], component_id),
            )
            .await;
            let result = match completion {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => Err(FlowError::ComponentError {
                    component: component_id,
                    error,
                }),
                Err(_) => Err(FlowError::ComponentTimeout {
                    component: component_id,
                    timeout,
                }),
            };
            self.record_invocation(stage_idx, component_id, start, Instant::now(), &result);

            if let Err(flow_err) = result {
                error!(
                    flow_id = %self.flow_id,
                    component = %component_id,
                    error = %flow_err,
                    "sink failed to complete its stream"
                );
                self.cancellation
                    .escalate(cancellation_reason(&flow_err, component_id));
            }
        }
    }

    /// Run every component's `lifecycle.teardown`, in reverse topological
    /// order — sinks first, the reverse of the order the components were
    /// initialized in.
    ///
    /// Called once, as the flow ends, whatever it ended in: a component
    /// releases what it holds whether or not the flow succeeded. Teardown is
    /// best-effort, as the contract says. A failure is the invoker's to log,
    /// and a component that does not return within the component invocation
    /// timeout is abandoned so that the flow can end; neither changes how the
    /// flow ended. Like `lifecycle.init`, it is not counted as an invocation.
    ///
    /// # COLD PATH — once per flow.
    async fn teardown_components(&mut self) {
        let timeout = self.timeouts.component_invocation_timeout;

        for stage_idx in self.topology.topological_order().into_iter().rev() {
            let component_id = self.topology.stages[stage_idx].component_id;
            let teardown = self
                .invoker
                .invoke_teardown(&mut self.instances[stage_idx], component_id);
            if tokio::time::timeout(timeout, teardown).await.is_err() {
                warn!(
                    flow_id = %self.flow_id,
                    component = %component_id,
                    timeout = ?timeout,
                    "component teardown did not return in time; abandoning it"
                );
            }
        }
    }

    /// Execute a source pull.
    ///
    /// # HOT PATH
    async fn execute_pull(
        &mut self,
        stage_idx: usize,
        component_id: ComponentId,
    ) -> Result<(), FlowError> {
        let instance = &mut self.instances[stage_idx];
        let output = tokio::time::timeout(
            self.timeouts.component_invocation_timeout,
            self.invoker.invoke_pull(instance, component_id),
        )
        .await
        .map_err(|_| FlowError::ComponentTimeout {
            component: component_id,
            timeout: self.timeouts.component_invocation_timeout,
        })?
        .map_err(|e| FlowError::ComponentError {
            component: component_id,
            error: e,
        })?;

        match output {
            Some(element) => {
                // The source is where an element's identity begins, so this
                // sequence is both the stream sequence and the origin
                // sequence every later stage carries forward.
                let sequence = self.take_sequence();
                self.current_element_sequence = Some(sequence);
                // Counted here, once, at entry. Every later stage invokes on
                // the same element, so an invocation count is not an
                // element count.
                self.event_sink.record_element_entered(self.flow_id);
                self.deliver_to_all_outputs(
                    stage_idx,
                    StreamElementRef {
                        sequence,
                        origin_sequence: sequence,
                        buffer_handle: element.payload,
                        meta: ElementMeta::new(
                            sequence,
                            torvyn_types::current_timestamp_ns(),
                            element.meta.content_type,
                        ),
                        enqueued_at: Instant::now(),
                    },
                )?;
            }
            None => {
                // Source complete.
                let output_streams = &self.stream_index.outputs[stage_idx];
                for &si in output_streams {
                    self.streams[si].producer_complete = true;
                }
                debug!(
                    flow_id = %self.flow_id,
                    component = %component_id,
                    "source completed"
                );
            }
        }
        Ok(())
    }

    /// Execute a processor.
    ///
    /// # HOT PATH
    async fn execute_process(
        &mut self,
        stage_idx: usize,
        component_id: ComponentId,
        input_stream_id: StreamId,
    ) -> Result<(), FlowError> {
        let instance = &mut self.instances[stage_idx];
        // Find the input stream and pop the element.
        let input_si = self
            .streams
            .iter()
            .position(|s| s.id == input_stream_id)
            .expect("input stream not found");

        let elem_ref = self.streams[input_si]
            .queue
            .pop()
            .expect("consumer_has_input was true but queue is empty");

        replenish_demand(&mut self.streams[input_si]);

        // Carry the element's pipeline-entry timestamp forward so end-to-end
        // latency is measured from the source, not re-stamped at each stage.
        let origin_timestamp_ns = elem_ref.meta.timestamp_ns;
        // Likewise its origin sequence, so every span this invocation
        // produces is attributed to the element that entered at the source.
        // Set before the invoke so a failing invocation still yields a span.
        let origin_sequence = elem_ref.origin_sequence;
        self.current_element_sequence = Some(origin_sequence);

        let stream_element = StreamElement {
            meta: elem_ref.meta,
            payload: elem_ref.buffer_handle,
        };

        let result = tokio::time::timeout(
            self.timeouts.component_invocation_timeout,
            self.invoker
                .invoke_process(instance, component_id, stream_element),
        )
        .await
        .map_err(|_| FlowError::ComponentTimeout {
            component: component_id,
            timeout: self.timeouts.component_invocation_timeout,
        })?
        .map_err(|e| FlowError::ComponentError {
            component: component_id,
            error: e,
        })?;

        // Enqueue output into downstream stream(s).
        match result {
            ProcessResult::Output(output) => {
                let sequence = self.take_sequence();
                self.deliver_to_all_outputs(
                    stage_idx,
                    StreamElementRef {
                        sequence,
                        origin_sequence,
                        buffer_handle: output.payload,
                        meta: ElementMeta::new(
                            sequence,
                            origin_timestamp_ns,
                            output.meta.content_type,
                        ),
                        enqueued_at: Instant::now(),
                    },
                )?;
            }
            ProcessResult::Filtered => {
                // Element filtered out; no output to enqueue. The invoker
                // has already released the input it consumed.
            }
            ProcessResult::Multiple(outputs) => {
                self.route_by_position(
                    stage_idx,
                    component_id,
                    origin_sequence,
                    origin_timestamp_ns,
                    outputs,
                )?;
            }
        }
        Ok(())
    }

    /// Hand out the next flow-wide sequence number.
    ///
    /// # HOT PATH
    #[inline]
    fn take_sequence(&mut self) -> u64 {
        let sequence = self.next_global_sequence;
        self.next_global_sequence += 1;
        sequence
    }

    /// Deliver an element a stage emitted to every stream the stage feeds.
    ///
    /// This is fan-out: every downstream branch receives the element, in the
    /// order the stage emitted it, under the same sequence number. The
    /// payload is not copied per branch. Every stream carries the same buffer
    /// handle, and the buffer is first shared through the invoker so that it
    /// outlives every consumer but the last; without that, the first branch
    /// to consume it would free it while the others had yet to read it.
    ///
    /// A stream whose queue is full deals with the element as its policy
    /// says. One that drops the oldest makes room for it; one that drops the
    /// newest passes it by, and it is shared among the others alone; one for
    /// which that is an error fails the flow, before any stream is touched, so
    /// that no branch has an element another was refused.
    ///
    /// # HOT PATH — once per element a source or processor emits.
    fn deliver_to_all_outputs(
        &mut self,
        stage_idx: usize,
        element: StreamElementRef,
    ) -> Result<(), FlowError> {
        let outputs = &self.stream_index.outputs[stage_idx];
        if outputs.is_empty() {
            return Err(FlowError::Internal(format!(
                "stage {stage_idx} emitted an element but feeds no stream"
            )));
        }

        let takers = match self.admit(stage_idx, outputs) {
            Ok(takers) => takers,
            Err(refused) => {
                self.release_discarded(stage_idx, element.buffer_handle)?;
                return Err(refused);
            }
        };

        // The last stream to queue the element is given it outright, and any
        // before it a clone, so that the common case of one stream clones
        // nothing.
        let Some(last) = outputs
            .iter()
            .rposition(|&si| !self.streams[si].discards_arrivals())
        else {
            for &si in outputs {
                Self::record_drop(
                    &mut self.streams[si],
                    &self.event_sink,
                    self.flow_id,
                    element.sequence,
                );
            }
            return self.release_discarded(stage_idx, element.buffer_handle);
        };

        if takers > 1 {
            let consumers = u32::try_from(takers)
                .ok()
                .and_then(NonZeroU32::new)
                .ok_or_else(|| {
                    FlowError::Internal(format!(
                        "stage {stage_idx} feeds {takers} streams, more than one buffer can \
                         be shared across"
                    ))
                })?;
            self.invoker
                .share_payload(&self.instances[stage_idx], element.buffer_handle, consumers)
                .map_err(|e| {
                    FlowError::Internal(format!(
                        "could not share the output of stage {stage_idx} across \
                         {consumers} streams: {e}"
                    ))
                })?;
        }

        for (position, &si) in outputs.iter().enumerate() {
            if position == last {
                continue;
            }
            let stream = &mut self.streams[si];
            if stream.discards_arrivals() {
                Self::record_drop(stream, &self.event_sink, self.flow_id, element.sequence);
                continue;
            }
            let evicted = Self::enqueue(stream, &self.event_sink, self.flow_id, element.clone())?;
            if let Some(payload) = evicted {
                self.release_discarded(stage_idx, payload)?;
            }
        }
        let evicted = Self::enqueue(
            &mut self.streams[outputs[last]],
            &self.event_sink,
            self.flow_id,
            element,
        )?;
        match evicted {
            Some(payload) => self.release_discarded(stage_idx, payload),
            None => Ok(()),
        }
    }

    /// Check that an element stage `stage_idx` emitted can be delivered to
    /// every stream in `targets`, and count those that will queue it. The
    /// rest, being full, will discard it.
    ///
    /// Called before any stream is touched, so that an element is delivered
    /// to all of its streams or, if one of them makes it an error, to none.
    ///
    /// # Errors
    /// - [`FlowError::QueueOverflow`] if a full stream's policy is
    ///   [`BackpressurePolicy::Error`].
    /// - [`FlowError::Internal`] if a full stream's policy is
    ///   [`BackpressurePolicy::BlockProducer`]. The scheduler does not select
    ///   the producer of such a stream, so this is a bug in the reactor. It is
    ///   reported because the alternative is an element dropped without a
    ///   word.
    ///
    /// # HOT PATH — once per element a source or processor emits.
    #[inline]
    fn admit(&self, stage_idx: usize, targets: &[usize]) -> Result<usize, FlowError> {
        let mut takers = 0;
        for &si in targets {
            let stream = &self.streams[si];
            if !stream.queue.is_full() {
                takers += 1;
                continue;
            }
            match stream.backpressure_policy {
                BackpressurePolicy::DropOldest => takers += 1,
                BackpressurePolicy::DropNewest => {}
                BackpressurePolicy::Error => {
                    return Err(FlowError::QueueOverflow {
                        stream: stream.id,
                        producer: stream.producer,
                        consumer: stream.consumer,
                        capacity: stream.queue.capacity(),
                    })
                }
                BackpressurePolicy::BlockProducer => {
                    return Err(Self::overrun(stream.id, stage_idx))
                }
            }
        }
        Ok(takers)
    }

    /// Release the buffer of an element that stage `stage_idx` emitted and a
    /// stream discarded.
    ///
    /// A consumer releases its input when its call returns, and a discarded
    /// element has no consumer. Without this its buffer would be held until
    /// the flow ended, and a flow that sheds load for hours would hold every
    /// element it had shed.
    ///
    /// # HOT PATH — once per discarded element.
    #[inline]
    fn release_discarded(&self, stage_idx: usize, payload: BufferHandle) -> Result<(), FlowError> {
        self.invoker
            .release_payload(&self.instances[stage_idx], payload)
            .map_err(|e| {
                FlowError::Internal(format!(
                    "could not release an element of stage {stage_idx} that was discarded: {e}"
                ))
            })
    }

    /// Count an element `stream` discarded because its queue was full.
    ///
    /// # HOT PATH — once per discarded element.
    #[inline]
    fn record_drop(stream: &mut StreamState, event_sink: &E, flow_id: FlowId, sequence: u64) {
        stream.metrics.record_drop();
        event_sink.record_element_dropped(flow_id, stream.id, sequence);
    }

    /// Deliver a router's elements by position: element `i` to the stage's
    /// `i`-th output stream, and to no other.
    ///
    /// This is what [`ProcessResult::Multiple`] means. Each element reaches
    /// exactly one stream, so none is shared. A component that returns more
    /// elements than its stage has streams has broken that contract, and the
    /// flow fails naming it — the elements without a stream used to be
    /// dropped without a word.
    ///
    /// A full stream deals with its element as its policy says, as when a
    /// stage's output goes to all of its streams.
    ///
    /// # HOT PATH — once per routing decision.
    fn route_by_position(
        &mut self,
        stage_idx: usize,
        component_id: ComponentId,
        origin_sequence: u64,
        origin_timestamp_ns: u64,
        outputs: Vec<OutputElement>,
    ) -> Result<(), FlowError> {
        let stream_count = self.stream_index.outputs[stage_idx].len();
        if outputs.len() > stream_count {
            return Err(FlowError::ComponentError {
                component: component_id,
                error: ProcessError::Internal(format!(
                    "returned {} routed elements, but its stage feeds {stream_count} \
                     stream(s); element i is delivered to output stream i",
                    outputs.len()
                )),
            });
        }

        let targets = &self.stream_index.outputs[stage_idx][..outputs.len()];
        if let Err(refused) = self.admit(stage_idx, targets) {
            for output in outputs {
                self.release_discarded(stage_idx, output.payload)?;
            }
            return Err(refused);
        }

        for (position, output) in outputs.into_iter().enumerate() {
            let si = self.stream_index.outputs[stage_idx][position];
            let sequence = self.take_sequence();
            let stream = &mut self.streams[si];
            if stream.discards_arrivals() {
                Self::record_drop(stream, &self.event_sink, self.flow_id, sequence);
                self.release_discarded(stage_idx, output.payload)?;
                continue;
            }
            let evicted = Self::enqueue(
                stream,
                &self.event_sink,
                self.flow_id,
                StreamElementRef {
                    sequence,
                    origin_sequence,
                    buffer_handle: output.payload,
                    meta: ElementMeta::new(sequence, origin_timestamp_ns, output.meta.content_type),
                    enqueued_at: Instant::now(),
                },
            )?;
            if let Some(payload) = evicted {
                self.release_discarded(stage_idx, payload)?;
            }
        }
        Ok(())
    }

    /// Append `element` to `stream`, spending one of its demand credits, and
    /// record the transfer.
    ///
    /// If the queue is full and the stream's policy is to drop the oldest, the
    /// element that has waited longest makes way. It is counted as dropped,
    /// and its buffer returned for the caller to release. Its demand credit
    /// passes to the element that takes its place.
    ///
    /// # HOT PATH — once per element per stream it is delivered to.
    #[inline]
    fn enqueue(
        stream: &mut StreamState,
        event_sink: &E,
        flow_id: FlowId,
        element: StreamElementRef,
    ) -> Result<Option<BufferHandle>, FlowError> {
        let sequence = element.sequence;
        let evicted = match stream
            .queue
            .push_with_policy(element, stream.backpressure_policy)
        {
            PushResult::Ok => {
                consume_demand(stream);
                None
            }
            PushResult::DroppedOldest(oldest) => {
                Self::record_drop(stream, event_sink, flow_id, oldest.sequence);
                Some(oldest.buffer_handle)
            }
            // `admit` has refused the element, or the caller passed the
            // stream by.
            PushResult::Full(_) | PushResult::DroppedNewest(_) => {
                return Err(FlowError::Internal(format!(
                    "stream {} had no room for an element it was delivered",
                    stream.id
                )))
            }
        };
        let depth = stream.queue.len() as u32;
        stream.metrics.record_enqueue(depth);
        event_sink.record_element_transfer(flow_id, stream.id, sequence, depth);
        Ok(evicted)
    }

    /// The error for a stage selected to run while an output that holds it
    /// back was full — an invariant the scheduler is meant to uphold.
    ///
    /// # COLD PATH
    fn overrun(stream: StreamId, stage_idx: usize) -> FlowError {
        FlowError::Internal(format!(
            "stream {stream} was full when stage {stage_idx} emitted into it; a stage \
             is scheduled only when every stream that blocks it has room"
        ))
    }

    /// Execute a sink push.
    ///
    /// # HOT PATH
    async fn execute_push(
        &mut self,
        stage_idx: usize,
        component_id: ComponentId,
        input_stream_id: StreamId,
    ) -> Result<(), FlowError> {
        let instance = &mut self.instances[stage_idx];
        let input_si = self
            .streams
            .iter()
            .position(|s| s.id == input_stream_id)
            .expect("input stream not found");

        let elem_ref = self.streams[input_si]
            .queue
            .pop()
            .expect("consumer_has_input was true but queue is empty");

        replenish_demand(&mut self.streams[input_si]);

        // The element's pipeline-entry timestamp, for end-to-end latency below.
        let origin_timestamp_ns = elem_ref.meta.timestamp_ns;
        // Set before the invoke so a failing push still yields a span
        // attributed to the right element.
        self.current_element_sequence = Some(elem_ref.origin_sequence);

        let stream_element = StreamElement {
            meta: elem_ref.meta,
            payload: elem_ref.buffer_handle,
        };

        let signal = tokio::time::timeout(
            self.timeouts.component_invocation_timeout,
            self.invoker
                .invoke_push(instance, component_id, stream_element),
        )
        .await
        .map_err(|_| FlowError::ComponentTimeout {
            component: component_id,
            timeout: self.timeouts.component_invocation_timeout,
        })?
        .map_err(|e| FlowError::ComponentError {
            component: component_id,
            error: e,
        })?;

        // The element has now completed its full journey (source → sink):
        // record its end-to-end latency from the pipeline-entry timestamp.
        let latency_ns = torvyn_types::current_timestamp_ns().saturating_sub(origin_timestamp_ns);
        self.event_sink
            .record_flow_latency(self.flow_id, latency_ns);

        self.record_sink_signal(stage_idx, component_id, signal);
        Ok(())
    }

    /// Act on a sink's answer to a push.
    ///
    /// `pause` means the sink took the element but wants no more for now, so
    /// it is passed over until its backoff ends — longer with each `pause` in
    /// a row, back to the shortest after a `ready`. Elements bound for it
    /// wait in its input queue meanwhile, and once that fills, the queue's
    /// backpressure holds back whatever feeds it, as it would for a sink
    /// that was merely slow. The signal used to be discarded, and a sink had
    /// no way to slow its upstream down.
    ///
    /// # HOT PATH — called per element a sink accepts; a `ready` answer
    /// costs a comparison.
    #[inline]
    fn record_sink_signal(
        &mut self,
        stage_idx: usize,
        component_id: ComponentId,
        signal: BackpressureSignal,
    ) {
        match signal {
            BackpressureSignal::Ready => self.sink_pauses.ready(stage_idx),
            BackpressureSignal::Pause => {
                let wait = self
                    .sink_pauses
                    .pause(stage_idx, tokio::time::Instant::now());
                self.scheduler.pause(stage_idx);
                debug!(
                    flow_id = %self.flow_id,
                    component = %component_id,
                    wait = ?wait,
                    "sink asked to pause"
                );
            }
        }
    }

    /// Let the scheduler choose again every sink whose pause is over.
    ///
    /// # HOT PATH — called per scheduling decision; checks an `Option`
    /// unless a sink is paused.
    #[inline]
    fn resume_due_sinks(&mut self) {
        if self.sink_pauses.earliest().is_none() {
            return;
        }
        let scheduler = &mut self.scheduler;
        self.sink_pauses
            .resume_due(tokio::time::Instant::now(), |stage| scheduler.resume(stage));
    }

    /// Check all streams for backpressure transitions.
    ///
    /// Returns the index of every stream whose backpressure state changed.
    ///
    /// Backpressure is a stream holding its producer back. A stream that
    /// drops, or fails the flow, does not: its producer runs on however full
    /// its queue is, so it has no transitions, and its source is not asked to
    /// pause on its account.
    ///
    /// # HOT PATH
    fn check_backpressure_all(&mut self) -> Vec<usize> {
        // Which streams changed state. Collected rather than acted on in
        // place: notifying the producer is a guest call, and the loop below
        // holds `&mut self.streams`.
        let mut transitions = Vec::new();

        for (stream_idx, stream) in self.streams.iter_mut().enumerate() {
            if !stream.backpressure_policy.blocks_producer() {
                continue;
            }
            let queue_len = stream.queue.len();
            let capacity = stream.queue.capacity();
            let low_wm = stream.low_watermark_depth();
            let currently_active = stream.backpressure.is_active();

            if let Some(activate) =
                check_backpressure_transition(queue_len, capacity, low_wm, currently_active)
            {
                if activate {
                    if stream.backpressure.try_activate() {
                        transitions.push(stream_idx);
                        stream.metrics.record_backpressure_event();
                        self.event_sink.record_backpressure(
                            self.flow_id,
                            stream.id,
                            true,
                            queue_len as u32,
                            torvyn_types::current_timestamp_ns(),
                        );
                        debug!(
                            flow_id = %self.flow_id,
                            stream = %stream.id,
                            queue_depth = queue_len,
                            "backpressure activated"
                        );
                    }
                } else if let Some(duration) = stream.backpressure.try_deactivate() {
                    transitions.push(stream_idx);
                    stream.metrics.add_backpressure_duration(duration);
                    self.event_sink.record_backpressure(
                        self.flow_id,
                        stream.id,
                        false,
                        queue_len as u32,
                        torvyn_types::current_timestamp_ns(),
                    );
                    debug!(
                        flow_id = %self.flow_id,
                        stream = %stream.id,
                        duration = ?duration,
                        "backpressure deactivated"
                    );
                }
            }
        }

        transitions
    }

    /// Tell each affected source that congestion began or eased.
    ///
    /// The signal describes a source's outputs together. A source feeding
    /// several streams can be pulled again only when all of them have room,
    /// so it is congested while any of them is: it hears `Pause` when the
    /// first becomes congested and `Ready` when the last drains, never once
    /// per stream. Relaying each stream's transitions would tell it to
    /// resume while a branch was still full, and to pause twice in a row.
    ///
    /// Declining to call `pull` already stops a source that generates its data
    /// inside `pull`. It does not stop one holding an external subscription —
    /// a socket, a broker consumer, a long poll — which keeps receiving with
    /// nowhere to put what arrives. `notify-backpressure` is the only
    /// mechanism the contract gives such a source to push back, and the
    /// runtime used to detect the transition, count it, log it, and never
    /// deliver it.
    ///
    /// # WARM PATH — one guest call per transition. Hysteresis is what keeps
    /// transitions rare; this is not on the per-element path.
    async fn notify_producers(&mut self, transitions: Vec<usize>) {
        for stream_idx in transitions {
            let Some(&stage_idx) = self.stream_index.producers.get(stream_idx) else {
                continue;
            };
            let Some(stage) = self.topology.stages.get(stage_idx) else {
                continue;
            };

            // Only a source exports the hook. Skipping the rest keeps this off
            // the path of stages that cannot receive it.
            if stage.role != ComponentRole::Source {
                continue;
            }

            let congested = self.stream_index.outputs[stage_idx]
                .iter()
                .any(|&si| self.streams[si].backpressure.is_active());
            if congested == self.sources_paused[stage_idx] {
                // Another of this source's streams changed, but not the
                // source's own state: it is still congested, or still clear.
                continue;
            }
            // Recorded before the call: a source that traps while being told
            // is still paused or resumed by the scheduler, and the next
            // signal it receives must be the opposite of this one.
            self.sources_paused[stage_idx] = congested;
            let signal = if congested {
                BackpressureSignal::Pause
            } else {
                BackpressureSignal::Ready
            };

            let component_id = stage.component_id;
            let Some(instance) = self.instances.get_mut(stage_idx) else {
                continue;
            };
            // A source that traps while being told to pause has still been
            // paused by the scheduler, so a failed notification is worth a
            // line in the log and nothing more. Failing the flow because a
            // hint failed would turn a courtesy into an outage.
            if let Err(e) = self
                .invoker
                .invoke_notify_backpressure(instance, component_id, signal)
                .await
            {
                warn!(
                    flow_id = %self.flow_id,
                    component = %component_id,
                    signal = ?signal,
                    error = %e,
                    "notify-backpressure failed; the scheduler's backpressure still applies"
                );
            }
        }
    }

    /// Returns `true` if all streams are complete (producer done + queue empty).
    fn all_streams_complete(&self) -> bool {
        self.streams.iter().all(|s| s.is_complete())
    }

    /// Propagate `producer_complete` through the pipeline.
    ///
    /// For each non-source stage, if all input streams are complete
    /// (producer done + queue drained), mark all output streams as
    /// `producer_complete`. This cascades completion from sources
    /// through processors to sinks.
    fn propagate_producer_complete(&mut self) {
        for stage_idx in 0..self.topology.stages.len() {
            // Skip sources — they set their own completion in execute_pull.
            if self.stream_index.inputs[stage_idx].is_empty() {
                continue;
            }
            let all_inputs_complete = self.stream_index.inputs[stage_idx]
                .iter()
                .all(|&si| self.streams[si].is_complete());
            if all_inputs_complete {
                for &si in &self.stream_index.outputs[stage_idx] {
                    self.streams[si].producer_complete = true;
                }
            }
        }
    }

    /// Drain remaining elements from all queues.
    ///
    /// Called during the draining phase. Processes remaining elements
    /// with a bounded timeout.
    ///
    /// A paused sink is waited for, within the same bound: it has asked for
    /// time, not to lose what is queued for it.
    ///
    /// Returns how many elements were still queued when time ran out, and have
    /// been discarded.
    async fn drain_queues(&mut self) -> usize {
        let drain_deadline = tokio::time::Instant::now() + self.timeouts.drain_timeout;

        while tokio::time::Instant::now() < drain_deadline {
            // Try to process one more element.
            self.resume_due_sinks();
            match self
                .scheduler
                .next_ready_stage(&self.topology, &self.streams, &self.stream_index)
            {
                Some(execution) => {
                    // A component that fails while the flow drains fails the
                    // flow, under the same policy as while it ran. Its error
                    // used to be discarded, so a flow stopped on request was
                    // reported as cancelled whatever happened as it drained.
                    // Draining goes on: the other branches still deliver what
                    // they hold.
                    if let Err(flow_err) = self.execute_stage(&execution).await {
                        if matches!(self.error_policy, ErrorPolicy::FailFast) {
                            error!(
                                flow_id = %self.flow_id,
                                error = %flow_err,
                                "FailFast: component failed while the flow drained"
                            );
                            self.cancellation
                                .escalate(cancellation_reason(&flow_err, execution.component_id));
                        } else {
                            warn!(
                                flow_id = %self.flow_id,
                                error = %flow_err,
                                policy = %self.error_policy,
                                "element error while draining handled by policy"
                            );
                        }
                    }
                    tokio::task::yield_now().await;
                }
                None => {
                    // Nothing is ready. If elements are still queued, a
                    // paused sink is what holds them: no other stage can be
                    // stuck while the flow drains, since sources run no more
                    // and every other stage is ready whenever it has input
                    // and its outputs have room.
                    let queued = self.streams.iter().any(|s| !s.queue.is_empty());
                    match self.sink_pauses.earliest() {
                        Some(resume_at) if queued => {
                            tokio::time::sleep_until(resume_at.min(drain_deadline)).await;
                        }
                        _ => break, // Nothing left to process
                    }
                }
            }
        }

        // Force-drain any remaining elements (discard).
        let mut discarded = 0;
        for stream in &mut self.streams {
            let remaining = stream.queue.drain_all();
            discarded += remaining.len();
            if !remaining.is_empty() {
                warn!(
                    flow_id = %self.flow_id,
                    stream = %stream.id,
                    discarded = remaining.len(),
                    "discarded remaining elements during drain"
                );
            }
        }
        discarded
    }

    /// Enter `next`, emitting the change as an event and publishing it to the
    /// flow's handle.
    ///
    /// A terminal state is not published to the handle: `run` is about to
    /// return it, along with how long the flow ran. Publishing it here would
    /// let a caller see the flow as over while that account of it was still
    /// missing.
    ///
    /// # COLD PATH — three times per flow.
    fn enter_state(&mut self, next: FlowState) {
        let previous = std::mem::replace(&mut self.state, next);
        let _ = self.event_tx.try_send(ReactorEvent::FlowStateChanged {
            flow_id: self.flow_id,
            old_state: previous,
            new_state: next,
        });
        if !next.is_terminal() {
            self.live_state.send_replace(next);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{FlowConfig, SinkPauseConfig, StreamConfig};
    use crate::topology::{StageDefinition, StreamConnection};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use torvyn_engine::{ComponentInstance, OutputElement};
    use torvyn_types::{NoopEventSink, ObservabilityLevel, ResourceId};

    // -- Test invoker that doesn't need private fields --

    /// A call the driver made into a component, as the test invoker saw it.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Call {
        Push(ComponentId),
        Complete(ComponentId),
        Teardown(ComponentId),
    }

    /// How a sink's `complete` behaves when it does not simply succeed.
    #[derive(Clone, Debug)]
    enum Completion {
        Fail(ProcessError),
        Hang,
    }

    /// When a sink answers a push with `pause`: given how many elements it
    /// had accepted before this one, whether it pauses after this one.
    type PausePlan = Arc<dyn Fn(u64) -> bool + Send + Sync>;

    /// An element a sink accepted, and when.
    #[derive(Clone, Copy, Debug)]
    struct Delivery {
        sink: ComponentId,
        /// The element's position in its source's output, from 0.
        element: u32,
        at: tokio::time::Instant,
    }

    /// A test invoker that produces a finite number of elements from the
    /// source, does passthrough processing, and accepts all sink pushes.
    struct TestInvoker {
        pull_count: AtomicU64,
        max_pulls: u64,
        should_error: AtomicBool,
        /// The error the sink returns when `should_error` is set. Settable so a
        /// test can tell one `ProcessError` variant from another: the two
        /// error tests that existed both used `Fatal`, and passed unchanged
        /// when a non-fatal variant was substituted.
        error: std::sync::Mutex<ProcessError>,
        /// Backpressure signals delivered to sources, in order.
        ///
        /// Recorded rather than counted: `Pause` on congestion and `Ready` on
        /// release are different promises, and a mechanism that only ever sent
        /// one of them would still be broken.
        backpressure: std::sync::Mutex<Vec<(ComponentId, BackpressureSignal)>>,
        /// Pushes, completions and teardowns, in the order the driver made
        /// them.
        calls: std::sync::Mutex<Vec<Call>>,
        /// Sinks whose `complete` does not succeed, and what it does instead.
        completions: std::sync::Mutex<std::collections::HashMap<ComponentId, Completion>>,
        /// Whether `teardown` never returns.
        teardown_hangs: AtomicBool,
        /// Sinks that answer some pushes with `pause`, and which.
        pause_plans: std::sync::Mutex<std::collections::HashMap<ComponentId, PausePlan>>,
        /// Elements sinks accepted, in the order they accepted them.
        deliveries: std::sync::Mutex<Vec<Delivery>>,
    }

    impl TestInvoker {
        fn new(max_pulls: u64) -> Self {
            Self {
                pull_count: AtomicU64::new(0),
                max_pulls,
                should_error: AtomicBool::new(false),
                error: std::sync::Mutex::new(ProcessError::Fatal("test error".into())),
                backpressure: std::sync::Mutex::new(Vec::new()),
                calls: std::sync::Mutex::new(Vec::new()),
                completions: std::sync::Mutex::new(std::collections::HashMap::new()),
                teardown_hangs: AtomicBool::new(false),
                pause_plans: std::sync::Mutex::new(std::collections::HashMap::new()),
                deliveries: std::sync::Mutex::new(Vec::new()),
            }
        }

        /// This invoker, with `sink` answering `pause` after the elements
        /// for which `when`, given how many it had accepted before, is true.
        fn pausing(self, sink: u64, when: impl Fn(u64) -> bool + Send + Sync + 'static) -> Self {
            self.pause_plans
                .lock()
                .expect("test mutex")
                .insert(ComponentId::new(sink), Arc::new(when));
            self
        }

        /// The elements `sink` accepted, in order, and when.
        fn deliveries_to(&self, sink: u64) -> Vec<Delivery> {
            self.deliveries
                .lock()
                .expect("test mutex")
                .iter()
                .filter(|delivery| delivery.sink == ComponentId::new(sink))
                .copied()
                .collect()
        }

        /// The elements `sink` accepted, in order.
        fn elements_delivered_to(&self, sink: u64) -> Vec<u32> {
            self.deliveries_to(sink)
                .iter()
                .map(|delivery| delivery.element)
                .collect()
        }

        /// How long `sink` went between each element it accepted and the next.
        fn gaps_at(&self, sink: u64) -> Vec<Duration> {
            self.deliveries_to(sink)
                .windows(2)
                .map(|pair| pair[1].at - pair[0].at)
                .collect()
        }

        /// This invoker, with `sink`'s `complete` behaving as `completion`.
        fn completing(self, sink: u64, completion: Completion) -> Self {
            self.completions
                .lock()
                .expect("test mutex")
                .insert(ComponentId::new(sink), completion);
            self
        }

        /// This invoker, with every component's `teardown` never returning.
        fn hanging_in_teardown(self) -> Self {
            self.teardown_hangs.store(true, Ordering::Release);
            self
        }

        /// Every push, completion and teardown, in order.
        fn calls(&self) -> Vec<Call> {
            self.calls.lock().expect("test mutex").clone()
        }

        /// The completions and teardowns alone, in order.
        fn lifecycle(&self) -> Vec<Call> {
            self.calls()
                .into_iter()
                .filter(|call| !matches!(call, Call::Push(_)))
                .collect()
        }

        /// How many elements reached sinks.
        fn pushes(&self) -> usize {
            self.calls()
                .iter()
                .filter(|call| matches!(call, Call::Push(_)))
                .count()
        }

        /// Whether every push came before the first completion.
        fn completed_after_every_push(&self) -> bool {
            let calls = self.calls();
            let last_push = calls.iter().rposition(|call| matches!(call, Call::Push(_)));
            let first_complete = calls
                .iter()
                .position(|call| matches!(call, Call::Complete(_)));
            match (last_push, first_complete) {
                (Some(push), Some(complete)) => push < complete,
                (None, Some(_)) => true,
                (_, None) => false,
            }
        }

        fn erroring() -> Self {
            let invoker = Self::new(u64::MAX);
            invoker.should_error.store(true, Ordering::Release);
            invoker
        }

        /// An invoker whose sink returns `error` for every element.
        fn failing_with(error: ProcessError) -> Self {
            let invoker = Self::new(u64::MAX);
            invoker.should_error.store(true, Ordering::Release);
            *invoker.error.lock().expect("test mutex") = error;
            invoker
        }

        fn current_error(&self) -> ProcessError {
            self.error.lock().expect("test mutex").clone()
        }

        /// Backpressure signals this invoker was handed, in order.
        fn backpressure_signals(&self) -> Vec<(ComponentId, BackpressureSignal)> {
            self.backpressure.lock().expect("test mutex").clone()
        }
    }

    #[async_trait]
    impl ComponentInvoker for TestInvoker {
        async fn invoke_pull(
            &self,
            _instance: &mut ComponentInstance,
            _component_id: ComponentId,
        ) -> Result<Option<OutputElement>, ProcessError> {
            if self.should_error.load(Ordering::Acquire) {
                return Err(self.current_error());
            }
            let count = self.pull_count.fetch_add(1, Ordering::Relaxed);
            if count >= self.max_pulls {
                Ok(None) // Stream complete
            } else {
                Ok(Some(OutputElement {
                    meta: ElementMeta::new(count, count * 1000, String::new()),
                    payload: BufferHandle::new(ResourceId::new(count as u32, 0)),
                }))
            }
        }

        async fn invoke_process(
            &self,
            _instance: &mut ComponentInstance,
            _component_id: ComponentId,
            element: StreamElement,
        ) -> Result<ProcessResult, ProcessError> {
            if self.should_error.load(Ordering::Acquire) {
                return Err(self.current_error());
            }
            Ok(ProcessResult::Output(OutputElement {
                meta: element.meta,
                payload: element.payload,
            }))
        }

        async fn invoke_push(
            &self,
            _instance: &mut ComponentInstance,
            component_id: ComponentId,
            element: StreamElement,
        ) -> Result<BackpressureSignal, ProcessError> {
            self.calls
                .lock()
                .expect("test mutex")
                .push(Call::Push(component_id));
            if self.should_error.load(Ordering::Acquire) {
                return Err(self.current_error());
            }
            let accepted_before = {
                let mut deliveries = self.deliveries.lock().expect("test mutex");
                let accepted_before = deliveries
                    .iter()
                    .filter(|delivery| delivery.sink == component_id)
                    .count() as u64;
                deliveries.push(Delivery {
                    sink: component_id,
                    element: element.payload.resource_id().index(),
                    at: tokio::time::Instant::now(),
                });
                accepted_before
            };
            let pauses = self
                .pause_plans
                .lock()
                .expect("test mutex")
                .get(&component_id)
                .is_some_and(|when| when(accepted_before));
            Ok(if pauses {
                BackpressureSignal::Pause
            } else {
                BackpressureSignal::Ready
            })
        }

        async fn invoke_complete(
            &self,
            _instance: &mut ComponentInstance,
            component_id: ComponentId,
        ) -> Result<(), ProcessError> {
            self.calls
                .lock()
                .expect("test mutex")
                .push(Call::Complete(component_id));
            let completion = self
                .completions
                .lock()
                .expect("test mutex")
                .get(&component_id)
                .cloned();
            match completion {
                None => Ok(()),
                Some(Completion::Fail(error)) => Err(error),
                Some(Completion::Hang) => std::future::pending().await,
            }
        }

        /// Synthetic payloads are never released by this invoker, so a handle can
        /// reach any number of consumers without being shared.
        fn share_payload(
            &self,
            _producer: &ComponentInstance,
            _payload: BufferHandle,
            _consumers: std::num::NonZeroU32,
        ) -> Result<(), ProcessError> {
            Ok(())
        }

        /// Nor is there anything to release.
        fn release_payload(
            &self,
            _producer: &ComponentInstance,
            _payload: BufferHandle,
        ) -> Result<(), ProcessError> {
            Ok(())
        }

        async fn invoke_init(
            &self,
            _instance: &mut ComponentInstance,
            _component_id: ComponentId,
            _config: &str,
        ) -> Result<(), ProcessError> {
            Ok(())
        }

        async fn invoke_notify_backpressure(
            &self,
            _instance: &mut ComponentInstance,
            component_id: ComponentId,
            signal: BackpressureSignal,
        ) -> Result<(), ProcessError> {
            self.backpressure
                .lock()
                .expect("test mutex")
                .push((component_id, signal));
            Ok(())
        }

        async fn invoke_teardown(
            &self,
            _instance: &mut ComponentInstance,
            component_id: ComponentId,
        ) {
            self.calls
                .lock()
                .expect("test mutex")
                .push(Call::Teardown(component_id));
            if self.teardown_hangs.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
        }
    }

    // -- Helper functions --

    fn source_stage(id: u64) -> StageDefinition {
        StageDefinition {
            component_id: ComponentId::new(id),
            role: ComponentRole::Source,
            fuel_budget: None,
            config: String::new(),
        }
    }

    fn processor_stage(id: u64) -> StageDefinition {
        StageDefinition {
            component_id: ComponentId::new(id),
            role: ComponentRole::Processor,
            fuel_budget: None,
            config: String::new(),
        }
    }

    fn sink_stage(id: u64) -> StageDefinition {
        StageDefinition {
            component_id: ComponentId::new(id),
            role: ComponentRole::Sink,
            fuel_budget: None,
            config: String::new(),
        }
    }

    fn conn(from: usize, to: usize) -> StreamConnection {
        StreamConnection {
            from_stage: from,
            to_stage: to,
            config: StreamConfig::default(),
        }
    }

    fn make_streams(topology: &FlowTopology, flow_id: FlowId) -> Vec<StreamState> {
        make_streams_with_capacity(topology, flow_id, 64)
    }

    /// Streams with a chosen queue capacity.
    ///
    /// The driver executes one stage per loop iteration, so with the default
    /// capacity of 64 a two-stage pipeline never fills its queue and
    /// backpressure never engages. A capacity of 1 makes the transition
    /// deterministic: the source's first element fills the queue, and the
    /// sink's consumption empties it.
    fn make_streams_with_capacity(
        topology: &FlowTopology,
        flow_id: FlowId,
        capacity: usize,
    ) -> Vec<StreamState> {
        topology
            .connections
            .iter()
            .enumerate()
            .map(|(idx, c)| {
                StreamState::new(
                    StreamId::new(idx as u64),
                    flow_id,
                    topology.stages[c.from_stage].component_id,
                    topology.stages[c.to_stage].component_id,
                    capacity,
                    BackpressurePolicy::BlockProducer,
                    0.5,
                )
            })
            .collect()
    }

    /// Create placeholder component instances for testing.
    /// The TestInvoker ignores the instance, so contents don't matter.
    async fn make_instances(topology: &FlowTopology) -> Vec<ComponentInstance> {
        use torvyn_engine::mock::MockEngine;
        use torvyn_engine::WasmEngine;
        let engine = MockEngine::new();
        let mut instances = Vec::new();
        for stage in &topology.stages {
            let compiled = engine.compile_component(b"test").unwrap();
            let imports = MockEngine::mock_imports();
            let instance = engine
                .instantiate(
                    &compiled,
                    imports,
                    stage.component_id,
                    &torvyn_engine::WasiConfiguration::deny_all(),
                    &torvyn_engine::ComponentLimits::inherit(),
                )
                .await
                .unwrap();
            instances.push(instance);
        }
        instances
    }

    // -- Tests --

    #[tokio::test]
    async fn test_flow_driver_source_to_sink_100_elements() {
        let invoker = TestInvoker::new(100);
        let flow_id = FlowId::new(1);

        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        let streams = make_streams(&topology, flow_id);
        let instances = make_instances(&topology).await;

        let config = FlowConfig::default_with_topology(topology.clone());
        let cancellation = FlowCancellation::new();
        let (event_tx, mut event_rx) = mpsc::channel(256);

        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            invoker,
            NoopEventSink,
            cancellation,
            event_tx,
        );

        let (id, state, stats) = driver.run().await;

        assert_eq!(id, flow_id);
        assert_eq!(state, FlowState::Completed);
        // 100 elements through source->sink = 100 in the stream.
        assert_eq!(stats.total_elements, 100);

        // Verify state change events.
        let mut saw_running = false;
        let mut saw_draining = false;
        while let Ok(event) = event_rx.try_recv() {
            if let ReactorEvent::FlowStateChanged {
                new_state: FlowState::Running,
                ..
            } = event
            {
                saw_running = true;
            }
            if let ReactorEvent::FlowStateChanged {
                new_state: FlowState::Draining,
                ..
            } = event
            {
                saw_draining = true;
            }
        }
        assert!(saw_running, "expected FlowStateChanged to Running");
        assert!(saw_draining, "expected FlowStateChanged to Draining");
    }

    #[tokio::test]
    async fn test_flow_driver_cancellation_within_100ms() {
        let invoker = TestInvoker::new(u64::MAX); // infinite
        let flow_id = FlowId::new(2);

        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        let streams = make_streams(&topology, flow_id);
        let instances = make_instances(&topology).await;

        let config = FlowConfig::default_with_topology(topology.clone());
        let cancellation = FlowCancellation::new();
        let cancel_handle = cancellation.clone();
        let (event_tx, _event_rx) = mpsc::channel(256);

        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            invoker,
            NoopEventSink,
            cancellation,
            event_tx,
        );

        let start = Instant::now();
        // Cancel immediately.
        cancel_handle.cancel(CancellationReason::OperatorRequest);

        let (_, state, _) = driver.run().await;
        let elapsed = start.elapsed();

        assert_eq!(state, FlowState::Cancelled);
        assert!(
            elapsed < Duration::from_millis(100),
            "cancellation took {elapsed:?}, expected < 100ms"
        );
    }

    #[tokio::test]
    async fn test_flow_driver_timeout() {
        let invoker = TestInvoker::new(u64::MAX);
        let flow_id = FlowId::new(3);

        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        // Make streams with zero demand so the driver blocks waiting.
        let mut streams = make_streams(&topology, flow_id);
        streams[0].demand = 0;

        let instances = make_instances(&topology).await;

        let mut config = FlowConfig::default_with_topology(topology.clone());
        config.timeouts.flow_deadline = Some(Duration::from_millis(50));

        let cancellation = FlowCancellation::new();
        let (event_tx, _event_rx) = mpsc::channel(256);

        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            invoker,
            NoopEventSink,
            cancellation,
            event_tx,
        );

        let (_, state, _) = driver.run().await;
        assert_eq!(state, FlowState::Failed);
    }

    #[tokio::test]
    async fn test_flow_driver_cooperative_yield() {
        let invoker = TestInvoker::new(u64::MAX);
        let flow_id = FlowId::new(4);

        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        let streams = make_streams(&topology, flow_id);
        let instances = make_instances(&topology).await;

        let mut config = FlowConfig::default_with_topology(topology.clone());
        // Yield every 4 elements for easy testing.
        config.yield_config.elements_per_yield = 4;

        let cancellation = FlowCancellation::new();
        let cancel_handle = cancellation.clone();
        let (event_tx, mut event_rx) = mpsc::channel(256);

        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            invoker,
            NoopEventSink,
            cancellation,
            event_tx,
        );

        let cancel_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel_handle.cancel(CancellationReason::OperatorRequest);
        });

        let _ = driver.run().await;
        cancel_task.await.unwrap();

        // Should have emitted FlowYielded events.
        let mut yield_count = 0;
        while let Ok(event) = event_rx.try_recv() {
            if matches!(event, ReactorEvent::FlowYielded { .. }) {
                yield_count += 1;
            }
        }
        assert!(yield_count > 0, "expected at least one FlowYielded event");
    }

    #[tokio::test]
    async fn test_flow_driver_source_processor_sink() {
        let invoker = TestInvoker::new(50);
        let flow_id = FlowId::new(5);

        let topology = FlowTopology {
            stages: vec![source_stage(1), processor_stage(2), sink_stage(3)],
            connections: vec![conn(0, 1), conn(1, 2)],
        };
        topology.validate().unwrap();

        let streams = make_streams(&topology, flow_id);
        let instances = make_instances(&topology).await;

        let config = FlowConfig::default_with_topology(topology.clone());
        let cancellation = FlowCancellation::new();
        let (event_tx, _event_rx) = mpsc::channel(256);

        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            invoker,
            NoopEventSink,
            cancellation,
            event_tx,
        );

        let (_, state, stats) = driver.run().await;

        assert_eq!(state, FlowState::Completed);
        // 50 elements through 2 streams (source->proc, proc->sink).
        assert_eq!(stats.total_elements, 100);
    }

    #[tokio::test]
    async fn test_flow_driver_component_error_fail_fast() {
        let invoker = TestInvoker::erroring();
        let flow_id = FlowId::new(6);

        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        let streams = make_streams(&topology, flow_id);
        let instances = make_instances(&topology).await;

        let config = FlowConfig::default_with_topology(topology.clone());
        let cancellation = FlowCancellation::new();
        let (event_tx, _event_rx) = mpsc::channel(256);

        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            invoker,
            NoopEventSink,
            cancellation,
            event_tx,
        );

        let (_, state, _) = driver.run().await;
        assert_eq!(state, FlowState::Failed);
    }

    /// A component's error must reach the flow's cancellation reason intact.
    ///
    /// The reason used to be built by stringifying the error into
    /// `ProcessError::Internal`, so every failure — malformed input, a missed
    /// deadline, a runtime bug — produced the same post-mortem, and the
    /// five-variant error model was unobservable from outside the flow.
    #[tokio::test]
    async fn the_cancellation_reason_carries_the_error_the_component_returned() {
        for error in [
            ProcessError::InvalidInput("malformed".into()),
            ProcessError::Unavailable("upstream down".into()),
            ProcessError::Internal("bug".into()),
            ProcessError::DeadlineExceeded,
            ProcessError::Fatal("done".into()),
        ] {
            let flow_id = FlowId::new(20);
            let topology = FlowTopology {
                stages: vec![source_stage(1), sink_stage(2)],
                connections: vec![conn(0, 1)],
            };
            topology.validate().unwrap();

            let cancellation = FlowCancellation::new();
            let observed = cancellation.clone();
            let (event_tx, _event_rx) = mpsc::channel(256);

            let driver = FlowDriver::new(
                flow_id,
                FlowConfig::default_with_topology(topology.clone()),
                make_instances(&topology).await,
                make_streams(&topology, flow_id),
                TestInvoker::failing_with(error.clone()),
                NoopEventSink,
                cancellation,
                event_tx,
            );
            let (_, state, _) = driver.run().await;

            assert_eq!(state, FlowState::Failed, "for {error}");
            match observed.reason() {
                Some(CancellationReason::DownstreamError {
                    error: recorded, ..
                }) => assert_eq!(*recorded, error, "the recorded error was rewritten"),
                other => panic!("expected a DownstreamError for {error}, got {other:?}"),
            }
        }
    }

    /// A flow that completes normally records why, and it is not a failure.
    #[tokio::test]
    async fn a_completed_flow_records_source_completion() {
        let flow_id = FlowId::new(21);
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        let cancellation = FlowCancellation::new();
        let observed = cancellation.clone();
        let (event_tx, _event_rx) = mpsc::channel(256);

        let driver = FlowDriver::new(
            flow_id,
            FlowConfig::default_with_topology(topology.clone()),
            make_instances(&topology).await,
            make_streams(&topology, flow_id),
            TestInvoker::new(5),
            NoopEventSink,
            cancellation,
            event_tx,
        );
        let (_, state, _) = driver.run().await;

        assert_eq!(state, FlowState::Completed);
        assert_eq!(observed.reason(), Some(&CancellationReason::SourceComplete));

        let outcome = FlowOutcome {
            state,
            reason: observed.reason().cloned(),
            duration: None,
        };
        assert!(!outcome.failed());
        assert!(outcome.failing_component().is_none());
    }

    /// `FlowOutcome` is what the CLI reads to name the failure, so it must
    /// expose the component and the error rather than only the state.
    #[test]
    fn a_failed_outcome_names_the_component_and_the_error() {
        let outcome = FlowOutcome {
            state: FlowState::Failed,
            reason: Some(CancellationReason::DownstreamError {
                component: ComponentId::new(7),
                error: ProcessError::InvalidInput("bad".into()),
            }),
            duration: None,
        };

        assert!(outcome.failed());
        assert_eq!(outcome.failing_component(), Some(ComponentId::new(7)));
        assert_eq!(
            outcome.component_error(),
            Some(&ProcessError::InvalidInput("bad".into()))
        );
        assert!(outcome.to_string().contains("bad"));
    }

    /// An outcome with no reason must not claim one, and a non-failure must
    /// not be mistaken for a component error.
    #[test]
    fn an_outcome_without_a_component_error_reports_none() {
        let cancelled = FlowOutcome {
            state: FlowState::Cancelled,
            reason: Some(CancellationReason::OperatorRequest),
            duration: None,
        };
        assert!(!cancelled.failed());
        assert!(cancelled.failing_component().is_none());
        assert!(cancelled.component_error().is_none());

        let bare = FlowOutcome {
            state: FlowState::Completed,
            reason: None,
            duration: None,
        };
        assert_eq!(bare.to_string(), FlowState::Completed.to_string());
    }

    /// Every error variant must be recorded under its own category. They were
    /// all filed as `Internal`, which made a malformed input and a runtime bug
    /// indistinguishable in metrics and in traces.
    #[test]
    fn a_flow_error_is_categorised_by_the_error_it_carries() {
        use torvyn_types::ProcessErrorKind;

        let component = ComponentId::new(1);
        for (error, expected) in [
            (
                ProcessError::InvalidInput("x".into()),
                ProcessErrorKind::InvalidInput,
            ),
            (
                ProcessError::Unavailable("x".into()),
                ProcessErrorKind::Unavailable,
            ),
            (
                ProcessError::Internal("x".into()),
                ProcessErrorKind::Internal,
            ),
            (
                ProcessError::DeadlineExceeded,
                ProcessErrorKind::DeadlineExceeded,
            ),
            (ProcessError::Fatal("x".into()), ProcessErrorKind::Fatal),
        ] {
            let flow_err = FlowError::ComponentError {
                component,
                error: error.clone(),
            };
            assert_eq!(flow_err.kind(), expected, "for {error}");
            assert_eq!(flow_err.component(), Some(component));
        }

        // A component that missed its deadline is a deadline, not a bug.
        let timeout = FlowError::ComponentTimeout {
            component,
            timeout: Duration::from_secs(1),
        };
        assert_eq!(timeout.kind(), ProcessErrorKind::DeadlineExceeded);
        assert_eq!(timeout.component(), Some(component));

        // The reactor's own failures are internal, and blame no component.
        let internal = FlowError::Internal("reactor bug".into());
        assert_eq!(internal.kind(), ProcessErrorKind::Internal);
        assert!(internal.component().is_none());
    }

    /// A timeout must stay inside the five-variant model rather than being
    /// flattened into an internal error.
    #[test]
    fn a_timeout_becomes_a_deadline_exceeded_reason() {
        let component = ComponentId::new(4);
        let reason = cancellation_reason(
            &FlowError::ComponentTimeout {
                component,
                timeout: Duration::from_millis(50),
            },
            ComponentId::new(99),
        );
        assert_eq!(
            reason,
            CancellationReason::DownstreamError {
                component,
                error: ProcessError::DeadlineExceeded,
            }
        );
    }

    /// An error the runtime cannot attribute to a component is blamed on the
    /// stage that was executing, which is the best available answer.
    #[test]
    fn an_unattributable_error_blames_the_executing_stage() {
        let executing = ComponentId::new(3);
        let reason = cancellation_reason(&FlowError::Internal("boom".into()), executing);
        match reason {
            CancellationReason::DownstreamError { component, error } => {
                assert_eq!(component, executing);
                assert!(format!("{error}").contains("boom"));
            }
            other => panic!("expected DownstreamError, got {other:?}"),
        }

        // A full queue is its own reason too: it is between two components,
        // and neither of them returned an error.
        let (producer, consumer) = (ComponentId::new(1), ComponentId::new(2));
        let reason = cancellation_reason(
            &FlowError::QueueOverflow {
                stream: StreamId::new(0),
                producer,
                consumer,
                capacity: 16,
            },
            executing,
        );
        assert_eq!(
            reason,
            CancellationReason::QueueOverflow {
                producer,
                consumer,
                capacity: 16,
            }
        );

        // Resource exhaustion is its own reason, not a component's fault.
        let reason = cancellation_reason(
            &FlowError::ResourceExhausted {
                detail: "pool empty".into(),
            },
            executing,
        );
        assert_eq!(
            reason,
            CancellationReason::ResourceExhaustion {
                detail: "pool empty".into()
            }
        );
    }

    #[tokio::test]
    async fn test_flow_driver_lifecycle_state_transitions() {
        let invoker = TestInvoker::new(10);
        let flow_id = FlowId::new(7);

        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        let streams = make_streams(&topology, flow_id);
        let instances = make_instances(&topology).await;

        let config = FlowConfig::default_with_topology(topology.clone());
        let cancellation = FlowCancellation::new();
        let (event_tx, mut event_rx) = mpsc::channel(256);

        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            invoker,
            NoopEventSink,
            cancellation,
            event_tx,
        );

        let (_, state, _) = driver.run().await;

        // Collect all state transitions.
        let mut transitions = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            if let ReactorEvent::FlowStateChanged {
                old_state,
                new_state,
                ..
            } = event
            {
                transitions.push((old_state, new_state));
            }
        }

        // Verify: Instantiated -> Running -> Draining -> Completed
        assert!(transitions.contains(&(FlowState::Instantiated, FlowState::Running)));
        assert!(transitions.contains(&(FlowState::Running, FlowState::Draining)));
        assert_eq!(state, FlowState::Completed);
    }

    // -- Observability recording --

    /// An `EventSink` that keeps every invocation and span it is handed, so a
    /// test can assert on what the driver actually reported.
    #[derive(Default)]
    struct RecordingSink {
        invocations: std::sync::Mutex<Vec<(ComponentId, u64, u64)>>,
        spans: std::sync::Mutex<Vec<(ComponentId, u64, u64, u64)>>,
        elements_entered: std::sync::atomic::AtomicU64,
        deliveries: std::sync::atomic::AtomicU64,
        level: ObservabilityLevel,
    }

    impl RecordingSink {
        fn at(level: ObservabilityLevel) -> Arc<Self> {
            Arc::new(Self {
                level,
                ..Default::default()
            })
        }
    }

    impl EventSink for RecordingSink {
        fn record_invocation(
            &self,
            _flow_id: FlowId,
            component_id: ComponentId,
            start_ns: u64,
            end_ns: u64,
            _status: InvocationStatus,
        ) {
            self.invocations.lock().expect("invocations mutex").push((
                component_id,
                start_ns,
                end_ns,
            ));
        }

        fn record_element_transfer(&self, _: FlowId, _: StreamId, _: u64, _: u32) {}

        fn record_backpressure(&self, _: FlowId, _: StreamId, _: bool, _: u32, _: u64) {}

        fn record_copy(
            &self,
            _: FlowId,
            _: torvyn_types::ResourceId,
            _: ComponentId,
            _: ComponentId,
            _: u64,
            _: torvyn_types::CopyReason,
        ) {
        }

        fn record_element_entered(&self, _flow_id: FlowId) {
            self.elements_entered
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        fn record_flow_latency(&self, _flow_id: FlowId, _latency_ns: u64) {
            self.deliveries
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        fn record_element_span(
            &self,
            _flow_id: FlowId,
            component_id: ComponentId,
            element_sequence: u64,
            start_ns: u64,
            end_ns: u64,
            _status: InvocationStatus,
        ) {
            if self.level != ObservabilityLevel::Diagnostic {
                return;
            }
            self.spans.lock().expect("spans mutex").push((
                component_id,
                element_sequence,
                start_ns,
                end_ns,
            ));
        }

        fn level(&self) -> ObservabilityLevel {
            self.level
        }
    }

    async fn run_recorded(
        element_count: u64,
        three_stage: bool,
        level: ObservabilityLevel,
    ) -> Arc<RecordingSink> {
        let sink = RecordingSink::at(level);
        let flow_id = FlowId::new(1);
        let topology = if three_stage {
            FlowTopology {
                stages: vec![source_stage(1), processor_stage(2), sink_stage(3)],
                connections: vec![conn(0, 1), conn(1, 2)],
            }
        } else {
            FlowTopology {
                stages: vec![source_stage(1), sink_stage(2)],
                connections: vec![conn(0, 1)],
            }
        };
        topology.validate().unwrap();

        let streams = make_streams(&topology, flow_id);
        let instances = make_instances(&topology).await;
        let config = FlowConfig::default_with_topology(topology.clone());
        let (event_tx, _event_rx) = mpsc::channel(1024);

        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            TestInvoker::new(element_count),
            Arc::clone(&sink),
            FlowCancellation::new(),
            event_tx,
        );
        let (_, state, _) = driver.run().await;
        assert_eq!(state, FlowState::Completed);
        sink
    }

    /// Regression test. `record_invocation` is documented to take absolute
    /// epoch timestamps, and every sink derives the invocation's duration
    /// from `end_ns - start_ns`.
    ///
    /// The driver used to pass `start.elapsed()` and
    /// `(start + duration).elapsed()` — both of which measure time *since* an
    /// instant, not a point in time. That made `start_ns` roughly the
    /// invocation's duration and `end_ns` roughly zero, so every sink
    /// computing `end_ns - start_ns` saturated to 0 and the per-component
    /// processing-time histogram recorded nothing but zeros.
    #[tokio::test]
    async fn test_record_invocation_reports_ordered_epoch_timestamps() {
        let before = torvyn_types::current_timestamp_ns();
        let sink = run_recorded(50, false, ObservabilityLevel::Production).await;
        let after = torvyn_types::current_timestamp_ns();

        let invocations = sink.invocations.lock().expect("invocations mutex");
        assert!(
            !invocations.is_empty(),
            "the driver must report its invocations"
        );

        for (component_id, start_ns, end_ns) in invocations.iter().copied() {
            assert!(
                end_ns >= start_ns,
                "component {component_id}: end_ns ({end_ns}) precedes start_ns ({start_ns});                  a sink computing end - start would saturate to zero"
            );
            assert!(
                start_ns >= before && end_ns <= after,
                "component {component_id}: [{start_ns}, {end_ns}] falls outside the run's                  wall-clock window [{before}, {after}] — these are not epoch timestamps"
            );
            assert!(
                end_ns.saturating_sub(start_ns) < 10_000_000_000,
                "component {component_id}: implausible duration {} ns",
                end_ns.saturating_sub(start_ns),
            );
        }
    }

    /// Regression test. Elements were counted in `record_invocation`, which
    /// fires once per stage per element plus once for the source's final,
    /// empty pull: a three-stage flow of N elements reported 3N + 1 of them,
    /// and `torvyn run` and `torvyn bench` printed three times the real
    /// throughput.
    #[tokio::test]
    async fn test_each_element_is_recorded_once_at_entry_and_once_per_delivery() {
        use std::sync::atomic::Ordering;
        const ELEMENTS: u64 = 25;

        for three_stage in [false, true] {
            let sink = run_recorded(ELEMENTS, three_stage, ObservabilityLevel::Production).await;
            let stages = if three_stage { 3 } else { 2 };

            assert_eq!(sink.elements_entered.load(Ordering::Relaxed), ELEMENTS);
            assert_eq!(sink.deliveries.load(Ordering::Relaxed), ELEMENTS);
            // What used to be reported as the element count: one invocation
            // per stage per element, the source's final empty pull, and the
            // sink's `complete`.
            assert_eq!(
                sink.invocations.lock().expect("invocations mutex").len() as u64,
                stages * ELEMENTS + 2,
            );
        }
    }

    /// The mock invoker returns immediately, so most invocations are shorter
    /// than a nanosecond and legitimately round to zero. The point of this
    /// test is that the reported durations are not *uniformly* zero, which is
    /// what the old arithmetic guaranteed.
    #[tokio::test]
    async fn test_reported_durations_are_not_uniformly_zero() {
        let sink = run_recorded(200, true, ObservabilityLevel::Production).await;
        let invocations = sink.invocations.lock().expect("invocations mutex");
        let nonzero = invocations
            .iter()
            .filter(|(_, start, end)| end.saturating_sub(*start) > 0)
            .count();
        assert!(
            nonzero > 0,
            "every one of {} invocations reported a zero duration",
            invocations.len(),
        );
    }

    #[tokio::test]
    async fn test_spans_are_recorded_at_diagnostic_level() {
        const ELEMENTS: u64 = 20;
        let sink = run_recorded(ELEMENTS, true, ObservabilityLevel::Diagnostic).await;
        let spans = sink.spans.lock().expect("spans mutex");

        // Source, processor, and sink each handle every element once.
        assert_eq!(
            spans.len() as u64,
            ELEMENTS * 3,
            "expected one span per stage per element"
        );

        for (component_id, _sequence, start_ns, end_ns) in spans.iter().copied() {
            assert!(
                end_ns >= start_ns,
                "component {component_id}: span ends before it starts"
            );
        }

        // Every element must be traceable end to end. Origin sequences are
        // drawn from a counter shared by every emit site, so in a three-stage
        // flow the source's elements are numbered 0, 2, 4, ... rather than
        // 0, 1, 2, ... — what matters is that there are exactly `ELEMENTS` of
        // them and that each is seen by all three stages, which is what lets
        // a trace group three spans into one element's journey.
        let mut by_element: std::collections::BTreeMap<u64, std::collections::HashSet<u64>> =
            std::collections::BTreeMap::new();
        for (component_id, sequence, _, _) in spans.iter().copied() {
            by_element
                .entry(sequence)
                .or_default()
                .insert(component_id.as_u64());
        }
        assert_eq!(
            by_element.len() as u64,
            ELEMENTS,
            "expected {ELEMENTS} distinct traced elements, got {}",
            by_element.len()
        );
        for (sequence, stages) in &by_element {
            assert_eq!(
                stages.len(),
                3,
                "element {sequence} was seen by components {stages:?}, expected all three stages"
            );
        }
    }

    #[tokio::test]
    async fn test_no_spans_below_diagnostic_level() {
        let sink = run_recorded(20, true, ObservabilityLevel::Production).await;
        assert!(
            sink.spans.lock().expect("spans mutex").is_empty(),
            "Production level must not retain per-element spans"
        );
    }

    /// A source must be told when the stream it feeds becomes congested, and
    /// again when it drains.
    ///
    /// The runtime detected the transition, counted it, emitted an
    /// observability event, and logged it — and never delivered it. The
    /// contract declares `notify-backpressure`, the host bindgen generates the
    /// call, every template and example implements it, and the reference says
    /// it is "called by the runtime between `pull()` invocations". Nothing
    /// called it.
    ///
    /// Declining to call `pull` already stops a source that generates its data
    /// inside `pull`. It does not stop one holding an external subscription,
    /// which is the case this signal exists for.
    #[tokio::test]
    async fn a_source_is_told_when_its_stream_congests_and_drains() {
        let flow_id = FlowId::new(30);
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        // Capacity 1: the source's first element fills the queue, and the
        // sink's consumption empties it, so both transitions are forced.
        let streams = make_streams_with_capacity(&topology, flow_id, 1);
        let (event_tx, _event_rx) = mpsc::channel(256);
        let invoker = Arc::new(TestInvoker::new(4));

        let driver = FlowDriver::new(
            flow_id,
            FlowConfig::default_with_topology(topology.clone()),
            make_instances(&topology).await,
            streams,
            Arc::clone(&invoker),
            NoopEventSink,
            FlowCancellation::new(),
            event_tx,
        );
        let (_, state, _) = driver.run().await;
        assert_eq!(state, FlowState::Completed);

        let signals = invoker.backpressure_signals();
        assert!(
            !signals.is_empty(),
            "the source was never told about backpressure"
        );

        // Every signal must reach the source — it is the only stage that
        // exports the hook, and the only one feeding this stream.
        for (component_id, _) in &signals {
            assert_eq!(
                *component_id,
                ComponentId::new(1),
                "a signal was delivered to a stage that is not the producer"
            );
        }

        assert!(
            signals.iter().any(|(_, s)| *s == BackpressureSignal::Pause),
            "congestion was never signalled: {signals:?}"
        );
        assert!(
            signals.iter().any(|(_, s)| *s == BackpressureSignal::Ready),
            "release was never signalled, so a paused source would never resume: {signals:?}"
        );
    }

    /// Signals must alternate. A source that receives two `Pause`es without an
    /// intervening `Ready` has been told to stop twice and to resume never,
    /// which is what a mechanism missing its hysteresis would produce.
    #[tokio::test]
    async fn backpressure_signals_alternate() {
        let flow_id = FlowId::new(31);
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        let (event_tx, _event_rx) = mpsc::channel(256);
        let invoker = Arc::new(TestInvoker::new(8));

        let driver = FlowDriver::new(
            flow_id,
            FlowConfig::default_with_topology(topology.clone()),
            make_instances(&topology).await,
            make_streams_with_capacity(&topology, flow_id, 1),
            Arc::clone(&invoker),
            NoopEventSink,
            FlowCancellation::new(),
            event_tx,
        );
        driver.run().await;

        let signals = invoker.backpressure_signals();
        assert!(
            signals.len() >= 2,
            "expected several transitions: {signals:?}"
        );
        for pair in signals.windows(2) {
            assert_ne!(
                pair[0].1, pair[1].1,
                "consecutive identical signals: {signals:?}"
            );
        }
        assert_eq!(
            signals[0].1,
            BackpressureSignal::Pause,
            "the first signal must be congestion, not release: {signals:?}"
        );
    }

    /// A pipeline whose queue never fills must not notify at all. A signal
    /// sent without congestion would have a well-behaved source throttling
    /// itself for no reason.
    #[tokio::test]
    async fn an_uncongested_pipeline_notifies_nothing() {
        let flow_id = FlowId::new(32);
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        let (event_tx, _event_rx) = mpsc::channel(256);
        let invoker = Arc::new(TestInvoker::new(4));

        let driver = FlowDriver::new(
            flow_id,
            FlowConfig::default_with_topology(topology.clone()),
            make_instances(&topology).await,
            // The default capacity of 64 is never reached by a driver that
            // executes one stage per iteration.
            make_streams(&topology, flow_id),
            Arc::clone(&invoker),
            NoopEventSink,
            FlowCancellation::new(),
            event_tx,
        );
        driver.run().await;

        assert!(
            invoker.backpressure_signals().is_empty(),
            "an uncongested pipeline signalled backpressure: {:?}",
            invoker.backpressure_signals()
        );
    }

    /// The signal belongs to the stage feeding the congested stream. A
    /// processor in the middle is not a source and exports no hook, so it must
    /// be skipped rather than called.
    #[tokio::test]
    async fn only_the_producing_source_is_notified() {
        let flow_id = FlowId::new(33);
        let topology = FlowTopology {
            stages: vec![source_stage(1), processor_stage(2), sink_stage(3)],
            connections: vec![conn(0, 1), conn(1, 2)],
        };
        topology.validate().unwrap();

        let (event_tx, _event_rx) = mpsc::channel(256);
        let invoker = Arc::new(TestInvoker::new(6));

        let driver = FlowDriver::new(
            flow_id,
            FlowConfig::default_with_topology(topology.clone()),
            make_instances(&topology).await,
            make_streams_with_capacity(&topology, flow_id, 1),
            Arc::clone(&invoker),
            NoopEventSink,
            FlowCancellation::new(),
            event_tx,
        );
        driver.run().await;

        let signals = invoker.backpressure_signals();
        assert!(!signals.is_empty(), "no transition occurred at all");
        for (component_id, signal) in &signals {
            assert_eq!(
                *component_id,
                ComponentId::new(1),
                "{signal:?} went to a stage that is not the source"
            );
        }
    }

    /// The producer index is the inverse of `outputs`, and getting it wrong
    /// would send every signal to the wrong component.
    #[test]
    fn the_stream_index_maps_each_stream_to_its_producer() {
        let topology = FlowTopology {
            stages: vec![source_stage(1), processor_stage(2), sink_stage(3)],
            connections: vec![conn(0, 1), conn(1, 2)],
        };
        topology.validate().unwrap();

        let streams = make_streams(&topology, FlowId::new(34));
        let index = StreamIndex::build(&topology, &streams);

        assert_eq!(index.producers, vec![0, 1]);
        for (stream_idx, &stage_idx) in index.producers.iter().enumerate() {
            assert!(
                index.outputs[stage_idx].contains(&stream_idx),
                "stream {stream_idx} claims stage {stage_idx} produces it, but that stage's \
                 outputs are {:?}",
                index.outputs[stage_idx]
            );
        }
    }

    // -- End of stream: `sink.complete` and `lifecycle.teardown` --

    /// Run `topology` with `invoker` until it ends, and return how it ended.
    ///
    /// `configure` adjusts the flow's configuration first; `cancellation` is
    /// the token the driver watches, so a test can cancel the flow through it.
    async fn run_to_end(
        flow_id: u64,
        topology: FlowTopology,
        invoker: &Arc<TestInvoker>,
        configure: impl FnOnce(&mut FlowConfig),
        cancellation: FlowCancellation,
    ) -> (FlowState, Option<CancellationReason>, FlowCompletionStats) {
        run_to_end_with_capacity(flow_id, topology, 64, invoker, configure, cancellation).await
    }

    /// [`run_to_end`], with every queue holding at most `capacity` elements.
    async fn run_to_end_with_capacity(
        flow_id: u64,
        topology: FlowTopology,
        capacity: usize,
        invoker: &Arc<TestInvoker>,
        configure: impl FnOnce(&mut FlowConfig),
        cancellation: FlowCancellation,
    ) -> (FlowState, Option<CancellationReason>, FlowCompletionStats) {
        topology.validate().unwrap();
        let flow_id = FlowId::new(flow_id);
        let mut config = FlowConfig::default_with_topology(topology.clone());
        configure(&mut config);
        let (event_tx, _event_rx) = mpsc::channel(1024);
        let driver = FlowDriver::new(
            flow_id,
            config,
            make_instances(&topology).await,
            make_streams_with_capacity(&topology, flow_id, capacity),
            Arc::clone(invoker),
            NoopEventSink,
            cancellation.clone(),
            event_tx,
        );
        let (_, state, stats) = driver.run().await;
        (state, cancellation.reason().cloned(), stats)
    }

    fn three_stage() -> FlowTopology {
        FlowTopology {
            stages: vec![source_stage(1), processor_stage(2), sink_stage(3)],
            connections: vec![conn(0, 1), conn(1, 2)],
        }
    }

    /// The contract's end of stream. A sink is told its stream is over once,
    /// after its last element — that is where a sink that batches its writes
    /// delivers the last batch — and then every component is torn down,
    /// sinks first. The runtime used to do neither: the driver drained its
    /// queues and returned, and the components were dropped without a word.
    #[tokio::test]
    async fn a_completed_flow_completes_its_sink_then_tears_every_component_down() {
        const ELEMENTS: u64 = 50;
        let invoker = Arc::new(TestInvoker::new(ELEMENTS));

        let (state, reason, stats) =
            run_to_end(40, three_stage(), &invoker, |_| {}, FlowCancellation::new()).await;

        assert_eq!(state, FlowState::Completed);
        assert_eq!(reason, Some(CancellationReason::SourceComplete));
        assert_eq!(invoker.pushes() as u64, ELEMENTS);
        assert!(
            invoker.completed_after_every_push(),
            "{:?}",
            invoker.calls()
        );
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
        // `complete` is an invocation of the sink, like each `push`.
        let sink = &stats.component_stats[&ComponentId::new(3)];
        assert_eq!(sink.invocations, ELEMENTS + 1);
        assert_eq!(sink.errors, 0);
    }

    /// Every sink of a fan-out is completed, and each only once.
    #[tokio::test]
    async fn every_sink_of_a_fan_out_is_completed_once() {
        let invoker = Arc::new(TestInvoker::new(10));
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2), sink_stage(3)],
            connections: vec![conn(0, 1), conn(0, 2)],
        };

        let (state, _, _) =
            run_to_end(41, topology, &invoker, |_| {}, FlowCancellation::new()).await;

        assert_eq!(state, FlowState::Completed);
        assert_eq!(invoker.pushes(), 20, "each element reaches both sinks");
        assert!(
            invoker.completed_after_every_push(),
            "{:?}",
            invoker.calls()
        );
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(2)),
                Call::Complete(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// Teardown follows the flow's topology, not the order its stages were
    /// listed in: a manifest may name its sink first, and the sink is still
    /// torn down before the source that fed it.
    #[tokio::test]
    async fn teardown_order_is_reverse_topological_whatever_the_stage_order() {
        let invoker = Arc::new(TestInvoker::new(5));
        let topology = FlowTopology {
            stages: vec![sink_stage(1), source_stage(2)],
            connections: vec![conn(1, 0)],
        };

        let (state, _, _) =
            run_to_end(42, topology, &invoker, |_| {}, FlowCancellation::new()).await;

        assert_eq!(state, FlowState::Completed);
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(1)),
                Call::Teardown(ComponentId::new(1)),
                Call::Teardown(ComponentId::new(2)),
            ]
        );
    }

    /// A sink that cannot flush has not delivered what it accepted, so the
    /// flow failed — and says which sink, and why.
    #[tokio::test]
    async fn a_sink_that_cannot_complete_fails_the_flow() {
        let error = ProcessError::Internal("disk full".into());
        let invoker = Arc::new(TestInvoker::new(8).completing(3, Completion::Fail(error.clone())));

        let (state, reason, stats) =
            run_to_end(43, three_stage(), &invoker, |_| {}, FlowCancellation::new()).await;

        assert_eq!(state, FlowState::Failed);
        assert_eq!(
            reason,
            Some(CancellationReason::DownstreamError {
                component: ComponentId::new(3),
                error,
            })
        );
        let sink = &stats.component_stats[&ComponentId::new(3)];
        assert_eq!(sink.errors, 1, "the failed flush is the sink's error");
        // A failed flush does not excuse the components from teardown.
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// One sink's failed flush is no reason to discard what another holds:
    /// every sink is completed, and the flow fails with the first failure.
    #[tokio::test]
    async fn every_sink_is_completed_even_after_one_fails() {
        let invoker = Arc::new(
            TestInvoker::new(4)
                .completing(2, Completion::Fail(ProcessError::Fatal("first".into())))
                .completing(3, Completion::Fail(ProcessError::Fatal("second".into()))),
        );
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2), sink_stage(3)],
            connections: vec![conn(0, 1), conn(0, 2)],
        };

        let (state, reason, _) =
            run_to_end(44, topology, &invoker, |_| {}, FlowCancellation::new()).await;

        assert_eq!(state, FlowState::Failed);
        assert_eq!(
            reason,
            Some(CancellationReason::DownstreamError {
                component: ComponentId::new(2),
                error: ProcessError::Fatal("first".into()),
            })
        );
        let completed: Vec<Call> = invoker
            .lifecycle()
            .into_iter()
            .filter(|call| matches!(call, Call::Complete(_)))
            .collect();
        assert_eq!(
            completed,
            vec![
                Call::Complete(ComponentId::new(2)),
                Call::Complete(ComponentId::new(3))
            ]
        );
    }

    /// `complete` is bounded like any other invocation. A sink that never
    /// returns from it missed its deadline, and the flow ends anyway.
    #[tokio::test]
    async fn a_sink_that_never_completes_misses_its_deadline() {
        let invoker = Arc::new(TestInvoker::new(3).completing(2, Completion::Hang));
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };

        let started = Instant::now();
        let (state, reason, _) = run_to_end(
            45,
            topology,
            &invoker,
            |config| config.timeouts.component_invocation_timeout = Duration::from_millis(50),
            FlowCancellation::new(),
        )
        .await;

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(state, FlowState::Failed);
        assert_eq!(
            reason,
            Some(CancellationReason::DownstreamError {
                component: ComponentId::new(2),
                error: ProcessError::DeadlineExceeded,
            })
        );
        // The hung sink is still torn down, and so is the source.
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// Teardown is best-effort: a component that never returns from it is
    /// abandoned after the invocation timeout, the next is still torn down,
    /// and the flow keeps the end it had.
    #[tokio::test]
    async fn a_component_that_never_finishes_teardown_is_abandoned() {
        let invoker = Arc::new(TestInvoker::new(3).hanging_in_teardown());
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };

        let started = Instant::now();
        let (state, reason, _) = run_to_end(
            46,
            topology,
            &invoker,
            |config| config.timeouts.component_invocation_timeout = Duration::from_millis(50),
            FlowCancellation::new(),
        )
        .await;

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(state, FlowState::Completed);
        assert_eq!(reason, Some(CancellationReason::SourceComplete));
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// A flow stopped on request drains its queues, and nothing more will
    /// reach its sinks: they are completed. A source that never ends — the
    /// streaming case — only ever stops this way, so without this its sinks
    /// would never be told to flush.
    #[tokio::test]
    async fn a_flow_stopped_on_request_completes_its_sinks() {
        let invoker = Arc::new(TestInvoker::new(u64::MAX));
        let cancellation = FlowCancellation::new();
        let stopper = cancellation.clone();
        let stop = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stopper.cancel(CancellationReason::OperatorRequest);
        });

        let (state, reason, _) =
            run_to_end(47, three_stage(), &invoker, |_| {}, cancellation).await;
        stop.await.unwrap();

        assert_eq!(state, FlowState::Cancelled);
        assert_eq!(reason, Some(CancellationReason::OperatorRequest));
        assert!(invoker.pushes() > 0, "the flow ran before it was stopped");
        assert!(
            invoker.completed_after_every_push(),
            "{:?}",
            invoker.lifecycle()
        );
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// A flow stopped on request whose sink then cannot flush did not end
    /// as asked: it failed, and the sink's error is the reason it reports.
    #[tokio::test]
    async fn a_failed_flush_while_stopping_on_request_fails_the_flow() {
        let error = ProcessError::Internal("connection reset".into());
        let invoker =
            Arc::new(TestInvoker::new(u64::MAX).completing(3, Completion::Fail(error.clone())));
        let cancellation = FlowCancellation::new();
        let stopper = cancellation.clone();
        let stop = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stopper.cancel(CancellationReason::OperatorRequest);
        });

        let (state, reason, _) =
            run_to_end(48, three_stage(), &invoker, |_| {}, cancellation).await;
        stop.await.unwrap();

        assert_eq!(state, FlowState::Failed);
        assert_eq!(
            reason,
            Some(CancellationReason::DownstreamError {
                component: ComponentId::new(3),
                error,
            })
        );
    }

    /// A flow that failed did not complete, and its sinks are not told it
    /// did: a sink that commits on `complete` would otherwise commit a
    /// partial result. Every component is still torn down, and the failure
    /// that ended the flow is the one it reports.
    #[tokio::test]
    async fn a_failed_flow_tears_down_without_completing_its_sinks() {
        let error = ProcessError::InvalidInput("bad record".into());
        let invoker = Arc::new(TestInvoker::failing_with(error.clone()));

        let (state, reason, _) =
            run_to_end(49, three_stage(), &invoker, |_| {}, FlowCancellation::new()).await;

        assert_eq!(state, FlowState::Failed);
        assert_eq!(
            reason,
            Some(CancellationReason::DownstreamError {
                component: ComponentId::new(1),
                error,
            })
        );
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Teardown(ComponentId::new(3)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// A flow that missed its deadline failed too: no completion, but
    /// teardown.
    #[tokio::test]
    async fn a_flow_past_its_deadline_tears_down_without_completing() {
        let invoker = Arc::new(TestInvoker::new(u64::MAX));
        let flow_id = FlowId::new(50);
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        // No demand, so the flow waits — which is where the driver checks its
        // deadline.
        let mut streams = make_streams(&topology, flow_id);
        streams[0].demand = 0;
        let mut config = FlowConfig::default_with_topology(topology.clone());
        config.timeouts.flow_deadline = Some(Duration::from_millis(30));
        let cancellation = FlowCancellation::new();
        let (event_tx, _event_rx) = mpsc::channel(256);
        let driver = FlowDriver::new(
            flow_id,
            config,
            make_instances(&topology).await,
            streams,
            Arc::clone(&invoker),
            NoopEventSink,
            cancellation.clone(),
            event_tx,
        );

        let (_, state, _) = driver.run().await;
        let reason = cancellation.reason().cloned();

        assert_eq!(state, FlowState::Failed);
        assert!(
            matches!(reason, Some(CancellationReason::Timeout { .. })),
            "{reason:?}"
        );
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// A sink that fails while a stopped flow drains fails the flow, and is
    /// not told that its stream completed. Its error used to be discarded, and
    /// the flow reported as cancelled.
    #[tokio::test]
    async fn a_sink_failing_while_the_flow_drains_fails_it() {
        const QUEUED: u64 = 3;
        let invoker = Arc::new(TestInvoker::failing_with(ProcessError::Internal(
            "disk full".into(),
        )));
        let flow_id = FlowId::new(51);
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        };
        topology.validate().unwrap();

        // Elements already queued for the sink when the flow is stopped, from
        // a source that has finished, so draining has only the sink to run.
        let mut streams = make_streams(&topology, flow_id);
        streams[0].producer_complete = true;
        for k in 0..QUEUED {
            let queued = streams[0].queue.push(StreamElementRef {
                sequence: k,
                origin_sequence: k,
                buffer_handle: BufferHandle::new(ResourceId::new(k as u32, 0)),
                meta: ElementMeta::new(k, 0, String::new()),
                enqueued_at: Instant::now(),
            });
            assert!(matches!(queued, PushResult::Ok));
        }
        let cancellation = FlowCancellation::new();
        cancellation.cancel(CancellationReason::OperatorRequest);
        let (event_tx, _event_rx) = mpsc::channel(256);
        let driver = FlowDriver::new(
            flow_id,
            FlowConfig::default_with_topology(topology.clone()),
            make_instances(&topology).await,
            streams,
            Arc::clone(&invoker),
            NoopEventSink,
            cancellation.clone(),
            event_tx,
        );

        let (_, state, _) = driver.run().await;

        assert_eq!(state, FlowState::Failed);
        assert_eq!(
            cancellation.reason(),
            Some(&CancellationReason::DownstreamError {
                component: ComponentId::new(2),
                error: ProcessError::Internal("disk full".into()),
            })
        );
        assert_eq!(invoker.pushes(), QUEUED as usize, "draining went on");
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    // -- A sink that answers `pause` --
    //
    // These run on a paused clock: the runtime jumps to the next timer
    // whenever every task is waiting, so a pause costs no real time and every
    // instant recorded is exact.

    /// Two stages: a source of `elements` elements feeding the sink, 2.
    fn source_to_sink() -> FlowTopology {
        FlowTopology {
            stages: vec![source_stage(1), sink_stage(2)],
            connections: vec![conn(0, 1)],
        }
    }

    /// Set the sink pause backoff of a flow to `initial`, doubling to `max`.
    fn backoff(initial: Duration, max: Duration) -> impl FnOnce(&mut FlowConfig) {
        move |config| {
            config.sink_pause = SinkPauseConfig {
                initial_backoff: initial,
                max_backoff: max,
            }
        }
    }

    const MS: Duration = Duration::from_millis(1);

    /// More elements than a paused flow gets through, for a test that stops
    /// the flow while its sink is paused. Not endless: should the driver
    /// ignore the pause, the flow then ends and the test fails, rather than
    /// running forever on a clock that only advances when the driver waits.
    const PLENTY: u64 = 1_000;

    /// The sink-side half of the contract's backpressure: `pause` means
    /// "accepted, but pause upstream delivery". The answer used to be
    /// discarded, and the next element followed at once.
    #[tokio::test(start_paused = true)]
    async fn a_sink_that_asks_to_pause_gets_nothing_until_its_pause_ends() {
        let invoker = Arc::new(TestInvoker::new(20).pausing(2, |accepted| accepted == 4));

        let (state, _, _) = run_to_end(
            60,
            source_to_sink(),
            &invoker,
            backoff(10 * MS, 1_000 * MS),
            FlowCancellation::new(),
        )
        .await;

        assert_eq!(state, FlowState::Completed);
        assert_eq!(
            invoker.elements_delivered_to(2),
            (0..20).collect::<Vec<_>>()
        );
        let gaps = invoker.gaps_at(2);
        assert!(
            gaps[4] >= 10 * MS && gaps[4] < 20 * MS,
            "the sink paused after its fifth element, yet the sixth followed after {:?}",
            gaps[4]
        );
        for (k, gap) in gaps.iter().enumerate().filter(|&(k, _)| k != 4) {
            assert!(
                *gap < MS,
                "element {} waited {gap:?} after a `ready`",
                k + 1
            );
        }
    }

    /// A sink that keeps answering `pause` waits twice as long each time, up
    /// to the maximum, and one `ready` starts it over.
    #[tokio::test(start_paused = true)]
    async fn consecutive_pauses_back_off_to_the_maximum_and_ready_starts_over() {
        // Pauses after its first six elements, and again after its ninth.
        let invoker =
            Arc::new(TestInvoker::new(12).pausing(2, |accepted| accepted < 6 || accepted == 8));

        let (state, _, _) = run_to_end(
            61,
            source_to_sink(),
            &invoker,
            backoff(10 * MS, 40 * MS),
            FlowCancellation::new(),
        )
        .await;

        assert_eq!(state, FlowState::Completed);
        let expected = [10, 20, 40, 40, 40, 40, 0, 0, 10, 0, 0].map(|ms| ms * MS);
        let gaps = invoker.gaps_at(2);
        assert_eq!(gaps.len(), expected.len());
        for (k, (gap, expected)) in gaps.iter().zip(expected).enumerate() {
            assert!(
                *gap >= expected && *gap < expected + 5 * MS,
                "element {} followed after {gap:?}, not {expected:?}: {gaps:?}",
                k + 1
            );
        }
    }

    /// While the sink is paused its queue fills, and from there the
    /// backpressure a slow sink would cause takes over: the source is no
    /// longer pulled, and hears `pause` and then `ready`.
    #[tokio::test(start_paused = true)]
    async fn a_paused_sink_fills_its_queue_and_holds_its_source_back() {
        const CAPACITY: usize = 4;
        let invoker = Arc::new(TestInvoker::new(20).pausing(2, |accepted| accepted == 0));

        let (state, _, stats) = run_to_end_with_capacity(
            62,
            source_to_sink(),
            CAPACITY,
            &invoker,
            backoff(10 * MS, 1_000 * MS),
            FlowCancellation::new(),
        )
        .await;

        assert_eq!(state, FlowState::Completed);
        let stream = &stats.stream_stats[&StreamId::new(0)];
        assert_eq!(stream.peak_queue_depth, CAPACITY as u32);
        assert_eq!(stream.backpressure_events, 1);
        assert_eq!(
            invoker.backpressure_signals(),
            vec![
                (ComponentId::new(1), BackpressureSignal::Pause),
                (ComponentId::new(1), BackpressureSignal::Ready),
            ]
        );
        assert_eq!(
            invoker.elements_delivered_to(2),
            (0..20).collect::<Vec<_>>()
        );
    }

    /// The same flow without the pause never fills its queue, which is why
    /// the backpressure above is the pause's doing.
    #[tokio::test(start_paused = true)]
    async fn a_sink_that_never_pauses_never_fills_its_queue() {
        let invoker = Arc::new(TestInvoker::new(20));

        let (state, _, stats) = run_to_end_with_capacity(
            63,
            source_to_sink(),
            4,
            &invoker,
            |_| {},
            FlowCancellation::new(),
        )
        .await;

        assert_eq!(state, FlowState::Completed);
        let stream = &stats.stream_stats[&StreamId::new(0)];
        assert_eq!(stream.peak_queue_depth, 1);
        assert_eq!(stream.backpressure_events, 0);
        assert!(invoker.backpressure_signals().is_empty());
    }

    /// Pausing loses nothing and reorders nothing, through a processor and
    /// over many rounds of backpressure; and the sink is completed after its
    /// last element, as ever.
    #[tokio::test(start_paused = true)]
    async fn a_sink_that_pauses_often_still_gets_every_element_in_order() {
        const ELEMENTS: u64 = 60;
        let invoker = Arc::new(TestInvoker::new(ELEMENTS).pausing(3, |accepted| accepted % 3 == 2));

        let (state, reason, stats) = run_to_end_with_capacity(
            64,
            three_stage(),
            4,
            &invoker,
            backoff(MS, 8 * MS),
            FlowCancellation::new(),
        )
        .await;

        assert_eq!(state, FlowState::Completed);
        assert_eq!(reason, Some(CancellationReason::SourceComplete));
        assert_eq!(
            invoker.elements_delivered_to(3),
            (0..ELEMENTS as u32).collect::<Vec<_>>()
        );
        assert!(
            invoker.completed_after_every_push(),
            "{:?}",
            invoker.lifecycle()
        );
        assert!(stats.total_backpressure_events > 1, "{stats:?}");
        let signals = invoker.backpressure_signals();
        for pair in signals.windows(2) {
            assert_ne!(pair[0].1, pair[1].1, "{signals:?}");
        }
    }

    /// A pause asks for no more elements. When there are none, the flow
    /// ends at once rather than waiting the pause out.
    #[tokio::test(start_paused = true)]
    async fn a_pause_after_the_last_element_does_not_hold_up_the_end() {
        let invoker = Arc::new(TestInvoker::new(3).pausing(2, |accepted| accepted == 2));
        let started = tokio::time::Instant::now();

        let (state, _, _) = run_to_end(
            65,
            source_to_sink(),
            &invoker,
            backoff(500 * MS, 500 * MS),
            FlowCancellation::new(),
        )
        .await;

        assert_eq!(state, FlowState::Completed);
        assert_eq!(invoker.elements_delivered_to(2), vec![0, 1, 2]);
        assert!(started.elapsed() < 500 * MS, "{:?}", started.elapsed());
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// A flow stopped on request while its sink is paused stops at once,
    /// and what is already queued for the sink still reaches it, once its
    /// pause is over: it asked for time, not to lose elements.
    #[tokio::test(start_paused = true)]
    async fn a_flow_stopped_during_a_pause_delivers_its_queue_when_the_pause_ends() {
        const CAPACITY: usize = 4;
        let invoker = Arc::new(TestInvoker::new(PLENTY).pausing(2, |accepted| accepted == 0));
        let cancellation = FlowCancellation::new();
        let stopper = cancellation.clone();
        let started = tokio::time::Instant::now();
        let stop = tokio::spawn(async move {
            tokio::time::sleep(10 * MS).await;
            stopper.cancel(CancellationReason::OperatorRequest);
        });

        let (state, reason, _) = run_to_end_with_capacity(
            66,
            source_to_sink(),
            CAPACITY,
            &invoker,
            backoff(50 * MS, 1_000 * MS),
            cancellation,
        )
        .await;
        stop.await.unwrap();

        assert_eq!(state, FlowState::Cancelled);
        assert_eq!(reason, Some(CancellationReason::OperatorRequest));
        // The first element, then the queue that filled behind the pause.
        assert_eq!(invoker.elements_delivered_to(2), vec![0, 1, 2, 3, 4]);
        let deliveries = invoker.deliveries_to(2);
        assert!(deliveries[1].at - started >= 50 * MS);
        assert!(
            invoker.completed_after_every_push(),
            "{:?}",
            invoker.lifecycle()
        );
    }

    /// Waiting for a paused sink while the flow drains is bounded by the
    /// drain timeout, like any other part of draining: a sink pausing for
    /// longer than that loses what was queued for it, and the flow still ends.
    /// It ends failed, saying how much was lost; it used to end `Cancelled`,
    /// as though everything had been delivered.
    #[tokio::test(start_paused = true)]
    async fn a_pause_longer_than_the_drain_timeout_does_not_keep_the_flow_alive() {
        let invoker = Arc::new(TestInvoker::new(PLENTY).pausing(2, |accepted| accepted == 0));
        let cancellation = FlowCancellation::new();
        let stopper = cancellation.clone();
        let started = tokio::time::Instant::now();
        let stop = tokio::spawn(async move {
            tokio::time::sleep(10 * MS).await;
            stopper.cancel(CancellationReason::OperatorRequest);
        });

        let (state, reason, _) = run_to_end_with_capacity(
            67,
            source_to_sink(),
            4,
            &invoker,
            |config| {
                backoff(Duration::from_secs(600), Duration::from_secs(600))(config);
                config.timeouts.drain_timeout = 100 * MS;
            },
            cancellation,
        )
        .await;
        stop.await.unwrap();

        // The queue behind the pause was full, and all of it was discarded.
        assert_eq!(state, FlowState::Failed);
        assert_eq!(
            reason,
            Some(CancellationReason::DrainTimeout {
                timeout: 100 * MS,
                discarded: 4,
            })
        );
        assert_eq!(invoker.elements_delivered_to(2), vec![0]);
        // The sink still flushes the element it did receive.
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Complete(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= 110 * MS && elapsed < 200 * MS,
            "stopped after 10 ms and drained for at most 100 ms, yet took {elapsed:?}"
        );
    }

    /// The flow's deadline is kept while its sink is paused.
    #[tokio::test(start_paused = true)]
    async fn a_flow_deadline_passing_during_a_pause_fails_the_flow() {
        let invoker = Arc::new(TestInvoker::new(PLENTY).pausing(2, |accepted| accepted == 0));
        let cancellation = FlowCancellation::new();
        let started = tokio::time::Instant::now();

        let (state, reason, _) = run_to_end_with_capacity(
            68,
            source_to_sink(),
            4,
            &invoker,
            |config| {
                backoff(Duration::from_secs(600), Duration::from_secs(600))(config);
                config.timeouts.flow_deadline = Some(30 * MS);
                config.timeouts.drain_timeout = 50 * MS;
            },
            cancellation,
        )
        .await;

        assert_eq!(state, FlowState::Failed);
        assert!(
            matches!(reason, Some(CancellationReason::Timeout { .. })),
            "{reason:?}"
        );
        assert!(started.elapsed() < 200 * MS, "{:?}", started.elapsed());
        // A failed flow's sinks are not told that their stream completed.
        assert_eq!(
            invoker.lifecycle(),
            vec![
                Call::Teardown(ComponentId::new(2)),
                Call::Teardown(ComponentId::new(1)),
            ]
        );
    }

    /// One branch of a fan-out pausing holds back the source feeding both,
    /// as a slow branch would: the other sink gets no more than the paused
    /// branch's queue can hold ahead of it. Then both get every element.
    #[tokio::test(start_paused = true)]
    async fn a_paused_branch_of_a_fan_out_holds_back_its_source() {
        const CAPACITY: usize = 4;
        const ELEMENTS: u64 = 12;
        let invoker = Arc::new(TestInvoker::new(ELEMENTS).pausing(2, |accepted| accepted == 0));
        let topology = FlowTopology {
            stages: vec![source_stage(1), sink_stage(2), sink_stage(3)],
            connections: vec![conn(0, 1), conn(0, 2)],
        };

        let (state, _, _) = run_to_end_with_capacity(
            69,
            topology,
            CAPACITY,
            &invoker,
            backoff(20 * MS, 1_000 * MS),
            FlowCancellation::new(),
        )
        .await;

        assert_eq!(state, FlowState::Completed);
        let every_element: Vec<u32> = (0..ELEMENTS as u32).collect();
        assert_eq!(invoker.elements_delivered_to(2), every_element);
        assert_eq!(invoker.elements_delivered_to(3), every_element);

        let resumed_at = invoker.deliveries_to(2)[1].at;
        let ahead = invoker
            .deliveries_to(3)
            .iter()
            .filter(|delivery| delivery.at < resumed_at)
            .count();
        assert_eq!(
            ahead,
            1 + CAPACITY,
            "while sink 2 was paused, sink 3 should have had the element sink 2 paused \
             after and the ones queued behind the pause"
        );
    }
}
