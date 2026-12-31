//! Reactor coordinator: manages flow lifecycle.
//!
//! Per Doc 04 §1.3: a single long-lived Tokio task that handles
//! flow creation/teardown and administrative commands.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinHandle};
use tracing::{debug, error, info, warn};

use torvyn_types::{ComponentId, EventSink, FlowId, FlowState, ProcessError, StreamId};

use torvyn_engine::{ComponentInstance, ComponentInvoker};
use torvyn_resources::DefaultResourceManager;

use crate::cancellation::{CancellationReason, FlowCancellation};
use crate::config::FlowConfig;
use crate::error::{FlowCreationError, FlowError};
use crate::events::{ReactorCommand, ReactorEvent, ShutdownResult};
use crate::flow_driver::{FlowDriver, FlowDriverHandle, FlowOutcome};
use crate::metrics::FlowCompletionStats;
use crate::queue::BoundedQueue;
use crate::stream::StreamState;

/// What a flow driver's task returns when the flow is over.
type DriverReturn = (FlowId, FlowState, FlowCompletionStats);

/// Internal state for a managed flow.
struct FlowEntry {
    handle: FlowDriverHandle,
    join_handle: JoinHandle<DriverReturn>,
    /// Component identities of this flow's stages, captured from the topology
    /// at spawn time. Used to reclaim each component's host-managed resources
    /// when the flow reaches a terminal state.
    component_ids: Vec<ComponentId>,
}

/// The reactor coordinator.
///
/// Runs as a Tokio task, receives commands from the [`ReactorHandle`](crate::handle::ReactorHandle),
/// and spawns/manages flow driver tasks.
///
/// # Type Parameters
/// - `I`: The [`ComponentInvoker`] implementation.
/// - `E`: The [`EventSink`] implementation.
pub struct ReactorCoordinator<I: ComponentInvoker, E: EventSink> {
    /// Channel to receive commands.
    command_rx: mpsc::Receiver<ReactorCommand>,
    /// Channel to send events to the handle.
    event_tx: mpsc::Sender<ReactorEvent>,
    /// Active flows.
    flows: HashMap<FlowId, FlowEntry>,
    /// Next flow ID (monotonically increasing).
    next_flow_id: AtomicU64,
    /// The component invoker, shared across flow drivers via `Arc::clone`.
    invoker: Arc<I>,
    /// The event sink for observability. Cloned into each flow driver.
    event_sink: Arc<E>,
    /// Shared resource manager. When a flow reaches a terminal state the
    /// coordinator returns the flow's buffers, budget, and resource bookkeeping
    /// here (retaining its copy-ledger stats for post-mortem observability), so
    /// completed flows do not accumulate host-managed resources for the
    /// engine's lifetime.
    resources: Arc<DefaultResourceManager>,
    /// How recently-finished flows ended.
    ///
    /// A flow's entry is removed when its task is reaped, which takes the
    /// terminal state and the cancellation reason with it — so anything asking
    /// how a flow ended, after it has ended, found nothing. Callers ask
    /// precisely then, which is why the outcome outlives the entry.
    ///
    /// Bounded: a long-lived host spawning flows indefinitely must not
    /// accumulate them. The oldest is evicted past [`MAX_RETAINED_OUTCOMES`],
    /// which is far more than the one a CLI run needs and enough for an
    /// operator inspecting a handful of recent flows.
    outcomes: BTreeMap<FlowId, FlowOutcome>,
    /// Whether the coordinator is shutting down.
    shutting_down: bool,
}

/// How many finished flows' outcomes the coordinator keeps.
///
/// Flow ids increase monotonically, so evicting the lowest key evicts the
/// oldest flow.
const MAX_RETAINED_OUTCOMES: usize = 64;

/// How long shutdown waits for a flow it has aborted to be gone.
///
/// An aborted task ends the next time it yields. A component running Wasm
/// yields as it consumes fuel, so that is prompt; a task blocked in a host
/// call may not yield at all, and shutdown does not wait for it.
const ABORT_GRACE: Duration = Duration::from_millis(100);

impl<I: ComponentInvoker + 'static, E: EventSink + Clone + 'static> ReactorCoordinator<I, E> {
    /// Create a new coordinator.
    ///
    /// # COLD PATH
    pub fn new(
        command_rx: mpsc::Receiver<ReactorCommand>,
        event_tx: mpsc::Sender<ReactorEvent>,
        invoker: Arc<I>,
        event_sink: Arc<E>,
        resources: Arc<DefaultResourceManager>,
    ) -> Self {
        Self {
            command_rx,
            event_tx,
            flows: HashMap::new(),
            next_flow_id: AtomicU64::new(1),
            invoker,
            event_sink,
            resources,
            outcomes: BTreeMap::new(),
            shutting_down: false,
        }
    }

    /// Run the coordinator event loop.
    ///
    /// This method should be spawned as a Tokio task.
    pub async fn run(mut self) {
        info!("reactor coordinator started");

        loop {
            tokio::select! {
                cmd = self.command_rx.recv() => {
                    match cmd {
                        Some(command) => {
                            self.handle_command(command).await;
                        }
                        None => {
                            // All senders dropped; shut down.
                            info!("reactor coordinator: all handles dropped, shutting down");
                            break;
                        }
                    }
                }
            }

            // Reap completed flows.
            self.reap_completed_flows().await;
        }

        info!("reactor coordinator stopped");
    }

    /// Handle a single command.
    async fn handle_command(&mut self, command: ReactorCommand) {
        match command {
            ReactorCommand::CreateFlow(config, reply) => {
                if self.shutting_down {
                    let _ = reply.send(Err(FlowCreationError::ReactorShuttingDown));
                    return;
                }

                let result = self.create_flow(config).await;
                let _ = reply.send(result);
            }
            ReactorCommand::CancelFlow(flow_id, reason, reply) => {
                let result = self.cancel_flow(flow_id, reason);
                let _ = reply.send(result);
            }
            ReactorCommand::QueryFlowState(flow_id, reply) => {
                let result = match self.flows.get(&flow_id) {
                    Some(entry) => Ok(entry.handle.state()),
                    None => Err(FlowError::Internal(format!("flow {flow_id} not found"))),
                };
                let _ = reply.send(result);
            }
            ReactorCommand::QueryFlowOutcome(flow_id, reply) => {
                // A running flow has no outcome yet, but reporting its live
                // state is more useful than reporting nothing: a caller can
                // tell "still running" from "never existed".
                let outcome = match self.flows.get(&flow_id) {
                    Some(entry) => Some(FlowOutcome {
                        state: entry.handle.state(),
                        reason: entry.handle.cancellation.reason().cloned(),
                        // Known only once the driver has returned its stats.
                        duration: None,
                    }),
                    None => self.outcomes.get(&flow_id).cloned(),
                };
                let _ = reply.send(outcome);
            }
            ReactorCommand::ListFlows(reply) => {
                let list: Vec<_> = self
                    .flows
                    .iter()
                    .map(|(id, entry)| (*id, entry.handle.state()))
                    .collect();
                let _ = reply.send(list);
            }
            ReactorCommand::UpdatePriority(_flow_id, _priority, reply) => {
                // Phase 1: dynamic priority updates.
                let _ = reply.send(Err(FlowError::Internal(
                    "dynamic priority update not yet implemented".into(),
                )));
            }
            ReactorCommand::Shutdown(timeout, reply) => {
                let result = self.shutdown(timeout).await;
                let _ = reply.send(result);
            }
            ReactorCommand::SpawnFlow {
                config,
                instances,
                reply,
            } => {
                if self.shutting_down {
                    let _ = reply.send(Err(FlowCreationError::ReactorShuttingDown));
                    return;
                }
                let result = self.spawn_flow_with_instances(config, instances);
                let _ = reply.send(result);
            }
        }
    }

    /// Spawn a fully-instantiated flow. Builds streams from the topology,
    /// constructs a real `FlowDriver`, spawns its `run()` on a Tokio task,
    /// and stores the join handle.
    ///
    /// # COLD PATH — called once per `ReactorCommand::SpawnFlow`.
    ///
    /// # Errors
    /// - [`FlowCreationError::InvalidTopology`] if the topology fails
    ///   validation or `instances.len()` does not match the stage count.
    /// - [`FlowCreationError::QueueTooLarge`] if there is not the memory for
    ///   one of its queues.
    fn spawn_flow_with_instances(
        &mut self,
        config: FlowConfig,
        mut instances: Vec<ComponentInstance>,
    ) -> Result<FlowId, FlowCreationError> {
        // 1. Validate topology.
        config.topology.validate()?;

        // 2. Validate instance/stage parity.
        let stage_count = config.topology.stages.len();
        if instances.len() != stage_count {
            return Err(FlowCreationError::InvalidTopology(format!(
                "instance count ({}) does not match topology stage count ({})",
                instances.len(),
                stage_count,
            )));
        }

        // 3. Assign flow ID.
        let flow_id = FlowId::new(self.next_flow_id.fetch_add(1, Ordering::Relaxed));

        // 4. Build streams from connections. This can fail, so it comes before
        //    anything is told of the flow.
        let streams = build_streams(&config, flow_id)?;

        // Capture the stage component identities before `config` is moved into
        // the driver task, so the flow's host-managed resources can be
        // reclaimed by component when it reaches a terminal state.
        let component_ids: Vec<ComponentId> = config
            .topology
            .stages
            .iter()
            .map(|stage| stage.component_id)
            .collect();

        // Stamp the reactor-assigned flow id onto every component's store and
        // register the flow with the resource manager's copy ledger, both
        // *before* the driver is spawned. At instantiation each store carries
        // the unassigned sentinel; without this, host-side copy accounting
        // would be attributed to the wrong flow (or dropped). Registration must
        // precede any resource operation so the ledger has a live entry.
        for instance in &mut instances {
            instance.set_flow_id(flow_id);
        }
        self.resources.register_flow(flow_id);

        // Pre-register the flow with the observability sink *before* the driver
        // is spawned, so no `record_*` call emitted by the driver can race ahead
        // of its metric allocation. The stream ids mirror the indices assigned
        // to connections below (and in `FlowDriver::make_streams`). The sink is
        // a no-op when observability is disabled.
        let stream_ids: Vec<StreamId> = (0..config.topology.connections.len() as u64)
            .map(StreamId::new)
            .collect();
        self.event_sink
            .on_flow_start(flow_id, &component_ids, &stream_ids);

        // Propagate the flow's trace context into every component's store, so
        // a guest calling `flow-context.trace-id()` reports the identifier the
        // host records this flow's spans under. This must follow
        // `on_flow_start`, which is where the sink mints the context; a sink
        // that is not tracing returns `None` and the guests report empty
        // identifiers, the W3C representation of "no trace".
        if let Some(trace_context) = self.event_sink.flow_trace_context(flow_id) {
            for instance in &mut instances {
                instance.set_trace_context(trace_context);
            }
        }

        // 5. Build the driver, which consumes config, instances, and streams.
        //    `Arc<I>: ComponentInvoker` via the blanket impl in
        //    torvyn-engine; it and the event sink clone keep the host's
        //    shared subsystems alive.
        let driver = FlowDriver::new(
            flow_id,
            config,
            instances,
            streams,
            Arc::clone(&self.invoker),
            (*self.event_sink).clone(),
            FlowCancellation::new(),
            self.event_tx.clone(),
        );

        // 6. Spawn it, keeping a handle through which to stop the flow and
        //    see what state it is in.
        let handle = driver.handle();
        let join_handle = tokio::spawn(driver.run());

        self.flows.insert(
            flow_id,
            FlowEntry {
                handle,
                join_handle,
                component_ids,
            },
        );

        info!(
            flow_id = %flow_id,
            stages = stage_count,
            "flow spawned"
        );
        Ok(flow_id)
    }

    /// Create and start a new flow.
    ///
    /// # COLD PATH
    async fn create_flow(&mut self, config: FlowConfig) -> Result<FlowId, FlowCreationError> {
        // Validate topology.
        config.topology.validate()?;

        // Assign flow ID.
        let flow_id = FlowId::new(self.next_flow_id.fetch_add(1, Ordering::Relaxed));

        // Build streams from connections.
        let _streams = build_streams(&config, flow_id)?;

        // Placeholder: in production, instances come from the host runtime.
        // For now, this is a placeholder for the integration point.
        // CROSS-CRATE DEPENDENCY: requires instantiated ComponentInstances
        // from the host runtime's WasmEngine.
        let _instances: Vec<ComponentInstance> = Vec::new();

        // NOTE: In real usage, `instances` would be populated by the host
        // before calling create_flow. The coordinator should receive
        // pre-instantiated components.

        // Create cancellation token.
        let cancellation = FlowCancellation::new();

        // Create internal event channel for this flow driver.
        let _flow_event_tx = self.event_tx.clone();

        let handle = FlowDriverHandle {
            flow_id,
            cancellation: cancellation.clone(),
            state: watch::Sender::new(FlowState::Instantiated).subscribe(),
        };

        // NOTE: Spawning the flow driver requires instances to be populated.
        // This is the integration point with the host runtime.
        // For now, we store the handle without spawning.
        // In a fully integrated system, we'd spawn here:
        //
        // let invoker_clone = Arc::clone(&self._invoker);
        // let event_sink_clone = (*Arc::clone(&self._event_sink)).clone();
        // let join_handle = tokio::spawn(async move {
        //     let driver = FlowDriver::new(
        //         flow_id, config, instances, streams,
        //         invoker_clone, event_sink_clone,
        //         driver_cancellation, flow_event_tx,
        //     );
        //     driver.run().await
        // });

        // Temporary: create a stub join handle that resolves immediately.
        let join_handle = tokio::spawn(async move {
            // Stub: real implementation runs FlowDriver::run().
            (
                flow_id,
                FlowState::Completed,
                FlowCompletionStats::new(Duration::ZERO),
            )
        });

        let component_ids: Vec<ComponentId> = config
            .topology
            .stages
            .iter()
            .map(|stage| stage.component_id)
            .collect();

        self.flows.insert(
            flow_id,
            FlowEntry {
                handle,
                join_handle,
                component_ids,
            },
        );

        info!(flow_id = %flow_id, "flow created");
        Ok(flow_id)
    }

    /// Cancel a running flow.
    fn cancel_flow(
        &mut self,
        flow_id: FlowId,
        reason: CancellationReason,
    ) -> Result<(), FlowError> {
        match self.flows.get_mut(&flow_id) {
            Some(entry) => {
                entry.handle.cancellation.cancel(reason);
                Ok(())
            }
            None => Err(FlowError::Internal(format!("flow {flow_id} not found"))),
        }
    }

    /// Reap completed flow driver tasks.
    async fn reap_completed_flows(&mut self) {
        let completed_ids: Vec<FlowId> = self
            .flows
            .iter()
            .filter(|(_, entry)| entry.join_handle.is_finished())
            .map(|(flow_id, _)| *flow_id)
            .collect();
        for flow_id in completed_ids {
            if let Some(entry) = self.flows.remove(&flow_id) {
                let FlowEntry {
                    handle,
                    join_handle,
                    component_ids,
                } = entry;
                let returned = join_handle.await;
                self.settle(&handle, &component_ids, returned);
            }
        }
    }

    /// Record how a flow whose task has ended came to end, and reclaim what
    /// it held. Returns the state it ended in.
    ///
    /// # COLD PATH — called once per flow.
    fn settle(
        &mut self,
        handle: &FlowDriverHandle,
        component_ids: &[ComponentId],
        returned: Result<DriverReturn, JoinError>,
    ) -> FlowState {
        let flow_id = handle.flow_id;
        let outcome = match returned {
            Ok((_, state, stats)) => {
                debug!(flow_id = %flow_id, state = %state, "flow reaped");
                FlowOutcome {
                    state,
                    // The cancellation token is shared with the driver, so its
                    // reason is the one the driver set.
                    reason: handle.cancellation.reason().cloned(),
                    duration: Some(stats.total_duration),
                }
            }
            Err(e) => {
                error!(flow_id = %flow_id, error = %e, "flow task panicked");
                // A panicked driver never reached its own terminal state, and
                // reporting the flow as merely "not found" would hide the
                // panic from whoever is waiting on it.
                FlowOutcome {
                    state: FlowState::Failed,
                    reason: Some(CancellationReason::DownstreamError {
                        component: ComponentId::new(0),
                        error: ProcessError::Internal(format!(
                            "the flow driver task panicked: {e}"
                        )),
                    }),
                    duration: None,
                }
            }
        };
        let state = outcome.state;
        self.retire(flow_id, component_ids, outcome);
        state
    }

    /// Keep a flow's outcome and reclaim what it held.
    ///
    /// The driver task is gone, so any buffers the flow's components still
    /// held are orphaned in the resource manager. They are reclaimed and the
    /// components' budget released; the copy-ledger entries are retained for
    /// post-terminal observability.
    fn retire(&mut self, flow_id: FlowId, component_ids: &[ComponentId], outcome: FlowOutcome) {
        self.retain_outcome(flow_id, outcome);
        self.reclaim_flow_resources(flow_id, component_ids);
    }

    /// Remember how a flow ended, evicting the oldest once the cap is reached.
    ///
    /// Nothing is evicted once the reactor is shutting down. It accepts no
    /// more flows, so there is no growth to bound, and whoever shut it down is
    /// about to ask how each of its flows ended.
    ///
    /// # COLD PATH — called once per flow, at reap.
    fn retain_outcome(&mut self, flow_id: FlowId, outcome: FlowOutcome) {
        self.outcomes.insert(flow_id, outcome);
        while !self.shutting_down && self.outcomes.len() > MAX_RETAINED_OUTCOMES {
            // Flow ids increase monotonically, so the lowest key is the oldest.
            let Some(&oldest) = self.outcomes.keys().next() else {
                break;
            };
            self.outcomes.remove(&oldest);
        }
    }

    /// Reclaim a terminal flow's host-managed resources from the shared
    /// resource manager, while leaving the copy-ledger stats in place for
    /// post-terminal observability.
    ///
    /// Two sweeps are required, because the two reverse indices cover
    /// disjoint sets of buffers:
    ///
    /// 1. **Component-keyed** (`force_reclaim`) — buffers a component
    ///    allocated and still owns, e.g. an output buffer it never emitted.
    ///    This also releases the component's memory budget.
    /// 2. **Flow-keyed** (`reclaim_flow_buffers`) — buffers owned by the
    ///    *host*. A buffer handed from one stage to the next is transferred
    ///    to `OwnerId::Host`, which drops it from the source component's
    ///    index without adding it to any other, so sweep 1 cannot see it.
    ///    In steady state the invoker returns these as each element is
    ///    consumed; this sweep catches what a cancelled or failed flow left
    ///    queued.
    ///
    /// Both sweeps are idempotent — reclaiming buffers that were already
    /// returned during normal operation is a no-op — so this is safe to
    /// call for every reaped flow.
    ///
    /// # COLD PATH — called once per flow when it reaches a terminal state.
    fn reclaim_flow_resources(&self, flow_id: FlowId, component_ids: &[ComponentId]) {
        let mut buffers = 0usize;
        let mut bytes = 0u64;
        for &component_id in component_ids {
            for reclaimed in self.resources.force_reclaim(component_id) {
                buffers += 1;
                bytes += u64::from(reclaimed.payload_capacity);
            }
        }

        let flow_stats = self.resources.reclaim_flow_buffers(flow_id);
        buffers += (flow_stats.returned_to_pool + flow_stats.deallocated) as usize;
        bytes += flow_stats.total_bytes_released;

        if buffers > 0 {
            debug!(
                flow_id = %flow_id,
                buffers,
                bytes,
                "reclaimed orphaned buffers at flow terminal",
            );
        }
    }

    /// Stop every flow, and report how each of them ended.
    ///
    /// Each flow is asked to stop, and has until `timeout` — one deadline for
    /// all of them — to deliver what it has in flight, complete its sinks, and
    /// tear its components down. A flow that has not finished by then is
    /// aborted and recorded as failed: nothing says that what it was holding
    /// reached its destination.
    async fn shutdown(&mut self, timeout: Duration) -> ShutdownResult {
        // Flows that are already over ended on their own account, not in this
        // shutdown. They are settled first so that they are not counted.
        self.reap_completed_flows().await;
        self.shutting_down = true;

        for entry in self.flows.values() {
            entry
                .handle
                .cancellation
                .cancel(CancellationReason::OperatorRequest);
        }

        // The flows run concurrently, each in its own task, so waiting for
        // them one after another takes as long as the slowest.
        let began = Instant::now();
        let mut result = ShutdownResult::default();
        for (_, entry) in std::mem::take(&mut self.flows) {
            let FlowEntry {
                handle,
                mut join_handle,
                component_ids,
            } = entry;
            let remaining = timeout.saturating_sub(began.elapsed());
            let returned = match tokio::time::timeout(remaining, &mut join_handle).await {
                Ok(returned) => Some(returned),
                Err(_) => abort(join_handle).await,
            };
            match returned {
                Some(returned) => match self.settle(&handle, &component_ids, returned) {
                    FlowState::Completed => result.completed += 1,
                    FlowState::Cancelled => result.cancelled += 1,
                    _ => result.failed += 1,
                },
                None => {
                    self.settle_aborted(&handle, &component_ids, timeout);
                    result.timed_out += 1;
                }
            }
        }

        info!(result = %result, "reactor shutdown complete");
        result
    }

    /// Record a flow that shutdown had to abort, and reclaim what it held.
    ///
    /// If the flow was already failing — one sink had refused to flush before
    /// another hung — that failure stands as the reason, being the first.
    ///
    /// # COLD PATH — called at most once per flow.
    fn settle_aborted(
        &mut self,
        handle: &FlowDriverHandle,
        component_ids: &[ComponentId],
        timeout: Duration,
    ) {
        let flow_id = handle.flow_id;
        warn!(
            flow_id = %flow_id,
            timeout = ?timeout,
            "flow did not stop in time and was aborted"
        );
        handle
            .cancellation
            .escalate(CancellationReason::ShutdownTimeout { timeout });
        let outcome = FlowOutcome {
            state: FlowState::Failed,
            reason: handle.cancellation.reason().cloned(),
            // Only the driver measures how long its flow ran.
            duration: None,
        };
        self.retire(flow_id, component_ids, outcome);
    }
}

/// Abort a flow's task.
///
/// Returns what the task returned if it ended by itself before the abort took
/// effect, or `None` if it was cut short.
///
/// # COLD PATH — called only for a flow that outlasts a shutdown.
async fn abort(join_handle: JoinHandle<DriverReturn>) -> Option<Result<DriverReturn, JoinError>> {
    join_handle.abort();
    match tokio::time::timeout(ABORT_GRACE, join_handle).await {
        Ok(Err(e)) if e.is_cancelled() => None,
        Ok(returned) => Some(returned),
        Err(_) => None,
    }
}

/// Build the streams of a flow from its topology's connections, taking the
/// flow's defaults for what a connection leaves unset.
///
/// How much a queue holds is configuration, so one that cannot be allocated is
/// refused rather than left to panic: this runs on the coordinator's task,
/// which every flow depends on.
///
/// # Errors
/// - [`FlowCreationError::QueueTooLarge`] if there is not the memory for one
///   of the queues.
/// - [`FlowCreationError::InvalidTopology`] if one is to hold nothing.
///
/// # COLD PATH — called once per flow.
fn build_streams(
    config: &FlowConfig,
    flow_id: FlowId,
) -> Result<Vec<StreamState>, FlowCreationError> {
    config
        .topology
        .connections
        .iter()
        .enumerate()
        .map(|(idx, conn)| {
            let producer = config.topology.stages[conn.from_stage].component_id;
            let consumer = config.topology.stages[conn.to_stage].component_id;
            let capacity = conn
                .config
                .capacity
                .unwrap_or(config.default_queue_capacity);
            if capacity == 0 {
                return Err(FlowCreationError::InvalidTopology(format!(
                    "the queue from '{producer}' to '{consumer}' holds no elements"
                )));
            }
            let queue =
                BoundedQueue::try_new(capacity).map_err(|_| FlowCreationError::QueueTooLarge {
                    producer,
                    consumer,
                    capacity,
                })?;
            Ok(StreamState::with_queue(
                StreamId::new(idx as u64),
                flow_id,
                producer,
                consumer,
                queue,
                conn.config
                    .backpressure_policy
                    .unwrap_or(config.default_backpressure_policy),
                conn.config
                    .low_watermark_ratio
                    .unwrap_or(config.default_low_watermark_ratio),
            ))
        })
        .collect()
}
