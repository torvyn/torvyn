//! [`TorvynHost`]: the central orchestrator for the Torvyn runtime.
//!
//! Holds Arc references to all subsystem handles. Provides the public API
//! for flow management, runtime lifecycle, and inspection.
//!
//! **This is a thin orchestration shell.** All complex logic lives in
//! the subsystem crates (reactor, pipeline, engine, resources, etc.).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use torvyn_config::FlowDef;
use torvyn_engine::{WasmtimeEngine, WasmtimeInvoker};
use torvyn_observability::ObservabilityCollector;
use torvyn_pipeline::{
    flow_def_to_topology, instantiate_pipeline, ComponentIndex, PipelineTopology,
};
use torvyn_reactor::{cancellation::CancellationReason, FlowOutcome, ReactorHandle};
use torvyn_types::{ComponentId, ComponentRole, FlowId, FlowState, StreamId, DEFAULT_QUEUE_DEPTH};

use crate::builder::HostConfig;
use crate::error::{HostError, StartupError, StartupStage};
use crate::inspection::InspectionHandle;
use crate::shutdown::ShutdownOutcome;

// ---------------------------------------------------------------------------
// FlowRecord
// ---------------------------------------------------------------------------

/// Record of an active or completed flow.
///
/// Tracks the flow's identity, name, and current state. The actual
/// flow execution state is managed by the reactor — this record is
/// the host's bookkeeping layer.
///
/// # Invariants
/// - `flow_id` is unique within the host.
/// - `state` is kept in sync with the reactor's flow state.
#[derive(Debug, Clone)]
pub struct FlowRecord {
    /// The flow identifier from the reactor.
    pub flow_id: FlowId,

    /// Human-readable pipeline name.
    pub name: String,

    /// Current flow state (cached from reactor queries).
    pub state: FlowState,

    /// The flow's stages, in topology order.
    ///
    /// Observability records components by [`ComponentId`], which is assigned
    /// positionally at instantiation and carries no name. Retaining the
    /// mapping here is what lets a trace or a report say "hello-source"
    /// rather than "component-1".
    pub stages: Vec<FlowStage>,

    /// The flow's stream connections, in topology edge order.
    ///
    /// Observability records each stream by [`StreamId`] alone; this is what
    /// says which two stages a stream connects and how deep its queue is.
    pub streams: Vec<FlowStream>,
}

/// One stage of a running flow: the identity observability records it under,
/// paired with the name and role the topology gave it.
#[derive(Debug, Clone)]
pub struct FlowStage {
    /// The component identity used in metrics and spans.
    pub component_id: ComponentId,
    /// The node name from the pipeline topology.
    pub name: String,
    /// The node's role, which determines which guest export the reactor
    /// invokes — and therefore how an invocation should be labelled.
    pub role: ComponentRole,
}

impl FlowStage {
    /// The guest operation the reactor invokes for this role.
    ///
    /// These are the export names from `torvyn:streaming`, so the label a
    /// user sees matches the contract they wrote.
    #[must_use]
    pub const fn operation(&self) -> &'static str {
        match self.role {
            ComponentRole::Source => "pull",
            ComponentRole::Processor => "process",
            ComponentRole::Sink => "push",
            ComponentRole::Filter => "filter",
            ComponentRole::Router => "route",
        }
    }
}

/// One stream connection of a running flow: the queue between two stages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowStream {
    /// The stream identity used in metrics.
    pub stream_id: StreamId,
    /// The producing node's name, from the pipeline topology.
    pub from: String,
    /// The consuming node's name, from the pipeline topology.
    pub to: String,
    /// How many elements the stream's queue holds: the edge's `queue_depth`,
    /// or the runtime default when the edge sets none.
    pub capacity: usize,
}

/// The stages of `topology`, under the identities the reactor gives them.
///
/// `instantiate_pipeline` assigns `ComponentId::new(index + 1)` walking
/// `topology.nodes()` in order; mirroring that here keeps the mapping from
/// recorded component identity back to node name authoritative rather than
/// reconstructed by a caller.
///
/// COLD PATH — once per flow.
fn flow_stages(topology: &PipelineTopology) -> Vec<FlowStage> {
    topology
        .nodes()
        .iter()
        .enumerate()
        .map(|(index, node)| FlowStage {
            component_id: ComponentId::new((index as u64).saturating_add(1)),
            name: node.name().to_owned(),
            role: node.role(),
        })
        .collect()
}

/// The stream connections of `topology`, under the identities the reactor
/// gives them.
///
/// The reactor numbers streams by connection index, and `instantiate_pipeline`
/// builds one connection per topology edge, in order. A queue's capacity is
/// the edge's `queue_depth` or, when the edge sets none, the flow default
/// `FlowConfig::default_with_topology` installs — [`DEFAULT_QUEUE_DEPTH`].
///
/// COLD PATH — once per flow.
fn flow_streams(topology: &PipelineTopology) -> Vec<FlowStream> {
    let name = |index: usize| {
        topology
            .node(index)
            .map_or_else(String::new, |node| node.name().to_owned())
    };
    topology
        .edges()
        .iter()
        .enumerate()
        .map(|(index, edge)| FlowStream {
            stream_id: StreamId::new(index as u64),
            from: name(edge.from_node()),
            to: name(edge.to_node()),
            capacity: edge
                .edge_config()
                .queue_depth
                .unwrap_or(DEFAULT_QUEUE_DEPTH),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// HostStatus
// ---------------------------------------------------------------------------

/// The lifecycle state of the host itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostStatus {
    /// The host is constructed but not yet running flows.
    Ready,

    /// The host has started and is processing flows.
    Running,

    /// The host is shutting down (draining flows).
    ShuttingDown,

    /// The host has shut down completely.
    Stopped,
}

// ---------------------------------------------------------------------------
// TorvynHost
// ---------------------------------------------------------------------------

/// The Torvyn runtime host.
///
/// Per Doc 02, Section 10.3: owns all subsystems and manages their lifecycle.
/// The host is a thin orchestration shell — it delegates to subsystem crates
/// for all complex logic.
///
/// # Thread Safety
/// `TorvynHost` is `Send` but not `Sync`. It is owned by a single async
/// task (the main runtime loop). Flow management state is behind `RwLock`
/// for inspection access from other tasks.
///
/// # Examples
/// ```no_run
/// use torvyn_host::HostBuilder;
///
/// # async fn example() -> Result<(), torvyn_host::HostError> {
/// let mut host = HostBuilder::new()
///     .with_config_file("Torvyn.toml")
///     .build()
///     .await?;
///
/// host.run().await?;
/// # Ok(())
/// # }
/// ```
pub struct TorvynHost {
    /// Aggregated host configuration.
    config: HostConfig,

    /// Wasm engine (shared via Arc for use by linker and invoker).
    engine: Arc<WasmtimeEngine>,

    /// Component invoker, shared with the reactor coordinator and (via
    /// `Arc::clone`) with each flow driver during flow spawning.
    invoker: Arc<WasmtimeInvoker>,

    /// Reactor handle for creating and managing flows. Sends commands to
    /// the coordinator task spawned during `HostBuilder::build`.
    reactor: ReactorHandle,

    /// Join handle for the reactor coordinator task. Held for the
    /// lifetime of the host so the coordinator stays alive; on host drop,
    /// the reactor's `command_tx` closes and the coordinator exits.
    /// Marked `_` because we do not await it directly — Tokio runtime
    /// teardown reaps the task on drop.
    _coordinator_join: Option<JoinHandle<()>>,

    /// Active flow records. Protected by `RwLock` for concurrent inspection.
    flows: Arc<RwLock<HashMap<FlowId, FlowRecord>>>,

    /// Host lifecycle status.
    status: HostStatus,

    /// Flow definitions available to start, keyed by name. Loaded from the
    /// pipeline configuration and/or registered programmatically via the
    /// builder.
    flow_defs: BTreeMap<String, FlowDef>,

    /// Declared components, for resolving a flow node's `component` name to
    /// the artifact `torvyn build` produced. Empty when the host was built
    /// without a manifest, in which case nodes must reference components by
    /// URI.
    components: ComponentIndex,

    /// Observability collector wired into the reactor as its event sink.
    /// Records per-flow invocations, latencies, throughput, and errors as
    /// flows run, and is the handle through which metrics are inspected.
    /// Shared (`Arc`) with the reactor coordinator and every flow driver.
    observability: Arc<ObservabilityCollector>,
}

// LLI DEVIATION: Manual Debug impl because WasmtimeEngine does not derive Debug.
impl std::fmt::Debug for TorvynHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TorvynHost")
            .field("config", &self.config)
            .field("status", &self.status)
            .field("flow_defs", &self.flow_defs.keys().collect::<Vec<_>>())
            .field("reactor", &self.reactor)
            .finish_non_exhaustive()
    }
}

/// The wired-up subsystems [`HostBuilder`](crate::HostBuilder) hands to
/// [`TorvynHost::new`].
///
/// A struct rather than a parameter list: the host owns eight collaborators,
/// and naming them at the call site is what keeps the wiring readable.
pub(crate) struct HostParts {
    pub(crate) config: HostConfig,
    pub(crate) engine: Arc<WasmtimeEngine>,
    pub(crate) invoker: Arc<WasmtimeInvoker>,
    pub(crate) reactor: ReactorHandle,
    pub(crate) coordinator_join: Option<JoinHandle<()>>,
    pub(crate) flow_defs: BTreeMap<String, FlowDef>,
    pub(crate) observability: Arc<ObservabilityCollector>,
    pub(crate) components: ComponentIndex,
}

impl TorvynHost {
    /// Construct a new host. Called by `HostBuilder::build()`.
    ///
    /// # COLD PATH
    ///
    /// # Preconditions
    /// - `config` has been validated.
    /// - `engine` is initialized and ready.
    /// - All subsystem handles (reactor, resources, security, observability)
    ///   are initialized. Currently commented out pending cross-crate integration.
    pub(crate) fn new(parts: HostParts) -> Self {
        let HostParts {
            config,
            engine,
            invoker,
            reactor,
            coordinator_join,
            flow_defs,
            observability,
            components,
        } = parts;
        Self {
            config,
            engine,
            invoker,
            reactor,
            _coordinator_join: coordinator_join,
            flows: Arc::new(RwLock::new(HashMap::new())),
            status: HostStatus::Ready,
            flow_defs,
            observability,
            components,
        }
    }

    /// Returns a reference to the shared Wasm engine.
    ///
    /// # COLD PATH — used by `instantiate_pipeline` callers and
    /// inspection tools.
    #[inline]
    #[must_use]
    pub fn engine(&self) -> &Arc<WasmtimeEngine> {
        &self.engine
    }

    /// Returns a reference to the shared component invoker.
    ///
    /// # COLD PATH
    #[inline]
    #[must_use]
    pub fn invoker(&self) -> &Arc<WasmtimeInvoker> {
        &self.invoker
    }

    /// Returns a reference to the reactor handle for flow management.
    ///
    /// # COLD PATH
    #[inline]
    #[must_use]
    pub fn reactor(&self) -> &ReactorHandle {
        &self.reactor
    }

    /// Returns a reference to the observability collector wired into the
    /// reactor. Use it to read per-flow metrics (invocations, latency
    /// histograms, throughput, errors) recorded as flows run, or to take a
    /// metrics snapshot for a flow.
    ///
    /// # COLD PATH — inspection and reporting.
    #[inline]
    #[must_use]
    pub fn observability(&self) -> &Arc<ObservabilityCollector> {
        &self.observability
    }

    /// Start a flow from a pipeline definition.
    ///
    /// Executes the full startup sequence for a single flow:
    /// topology construction -> validation -> contract check -> linking ->
    /// compilation -> instantiation -> `lifecycle.init` -> reactor registration.
    ///
    /// # COLD PATH — called once per flow.
    ///
    /// # Errors
    /// Returns `HostError::Startup` with the specific stage and reason.
    /// Returns `HostError::Internal` if the host is shutting down.
    ///
    /// # Postconditions
    /// On success, the flow is registered with the reactor and actively
    /// processing. The returned `FlowId` can be used for inspection,
    /// cancellation, and shutdown.
    pub async fn start_flow(&mut self, flow_name: &str) -> Result<FlowId, HostError> {
        if self.status == HostStatus::ShuttingDown || self.status == HostStatus::Stopped {
            return Err(HostError::Internal(
                "Cannot start flow: host is shutting down".into(),
            ));
        }

        // Look up the flow definition by name.
        let flow_def = self.flow_defs.get(flow_name).ok_or_else(|| {
            HostError::config(format!(
                "No flow named '{flow_name}' is defined in the configuration"
            ))
        })?;

        info!(flow_name = flow_name, "Starting flow");

        // Build the validated topology, resolving each component's capability
        // grants into its WASI sandbox.
        let topology =
            flow_def_to_topology(flow_name, flow_def, &self.config.security, &self.components)
                .map_err(|errors| StartupError::FlowStartup {
                    flow_name: flow_name.to_owned(),
                    stage: StartupStage::TopologyConstruction,
                    reason: errors
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; "),
                })?;

        // Compile, instantiate, run `lifecycle.init`, and register the flow
        // with the reactor. The reactor assigns the canonical flow identifier.
        let handle = instantiate_pipeline(&topology, &*self.engine, &self.invoker, &self.reactor)
            .await
            .map_err(|e| StartupError::FlowStartup {
                flow_name: flow_name.to_owned(),
                stage: StartupStage::Instantiation,
                reason: e.to_string(),
            })?;

        let flow_id = handle.flow_id();
        let record = FlowRecord {
            flow_id,
            name: flow_name.to_owned(),
            state: FlowState::Running,
            stages: flow_stages(&topology),
            streams: flow_streams(&topology),
        };

        self.flows.write().await.insert(flow_id, record);
        self.status = HostStatus::Running;

        info!(flow_id = %flow_id, flow_name = flow_name, "Flow started successfully");

        Ok(flow_id)
    }

    /// Cancel a specific flow.
    ///
    /// Initiates graceful drain then termination for the specified flow.
    ///
    /// # COLD PATH
    ///
    /// # Errors
    /// Returns [`HostError::Flow`] with `FlowError::NotFound`
    /// if the flow does not exist.
    pub async fn cancel_flow(&self, flow_id: FlowId) -> Result<(), HostError> {
        let flows = self.flows.read().await;
        if !flows.contains_key(&flow_id) {
            return Err(HostError::flow_not_found(flow_id));
        }
        drop(flows);

        info!(flow_id = %flow_id, "Cancelling flow");

        // Request cancellation from the reactor, which drives the flow's
        // cooperative drain and termination.
        self.reactor
            .cancel_flow(flow_id, CancellationReason::OperatorRequest)
            .await
            .map_err(|e| {
                HostError::Flow(crate::error::FlowError::Reactor {
                    detail: e.to_string(),
                })
            })?;

        // Update the local record.
        let mut flows = self.flows.write().await;
        if let Some(record) = flows.get_mut(&flow_id) {
            record.state = FlowState::Cancelled;
        }

        Ok(())
    }

    /// Inspect the current state of a flow.
    ///
    /// # COLD PATH
    ///
    /// # Errors
    /// Returns [`HostError::Flow`] if the flow is not found.
    pub async fn flow_state(&self, flow_id: FlowId) -> Result<FlowState, HostError> {
        Ok(self.flow_outcome(flow_id).await?.state)
    }

    /// How a flow ended, and why.
    ///
    /// A terminal [`FlowState`] alone does not distinguish a component error
    /// from a missed deadline from an exhausted budget; the outcome's reason
    /// does, and for a component error it names the component and the error it
    /// returned.
    ///
    /// This answers after the flow's driver task has been reaped, which is when
    /// a caller waiting on the flow asks. Before this existed, a reaped flow
    /// was reported as `Completed` whatever had happened to it — so a pipeline
    /// that aborted on its first element was indistinguishable from one that
    /// ran to the end.
    ///
    /// # COLD PATH
    ///
    /// # Errors
    /// Returns [`HostError::Flow`] if the flow is not known to this host.
    pub async fn flow_outcome(&self, flow_id: FlowId) -> Result<FlowOutcome, HostError> {
        // The flow must be one this host started.
        let cached = {
            let flows = self.flows.read().await;
            flows.get(&flow_id).map(|r| r.state)
        }
        .ok_or_else(|| HostError::flow_not_found(flow_id))?;

        // The reactor is authoritative: it keeps the outcome of a flow after
        // reaping it, so this is answerable for a finished flow.
        if let Some(outcome) = self.reactor.flow_outcome(flow_id).await {
            return Ok(outcome);
        }

        // The reactor has no record — the flow aged out of the bounded set it
        // retains, or it was cancelled before the reactor ever tracked it. Fall
        // back to what the host itself recorded, and say nothing about the
        // reason rather than inventing one.
        Ok(FlowOutcome {
            state: if cached.is_terminal() {
                cached
            } else {
                FlowState::Completed
            },
            reason: None,
            duration: None,
        })
    }

    /// List all active flows.
    ///
    /// # COLD PATH
    pub async fn list_flows(&self) -> Vec<FlowRecord> {
        self.flows.read().await.values().cloned().collect()
    }

    /// Interval between reactor polls in [`wait_for_all_flows`](Self::wait_for_all_flows).
    ///
    /// Flow completion is a cold-path event (a pipeline draining), so a short
    /// fixed poll keeps the wait dependency-free without adding meaningful
    /// latency to shutdown.
    const FLOW_COMPLETION_POLL_INTERVAL: Duration = Duration::from_millis(25);

    /// Wait until every active flow has reached a terminal state.
    ///
    /// The reactor drops a flow from its tracking table once the flow is reaped
    /// after termination, so a flow that is absent from
    /// [`ReactorHandle::list_flows`] has already finished. This returns once
    /// every still-tracked flow reports a terminal state — including
    /// immediately when no flows are active.
    ///
    /// Callers that drive a single flow (for example `torvyn run`) can start it
    /// with [`start_flow`](Self::start_flow) and await this to block until that
    /// flow finishes, typically racing it against a timeout or interrupt.
    ///
    /// # COLD PATH — the waiting is the point; hot-path work is in the reactor.
    pub async fn wait_for_all_flows(&self) {
        loop {
            let flows = self.reactor.list_flows().await;
            if flows.iter().all(|(_, state)| state.is_terminal()) {
                return;
            }
            tokio::time::sleep(Self::FLOW_COMPLETION_POLL_INTERVAL).await;
        }
    }

    /// Run the host until all flows complete, a shutdown signal is
    /// received, or an unrecoverable error occurs.
    ///
    /// This is the main runtime loop. It:
    /// 1. Starts all flows defined in the pipeline configuration.
    /// 2. Registers signal handlers (SIGINT, SIGTERM) if enabled.
    /// 3. Waits for completion or shutdown signal.
    /// 4. Executes graceful shutdown.
    ///
    /// # COLD PATH (the waiting is the point; hot-path processing is in the reactor).
    ///
    /// # Errors
    /// Returns `HostError` if startup fails or if shutdown times out.
    pub async fn run(&mut self) -> Result<(), HostError> {
        info!("Torvyn host starting");

        // Step 1: Start every flow defined in the configuration. Names are
        // collected first so the mutable `start_flow` borrow does not overlap
        // the `flow_defs` borrow.
        let flow_names: Vec<String> = self.flow_defs.keys().cloned().collect();
        for flow_name in &flow_names {
            self.start_flow(flow_name).await?;
        }

        let flow_count = self.flows.read().await.len();
        info!(
            flow_count = flow_count,
            "Torvyn host started — {} flow(s) active", flow_count
        );

        // Step 2: Run until every flow reaches a terminal state or a shutdown
        // signal arrives, whichever comes first. Without the `signal` feature
        // (embedded/library use), completion is the only exit.
        #[cfg(feature = "signal")]
        {
            tokio::select! {
                () = self.wait_for_all_flows() => {
                    info!("All flows reached a terminal state");
                }
                () = crate::signal::wait_for_shutdown_signal() => {
                    info!("Shutdown signal received");
                }
            }
        }

        #[cfg(not(feature = "signal"))]
        {
            self.wait_for_all_flows().await;
            info!("All flows reached a terminal state");
        }

        // Step 3: Graceful shutdown
        let outcome = self.shutdown().await?;

        info!(
            completed = outcome.completed,
            cancelled = outcome.cancelled,
            timed_out = outcome.timed_out,
            "Torvyn host stopped"
        );

        Ok(())
    }

    /// Initiate graceful shutdown of the entire host.
    ///
    /// # COLD PATH
    ///
    /// # Steps (per Doc 02, Section 8.2)
    /// 1. Set host status to `ShuttingDown`.
    /// 2. Signal the reactor to drain all flows.
    /// 3. Wait for completion up to `shutdown_timeout`.
    /// 4. Force-terminate any remaining flows.
    /// 5. Flush observability.
    /// 6. Set host status to Stopped.
    ///
    /// # Errors
    /// Returns `HostError::ShutdownTimeout` if graceful shutdown
    /// does not complete in time (but the host still terminates).
    pub async fn shutdown(&mut self) -> Result<ShutdownOutcome, HostError> {
        if self.status == HostStatus::Stopped {
            return Ok(ShutdownOutcome::already_stopped());
        }

        info!("Initiating graceful shutdown");
        self.status = HostStatus::ShuttingDown;

        let timeout = self.config.shutdown_timeout;

        // Drain the reactor: cancel and await all active flow drivers within
        // the timeout. The reactor is the source of truth for how flows
        // terminated.
        let reactor_result = self.reactor.shutdown(timeout).await;
        let outcome = ShutdownOutcome {
            completed: reactor_result.completed,
            cancelled: reactor_result.cancelled,
            timed_out: reactor_result.timed_out,
        };

        // Reflect the terminal disposition in the local flow records.
        {
            let mut flows = self.flows.write().await;
            for record in flows.values_mut() {
                if !record.state.is_terminal() {
                    record.state = FlowState::Cancelled;
                }
            }
        }

        self.status = HostStatus::Stopped;

        // Check if we timed out
        if outcome.timed_out > 0 {
            warn!(
                timed_out = outcome.timed_out,
                "Some flows did not drain within timeout"
            );
        }

        info!("Host shutdown complete");
        Ok(outcome)
    }

    /// Get a handle for runtime inspection (used by CLI and diagnostics).
    ///
    /// # COLD PATH
    #[must_use]
    pub fn inspection_handle(&self) -> InspectionHandle {
        InspectionHandle::new(
            self.flows.clone(),
            // self.reactor.clone(),
        )
    }

    /// Returns the current host status.
    #[inline]
    #[must_use]
    pub fn status(&self) -> HostStatus {
        self.status
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::HostBuilder;
    use torvyn_config::NodeDef;

    /// A host with a live reactor coordinator and no flow definitions.
    ///
    /// Unlike a hand-constructed host, this uses the real builder so the
    /// reactor commands issued by `start_flow`, `cancel_flow`, `flow_state`,
    /// and `shutdown` reach a running coordinator.
    async fn make_test_host() -> TorvynHost {
        HostBuilder::new()
            .build()
            .await
            .expect("host with default configuration must build")
    }

    /// A host pre-loaded with a single sink-only flow named `flow_name`.
    ///
    /// The topology is intentionally invalid (a sink with no source), so
    /// `start_flow` exercises the host → pipeline wiring and surfaces a
    /// startup error without requiring real Wasm components.
    async fn host_with_invalid_flow(flow_name: &str) -> TorvynHost {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "sink".to_owned(),
            NodeDef {
                component: "file:///nonexistent/sink.wasm".to_owned(),
                interface: "torvyn:streaming/sink".to_owned(),
                ..NodeDef::default()
            },
        );
        let flow = FlowDef {
            nodes,
            ..FlowDef::default()
        };
        HostBuilder::new()
            .with_flow_definition(flow_name, flow)
            .build()
            .await
            .expect("host must build")
    }

    /// `source -> transform -> sink`, plus a fan-out branch `source -> audit`
    /// whose queue is eight deep.
    fn fan_out_topology() -> PipelineTopology {
        use torvyn_pipeline::{EdgeConfig, NodeConfig, PipelineTopologyBuilder};
        PipelineTopologyBuilder::new("fan-out")
            .add_node(
                "source",
                ComponentRole::Source,
                "mock://s",
                NodeConfig::default(),
            )
            .add_node(
                "transform",
                ComponentRole::Processor,
                "mock://t",
                NodeConfig::default(),
            )
            .add_node(
                "sink",
                ComponentRole::Sink,
                "mock://k",
                NodeConfig::default(),
            )
            .add_node(
                "audit",
                ComponentRole::Sink,
                "mock://a",
                NodeConfig::default(),
            )
            .add_edge("source", "output", "transform", "input")
            .add_edge("transform", "output", "sink", "input")
            .add_edge_with_config(
                "source",
                "output",
                "audit",
                "input",
                EdgeConfig {
                    queue_depth: Some(8),
                    ..EdgeConfig::default()
                },
            )
            .build()
            .expect("the topology under test is valid")
    }

    #[test]
    fn test_flow_stages_mirror_the_component_ids_instantiation_assigns() {
        let stages = flow_stages(&fan_out_topology());
        let named: Vec<(u64, &str, ComponentRole)> = stages
            .iter()
            .map(|s| (s.component_id.as_u64(), s.name.as_str(), s.role))
            .collect();
        assert_eq!(
            named,
            [
                (1, "source", ComponentRole::Source),
                (2, "transform", ComponentRole::Processor),
                (3, "sink", ComponentRole::Sink),
                (4, "audit", ComponentRole::Sink),
            ]
        );
    }

    #[test]
    fn test_flow_streams_name_each_edge_and_its_queue_capacity() {
        let streams = flow_streams(&fan_out_topology());
        let stream = |id: u64, from: &str, to: &str, capacity: usize| FlowStream {
            stream_id: StreamId::new(id),
            from: from.to_owned(),
            to: to.to_owned(),
            capacity,
        };
        assert_eq!(
            streams,
            [
                stream(0, "source", "transform", DEFAULT_QUEUE_DEPTH),
                stream(1, "transform", "sink", DEFAULT_QUEUE_DEPTH),
                stream(2, "source", "audit", 8),
            ]
        );
    }

    /// `flow_streams` reports an edge without a `queue_depth` at the flow's
    /// default capacity. That default is the reactor's to choose, so this
    /// fails if the reactor ever chooses differently.
    #[test]
    fn test_reported_default_capacity_is_the_one_the_reactor_applies() {
        let config =
            torvyn_reactor::FlowConfig::default_with_topology(torvyn_reactor::FlowTopology {
                stages: Vec::new(),
                connections: Vec::new(),
            });
        assert_eq!(config.default_queue_capacity, DEFAULT_QUEUE_DEPTH);
    }

    #[tokio::test]
    async fn test_host_initial_status() {
        let host = make_test_host().await;
        assert_eq!(host.status(), HostStatus::Ready);
    }

    #[tokio::test]
    async fn test_host_list_flows_empty() {
        let host = make_test_host().await;
        assert!(host.list_flows().await.is_empty());
    }

    #[tokio::test]
    async fn test_host_flow_state_not_found() {
        let host = make_test_host().await;
        let err = host.flow_state(FlowId::new(999)).await.unwrap_err();
        assert!(format!("{err}").contains("E0920"));
    }

    #[tokio::test]
    async fn test_host_cancel_flow_not_found() {
        let host = make_test_host().await;
        assert!(host.cancel_flow(FlowId::new(999)).await.is_err());
    }

    #[tokio::test]
    async fn test_host_start_unknown_flow_rejected() {
        let mut host = make_test_host().await;
        let err = host.start_flow("does-not-exist").await.unwrap_err();
        assert!(format!("{err}").contains("No flow named"));
        // A failed start leaves no flow record behind.
        assert!(host.list_flows().await.is_empty());
    }

    #[tokio::test]
    async fn test_host_start_invalid_flow_surfaces_startup_error() {
        let mut host = host_with_invalid_flow("sink-only").await;
        // The flow is defined, so the host proceeds into the pipeline, where
        // topology construction fails (no source). The error propagates and no
        // flow record is created.
        assert!(host.start_flow("sink-only").await.is_err());
        assert!(host.list_flows().await.is_empty());
    }

    #[tokio::test]
    async fn test_host_start_flow_after_shutdown_rejected() {
        let mut host = make_test_host().await;
        let _ = host.shutdown().await.unwrap();
        let err = host.start_flow("anything").await.unwrap_err();
        assert!(format!("{err}").contains("shutting down"));
    }

    #[tokio::test]
    async fn test_host_shutdown_when_no_flows() {
        let mut host = make_test_host().await;
        let outcome = host.shutdown().await.unwrap();
        assert_eq!(outcome.completed, 0);
        assert_eq!(outcome.cancelled, 0);
        assert_eq!(outcome.timed_out, 0);
        assert_eq!(host.status(), HostStatus::Stopped);
    }

    #[tokio::test]
    async fn test_host_shutdown_idempotent() {
        let mut host = make_test_host().await;
        let _ = host.shutdown().await.unwrap();
        let outcome = host.shutdown().await.unwrap();
        assert_eq!(outcome, ShutdownOutcome::already_stopped());
    }

    #[tokio::test]
    async fn test_host_inspection_handle_empty() {
        let host = make_test_host().await;
        let handle = host.inspection_handle();
        assert!(handle.list_flows().await.is_empty());
    }

    #[tokio::test]
    async fn test_host_observability_collector_wired_at_production() {
        // The default configuration enables observability, so the host exposes
        // a collector recording at Production level.
        let host = make_test_host().await;
        assert_eq!(
            host.observability().current_level(),
            torvyn_types::ObservabilityLevel::Production,
        );
    }

    #[tokio::test]
    async fn test_host_observability_collector_off_when_disabled() {
        // Disabling both tracing and metrics collapses the collector to Off,
        // making recording a zero-cost no-op.
        let observability = torvyn_config::ObservabilityConfig {
            tracing_enabled: false,
            metrics_enabled: false,
            ..torvyn_config::ObservabilityConfig::default()
        };
        let host = HostBuilder::new()
            .with_observability_config(observability)
            .build()
            .await
            .expect("host must build with observability disabled");
        assert_eq!(
            host.observability().current_level(),
            torvyn_types::ObservabilityLevel::Off,
        );
    }

    #[tokio::test]
    async fn test_wait_for_all_flows_returns_immediately_when_no_flows() {
        let host = make_test_host().await;
        // With no active flows there is nothing to wait for; this must resolve
        // promptly rather than block.
        tokio::time::timeout(Duration::from_secs(2), host.wait_for_all_flows())
            .await
            .expect("wait_for_all_flows must return immediately when no flows are active");
    }

    #[tokio::test]
    async fn test_run_returns_when_no_flows_are_configured() {
        // `run()` starts every configured flow, waits for completion or a
        // shutdown signal, then shuts down. With no flows configured, the
        // completion path fires immediately, so `run()` must return without a
        // signal — previously it blocked forever on `wait_for_shutdown_signal`.
        let mut host = make_test_host().await;
        tokio::time::timeout(Duration::from_secs(5), host.run())
            .await
            .expect("run() must return promptly when there are no flows to wait for")
            .expect("run() must complete without error");
        assert_eq!(host.status(), HostStatus::Stopped);
    }
}
