//! Shared test harness for workspace-level integration tests.
//!
//! Provides a configurable [`TestInvoker`] and topology-building helpers
//! that mirror the patterns in `torvyn-reactor`'s own integration tests,
//! extended with richer behavior modes for cross-crate testing.
//!
//! When the `wasm-e2e` feature is enabled, the crate additionally
//! exposes a real-Wasm scaffold (the `real_wasm` module) that builds on
//! `WasmtimeEngine` + `WasmtimeInvoker` for end-to-end tests against
//! `cargo component` / TinyGo artefacts.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::mpsc;

use torvyn_resources::DefaultResourceManager;

pub use torvyn_types::{
    BackpressurePolicy, BackpressureSignal, BufferHandle, ComponentId, ComponentRole, ElementMeta,
    FlowId, FlowState, NoopEventSink, ProcessError, ResourceId, StreamId,
};

pub use torvyn_engine::mock::MockEngine;
pub use torvyn_engine::{
    ComponentInstance, ComponentInvoker, OutputElement, ProcessResult, StreamElement, WasmEngine,
};

pub use torvyn_reactor::cancellation::CancellationReason;
pub use torvyn_reactor::config::{FlowConfig, StreamConfig};
pub use torvyn_reactor::coordinator::ReactorCoordinator;
pub use torvyn_reactor::events::{ReactorCommand, ReactorEvent};
pub use torvyn_reactor::flow_driver::FlowDriver;
pub use torvyn_reactor::handle::ReactorHandle;
pub use torvyn_reactor::stream::{StreamElementRef, StreamState};
pub use torvyn_reactor::topology::{FlowTopology, StageDefinition, StreamConnection};
pub use torvyn_reactor::{ErrorPolicy, FlowCancellation, FlowCompletionStats};

// ===========================================================================
// Pull behavior configuration
// ===========================================================================

/// Configures how the test invoker handles `invoke_pull` calls.
pub enum PullBehavior {
    /// Produce exactly `n` elements, then return `None`.
    ProduceN(u64),
    /// Produce elements indefinitely (until cancelled).
    Infinite,
}

// ===========================================================================
// Process behavior configuration
// ===========================================================================

/// Configures how the test invoker handles `invoke_process` calls.
pub enum ProcessBehavior {
    /// Pass elements through unchanged (identity).
    Passthrough,
    /// Fail with a fatal error after `n` successful elements.
    FailAfterN(u64),
}

// ===========================================================================
// Push behavior configuration
// ===========================================================================

/// Configures how the test invoker handles `invoke_push` calls.
pub enum PushBehavior {
    /// Accept all elements, returning `Ready`.
    AcceptAll,
    /// Accept all elements and record sequence numbers in the collector.
    CollectSequences(Arc<Mutex<Vec<u64>>>),
    /// Accept elements with an artificial delay (spin loop) per element.
    SlowAccept {
        /// Number of spin-loop iterations per element.
        spin_iterations: u64,
    },
}

// ===========================================================================
// TestInvoker
// ===========================================================================

/// A configurable mock [`ComponentInvoker`] for integration tests.
///
/// Supports various pull, process, and push behaviors to test different
/// pipeline scenarios (finite sources, failing processors, slow sinks, etc.).
///
/// # LLI DEVIATION: The design doc assumes `MockInvoker` with builder-pattern
/// `MockComponentBehavior` enums. The actual `MockInvoker` in `torvyn-engine`
/// is a simple passthrough. Workspace tests use this richer `TestInvoker`
/// instead, following the pattern from `torvyn-reactor/tests/integration_tests.rs`.
pub struct TestInvoker {
    pull_count: AtomicU64,
    pull_behavior: PullBehavior,
    process_count: AtomicU64,
    process_behavior: ProcessBehavior,
    push_behavior: PushBehavior,
    should_error: AtomicBool,
}

impl TestInvoker {
    /// Create a new `TestInvoker` that produces `n` elements and accepts all pushes.
    pub fn new(max_pulls: u64) -> Self {
        Self {
            pull_count: AtomicU64::new(0),
            pull_behavior: PullBehavior::ProduceN(max_pulls),
            process_count: AtomicU64::new(0),
            process_behavior: ProcessBehavior::Passthrough,
            push_behavior: PushBehavior::AcceptAll,
            should_error: AtomicBool::new(false),
        }
    }

    /// Create a `TestInvoker` that immediately errors on any invocation.
    pub fn erroring() -> Self {
        let invoker = Self::new(u64::MAX);
        invoker.should_error.store(true, Ordering::Release);
        invoker
    }

    /// Create a `TestInvoker` that produces elements indefinitely.
    pub fn infinite() -> Self {
        Self {
            pull_count: AtomicU64::new(0),
            pull_behavior: PullBehavior::Infinite,
            process_count: AtomicU64::new(0),
            process_behavior: ProcessBehavior::Passthrough,
            push_behavior: PushBehavior::AcceptAll,
            should_error: AtomicBool::new(false),
        }
    }

    /// Set the pull behavior.
    pub fn with_pull(mut self, behavior: PullBehavior) -> Self {
        self.pull_behavior = behavior;
        self
    }

    /// Set the process behavior.
    pub fn with_process(mut self, behavior: ProcessBehavior) -> Self {
        self.process_behavior = behavior;
        self
    }

    /// Set the push behavior.
    pub fn with_push(mut self, behavior: PushBehavior) -> Self {
        self.push_behavior = behavior;
        self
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
            return Err(ProcessError::Fatal("test error".into()));
        }
        let count = self.pull_count.fetch_add(1, Ordering::Relaxed);
        match &self.pull_behavior {
            PullBehavior::ProduceN(max) => {
                if count >= *max {
                    Ok(None)
                } else {
                    Ok(Some(OutputElement {
                        meta: ElementMeta::new(count, count * 1000, String::new()),
                        payload: BufferHandle::new(ResourceId::new(count as u32, 0)),
                    }))
                }
            }
            PullBehavior::Infinite => Ok(Some(OutputElement {
                meta: ElementMeta::new(count, count * 1000, String::new()),
                payload: BufferHandle::new(ResourceId::new(count as u32, 0)),
            })),
        }
    }

    async fn invoke_process(
        &self,
        _instance: &mut ComponentInstance,
        _component_id: ComponentId,
        element: StreamElement,
    ) -> Result<ProcessResult, ProcessError> {
        if self.should_error.load(Ordering::Acquire) {
            return Err(ProcessError::Fatal("test error".into()));
        }

        let count = self.process_count.fetch_add(1, Ordering::Relaxed);
        match &self.process_behavior {
            ProcessBehavior::Passthrough => Ok(ProcessResult::Output(OutputElement {
                meta: element.meta,
                payload: element.payload,
            })),
            ProcessBehavior::FailAfterN(limit) => {
                if count >= *limit {
                    Err(ProcessError::Fatal(format!(
                        "intentional failure after {limit} elements"
                    )))
                } else {
                    Ok(ProcessResult::Output(OutputElement {
                        meta: element.meta,
                        payload: element.payload,
                    }))
                }
            }
        }
    }

    async fn invoke_push(
        &self,
        _instance: &mut ComponentInstance,
        _component_id: ComponentId,
        element: StreamElement,
    ) -> Result<BackpressureSignal, ProcessError> {
        if self.should_error.load(Ordering::Acquire) {
            return Err(ProcessError::Fatal("test error".into()));
        }

        match &self.push_behavior {
            PushBehavior::AcceptAll => Ok(BackpressureSignal::Ready),
            PushBehavior::CollectSequences(collector) => {
                let seq = element.meta.sequence;
                collector.lock().unwrap().push(seq);
                Ok(BackpressureSignal::Ready)
            }
            PushBehavior::SlowAccept { spin_iterations } => {
                // Spin loop to simulate slow processing.
                let mut x: u64 = 0;
                for i in 0..*spin_iterations {
                    x = x.wrapping_add(i);
                }
                let _ = std::hint::black_box(x);
                Ok(BackpressureSignal::Ready)
            }
        }
    }

    async fn invoke_complete(
        &self,
        _instance: &mut ComponentInstance,
        _component_id: ComponentId,
    ) -> Result<(), ProcessError> {
        if self.should_error.load(Ordering::Acquire) {
            return Err(ProcessError::Fatal("test error".into()));
        }
        Ok(())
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

    async fn invoke_teardown(&self, _instance: &mut ComponentInstance, _component_id: ComponentId) {
    }
}

// ===========================================================================
// Topology helpers
// ===========================================================================

/// Create a [`StageDefinition`] for a source component.
pub fn source(id: u64) -> StageDefinition {
    StageDefinition {
        component_id: ComponentId::new(id),
        role: ComponentRole::Source,
        fuel_budget: None,
        config: String::new(),
    }
}

/// Create a [`StageDefinition`] for a processor component.
pub fn processor(id: u64) -> StageDefinition {
    StageDefinition {
        component_id: ComponentId::new(id),
        role: ComponentRole::Processor,
        fuel_budget: None,
        config: String::new(),
    }
}

/// Create a [`StageDefinition`] for a sink component.
pub fn sink(id: u64) -> StageDefinition {
    StageDefinition {
        component_id: ComponentId::new(id),
        role: ComponentRole::Sink,
        fuel_budget: None,
        config: String::new(),
    }
}

/// Create a [`StreamConnection`] between two stages (by index).
pub fn conn(from: usize, to: usize) -> StreamConnection {
    StreamConnection {
        from_stage: from,
        to_stage: to,
        config: StreamConfig::default(),
    }
}

/// Create a [`StreamConnection`] with custom configuration.
pub fn conn_with_config(from: usize, to: usize, config: StreamConfig) -> StreamConnection {
    StreamConnection {
        from_stage: from,
        to_stage: to,
        config,
    }
}

// ===========================================================================
// Driver helpers
// ===========================================================================

/// Create [`StreamState`] instances for each connection in a topology.
///
/// Uses the `FlowConfig`'s defaults with per-connection overrides from
/// `StreamConfig`. This matches the actual flow driver's behavior.
pub fn make_streams(
    topology: &FlowTopology,
    flow_id: FlowId,
    config: &FlowConfig,
) -> Vec<StreamState> {
    topology
        .connections
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let capacity = c.config.capacity.unwrap_or(config.default_queue_capacity);
            let bp_policy = c
                .config
                .backpressure_policy
                .unwrap_or(config.default_backpressure_policy);
            let lw_ratio = c
                .config
                .low_watermark_ratio
                .unwrap_or(config.default_low_watermark_ratio);
            StreamState::new(
                StreamId::new(idx as u64),
                flow_id,
                topology.stages[c.from_stage].component_id,
                topology.stages[c.to_stage].component_id,
                capacity,
                bp_policy,
                lw_ratio,
            )
        })
        .collect()
}

/// Create placeholder [`ComponentInstance`]s for testing (via `MockEngine`).
pub async fn make_instances(topology: &FlowTopology) -> Vec<ComponentInstance> {
    let engine = MockEngine::new();
    let mut instances = Vec::new();
    for stage in &topology.stages {
        let compiled = engine.compile_component(b"test").unwrap();
        let imports = MockEngine::mock_imports();
        // Honour the stage's own fuel budget, exactly as the real pipeline
        // does, so a test can set one and observe the difference.
        let limits = torvyn_engine::ComponentLimits {
            fuel_budget: stage.fuel_budget,
            max_memory_bytes: None,
        };
        let instance = engine
            .instantiate(
                &compiled,
                imports,
                stage.component_id,
                &torvyn_engine::WasiConfiguration::deny_all(),
                &limits,
            )
            .await
            .unwrap();
        instances.push(instance);
    }
    instances
}

/// Build a [`FlowDriver`] with the given invoker and topology.
///
/// Returns the driver, a cancellation handle, and the event receiver.
pub async fn build_driver(
    invoker: TestInvoker,
    flow_id: FlowId,
    topology: FlowTopology,
    config: FlowConfig,
) -> (
    FlowDriver<TestInvoker, NoopEventSink>,
    FlowCancellation,
    mpsc::Receiver<ReactorEvent>,
) {
    let streams = make_streams(&topology, flow_id, &config);
    let instances = make_instances(&topology).await;
    let cancellation = FlowCancellation::new();
    let cancel_clone = cancellation.clone();
    let (event_tx, event_rx) = mpsc::channel(1024);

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

    (driver, cancel_clone, event_rx)
}

// ===========================================================================
// Coordinator helpers
// ===========================================================================

/// Spawn a [`ReactorCoordinator`] and return its [`ReactorHandle`].
///
/// The coordinator runs in a background Tokio task. The returned handle
/// can create flows, query state, and shut down.
pub fn spawn_coordinator(invoker: TestInvoker) -> (ReactorHandle, tokio::task::JoinHandle<()>) {
    spawn_coordinator_with_arc(Arc::new(invoker))
}

/// Spawn a [`ReactorCoordinator`] using an existing `Arc<TestInvoker>`.
///
/// Use this variant when the test needs to share the same invoker
/// instance with another component (e.g., to pass the same `Arc` to
/// [`torvyn_pipeline::instantiate_pipeline`] and to the coordinator so
/// that any shared state — `CollectSequences` collectors, behaviour
/// configuration — is observed consistently end-to-end).
pub fn spawn_coordinator_with_arc(
    invoker: Arc<TestInvoker>,
) -> (ReactorHandle, tokio::task::JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<ReactorCommand>(256);
    let (event_tx, _event_rx) = mpsc::channel::<ReactorEvent>(256);

    let coordinator = ReactorCoordinator::new(
        cmd_rx,
        event_tx,
        invoker,
        Arc::new(NoopEventSink),
        Arc::new(DefaultResourceManager::new_for_testing()),
    );

    let join = tokio::spawn(coordinator.run());
    let handle = ReactorHandle::new(cmd_tx);

    (handle, join)
}

// ===========================================================================
// Real-Wasm scaffolding (feature: `wasm-e2e`)
// ===========================================================================

/// Helpers shared by the real-Wasm end-to-end tests
/// (`tests/test_real_wasm_e2e.rs` and `tests/test_polyglot_e2e.rs`).
///
/// Everything here is feature-gated so the integration crate's
/// MockEngine path stays toolchain-free.
#[cfg(feature = "wasm-e2e")]
pub mod real_wasm {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::mpsc;

    use torvyn_engine::{
        ComponentInstance, ComponentInvoker, OutputElement, ProcessResult, StreamElement,
        WasmtimeInvoker,
    };
    use torvyn_reactor::coordinator::ReactorCoordinator;
    use torvyn_reactor::events::{ReactorCommand, ReactorEvent};
    use torvyn_reactor::handle::ReactorHandle;
    use torvyn_reactor::FlowOutcome;
    use torvyn_resources::DefaultResourceManager;
    use torvyn_types::{
        BackpressureSignal, BufferHandle, ComponentId, FlowId, FlowState, NoopEventSink,
        ProcessError,
    };

    /// Spawn a real [`ReactorCoordinator`] with the supplied invoker and
    /// resource manager.
    ///
    /// Mirrors [`crate::spawn_coordinator_with_arc`] but is generic over
    /// the invoker type so a wrapping [`RecordingInvoker`] can be plugged
    /// in. The `resources` handle must be the same
    /// [`DefaultResourceManager`] the engine instantiates components with,
    /// so that on flow terminal the coordinator reclaims the very buffers
    /// those components allocated.
    pub fn spawn_real_coordinator<I>(
        invoker: Arc<I>,
        resources: Arc<DefaultResourceManager>,
    ) -> (ReactorHandle, tokio::task::JoinHandle<()>)
    where
        I: ComponentInvoker + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel::<ReactorCommand>(256);
        let (event_tx, _event_rx) = mpsc::channel::<ReactorEvent>(256);
        let coordinator = ReactorCoordinator::new(
            cmd_rx,
            event_tx,
            invoker,
            Arc::new(NoopEventSink),
            resources,
        );
        let join = tokio::spawn(coordinator.run());
        (ReactorHandle::new(cmd_tx), join)
    }

    /// Poll `reactor.flow_state(flow_id)` until it reaches a terminal
    /// state or the deadline elapses. Panics with a descriptive message
    /// on timeout. The coordinator may reap the flow before we observe
    /// a terminal state; that is treated as `FlowState::Completed`,
    /// matching the pre-existing MockEngine integration test's stance.
    pub async fn await_flow_terminal(
        reactor: &ReactorHandle,
        flow_id: FlowId,
        timeout: Duration,
    ) -> FlowState {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match reactor.flow_state(flow_id).await {
                Ok(state) if state.is_terminal() => return state,
                Ok(_) => {}
                Err(_) => return FlowState::Completed,
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "flow {flow_id} did not reach a terminal state within {timeout:?}; \
                     most recent observed state was non-terminal"
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Wait until the flow has ended and been reaped, then return how it
    /// ended. Panics if that takes longer than `timeout`.
    ///
    /// Unlike [`await_flow_terminal`], which reports a flow reaped before it
    /// was observed as `Completed`, this returns the outcome the reactor
    /// recorded, so a flow that failed is seen to have failed.
    pub async fn await_flow_outcome(
        reactor: &ReactorHandle,
        flow_id: FlowId,
        timeout: Duration,
    ) -> FlowOutcome {
        let deadline = tokio::time::Instant::now() + timeout;
        while reactor.flow_state(flow_id).await.is_ok() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "flow {flow_id} was not reaped within {timeout:?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        reactor
            .flow_outcome(flow_id)
            .await
            .unwrap_or_else(|| panic!("the reactor kept no outcome for flow {flow_id}"))
    }

    /// Wait until the sink has observed `expected` pushes, or panic on
    /// deadline. The reactor reports `FlowState::Completed` before the
    /// final `invoke_push` returns; tests that rely on the
    /// sink-side count must drain the queue before sampling.
    pub async fn wait_for_sink_count(
        pushed: &Arc<Mutex<Vec<u64>>>,
        expected: u64,
        timeout: Duration,
    ) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let len = pushed.lock().expect("pushed mutex").len() as u64;
            if len >= expected {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("sink received only {len} of {expected} elements before deadline");
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Wait until the resource manager reports zero live buffers, then
    /// return the number of polls it took; panic on deadline.
    ///
    /// Buffers are returned as each element is consumed, so a healthy
    /// pipeline settles at zero almost immediately. The poll exists
    /// because the coordinator's terminal reclamation sweep runs when it
    /// reaps the finished driver task, which is strictly after the flow's
    /// completion event becomes observable — so sampling the instant
    /// `await_flow_terminal` returns would be racy.
    pub async fn wait_for_zero_live_buffers(
        manager: &Arc<DefaultResourceManager>,
        timeout: Duration,
    ) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let live = manager.live_resource_count();
            if live == 0 {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "resource manager still holds {live} live buffer(s) after {timeout:?}; \
                     every buffer that traverses the pipeline must return to the pool"
                );
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// `ComponentInvoker` wrapper that records the metadata of every
    /// element pushed at the sink before delegating to a wrapped
    /// [`WasmtimeInvoker`].
    ///
    /// Wasm component linear memory is opaque to the host, so the only
    /// way to learn what the sink received is to intercept
    /// `invoke_push` at the host boundary. The wrapper is transparent to
    /// the reactor — every call delegates with no behavioural change.
    pub struct RecordingInvoker {
        inner: WasmtimeInvoker,
        sink_component_id: ComponentId,
        pushed_sequences: Arc<Mutex<Vec<u64>>>,
    }

    impl RecordingInvoker {
        /// Create a [`RecordingInvoker`] that records `invoke_push`
        /// observations of `sink_component_id` into the supplied
        /// collector before delegating each call to the wrapped
        /// [`WasmtimeInvoker`].
        pub fn new(sink_component_id: ComponentId, pushed_sequences: Arc<Mutex<Vec<u64>>>) -> Self {
            Self {
                inner: WasmtimeInvoker::new(),
                sink_component_id,
                pushed_sequences,
            }
        }
    }

    #[async_trait]
    impl ComponentInvoker for RecordingInvoker {
        async fn invoke_pull(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
        ) -> Result<Option<OutputElement>, ProcessError> {
            self.inner.invoke_pull(instance, component_id).await
        }

        async fn invoke_process(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
            element: StreamElement,
        ) -> Result<ProcessResult, ProcessError> {
            self.inner
                .invoke_process(instance, component_id, element)
                .await
        }

        async fn invoke_push(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
            element: StreamElement,
        ) -> Result<BackpressureSignal, ProcessError> {
            if component_id == self.sink_component_id {
                self.pushed_sequences
                    .lock()
                    .expect("pushed_sequences mutex")
                    .push(element.meta.sequence);
            }
            self.inner
                .invoke_push(instance, component_id, element)
                .await
        }

        async fn invoke_complete(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
        ) -> Result<(), ProcessError> {
            self.inner.invoke_complete(instance, component_id).await
        }

        fn share_payload(
            &self,
            producer: &ComponentInstance,
            payload: BufferHandle,
            consumers: std::num::NonZeroU32,
        ) -> Result<(), ProcessError> {
            self.inner.share_payload(producer, payload, consumers)
        }

        fn release_payload(
            &self,
            producer: &ComponentInstance,
            payload: BufferHandle,
        ) -> Result<(), ProcessError> {
            self.inner.release_payload(producer, payload)
        }

        async fn invoke_init(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
            config: &str,
        ) -> Result<(), ProcessError> {
            self.inner.invoke_init(instance, component_id, config).await
        }

        async fn invoke_teardown(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
        ) {
            self.inner.invoke_teardown(instance, component_id).await
        }
    }

    /// How a component's part in a flow ended, as the host saw it.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Ending {
        /// `sink.complete` was called on `sink`, which had by then received
        /// `pushes` elements, and returned `Ok` if `ok`.
        Completed {
            /// The sink completed.
            sink: ComponentId,
            /// How many elements it had received when it was.
            pushes: usize,
            /// Whether `complete` returned `Ok`.
            ok: bool,
        },
        /// `lifecycle.teardown` was called on the component.
        TornDown(ComponentId),
    }

    /// `ComponentInvoker` wrapper that records which component received
    /// each pushed element, before delegating to a wrapped
    /// [`WasmtimeInvoker`].
    ///
    /// [`RecordingInvoker`] watches one sink. A fanned-out flow has several,
    /// and what matters is that each of them received everything, so this
    /// records `(sink, sequence)` for every push at every sink. It also
    /// records, in order, each [`Ending`]: every sink completed and every
    /// component torn down. Like [`RecordingInvoker`], it is otherwise
    /// transparent — including [`ComponentInvoker::share_payload`], which a
    /// wrapper that failed to forward would turn into an early free on every
    /// fan-out.
    pub struct EverySinkRecordingInvoker {
        inner: WasmtimeInvoker,
        pushes: Arc<Mutex<Vec<(ComponentId, u64)>>>,
        endings: Mutex<Vec<Ending>>,
    }

    impl EverySinkRecordingInvoker {
        /// Create a recorder that appends `(sink, sequence)` to `pushes` for
        /// every element any sink receives.
        pub fn new(pushes: Arc<Mutex<Vec<(ComponentId, u64)>>>) -> Self {
            Self {
                inner: WasmtimeInvoker::new(),
                pushes,
                endings: Mutex::new(Vec::new()),
            }
        }

        /// Every sink completed and every component torn down, in order.
        pub fn endings(&self) -> Vec<Ending> {
            self.endings.lock().expect("endings mutex").clone()
        }
    }

    #[async_trait]
    impl ComponentInvoker for EverySinkRecordingInvoker {
        async fn invoke_pull(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
        ) -> Result<Option<OutputElement>, ProcessError> {
            self.inner.invoke_pull(instance, component_id).await
        }

        async fn invoke_process(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
            element: StreamElement,
        ) -> Result<ProcessResult, ProcessError> {
            self.inner
                .invoke_process(instance, component_id, element)
                .await
        }

        async fn invoke_push(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
            element: StreamElement,
        ) -> Result<BackpressureSignal, ProcessError> {
            self.pushes
                .lock()
                .expect("pushes mutex")
                .push((component_id, element.meta.sequence));
            self.inner
                .invoke_push(instance, component_id, element)
                .await
        }

        async fn invoke_complete(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
        ) -> Result<(), ProcessError> {
            let result = self.inner.invoke_complete(instance, component_id).await;
            let pushes = self
                .pushes
                .lock()
                .expect("pushes mutex")
                .iter()
                .filter(|(sink, _)| *sink == component_id)
                .count();
            self.endings
                .lock()
                .expect("endings mutex")
                .push(Ending::Completed {
                    sink: component_id,
                    pushes,
                    ok: result.is_ok(),
                });
            result
        }

        fn share_payload(
            &self,
            producer: &ComponentInstance,
            payload: BufferHandle,
            consumers: std::num::NonZeroU32,
        ) -> Result<(), ProcessError> {
            self.inner.share_payload(producer, payload, consumers)
        }

        fn release_payload(
            &self,
            producer: &ComponentInstance,
            payload: BufferHandle,
        ) -> Result<(), ProcessError> {
            self.inner.release_payload(producer, payload)
        }

        async fn invoke_init(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
            config: &str,
        ) -> Result<(), ProcessError> {
            self.inner.invoke_init(instance, component_id, config).await
        }

        async fn invoke_teardown(
            &self,
            instance: &mut ComponentInstance,
            component_id: ComponentId,
        ) {
            self.endings
                .lock()
                .expect("endings mutex")
                .push(Ending::TornDown(component_id));
            self.inner.invoke_teardown(instance, component_id).await
        }
    }

    /// Format an absolute filesystem path as a `file://` URI consumable
    /// by the pipeline's `component_ref` resolver.
    pub fn file_uri(absolute_path: &str) -> String {
        format!("file://{absolute_path}")
    }

    // -----------------------------------------------------------------
    // Compiled component fixtures
    // -----------------------------------------------------------------

    /// Resolve a fixture path captured by `build.rs`, or panic with a
    /// message that names the missing toolchain step.
    ///
    /// `build.rs` emits `cargo:rustc-env=TORVYN_<NAME>_WASM=<path>` for
    /// every fixture it manages to build, and downgrades a missing
    /// toolchain to a `cargo:warning` so a plain `cargo test --workspace`
    /// still succeeds on a checkout without `cargo-component`. `option_env!`
    /// mirrors that stance for consumers: this crate always compiles, and
    /// the failure surfaces — with instructions — only when a target that
    /// genuinely needs the artefact runs.
    fn fixture_path(captured: Option<&'static str>, component: &str) -> &'static str {
        captured.unwrap_or_else(|| {
            panic!(
                "the '{component}' Wasm fixture was not built, so this target cannot run. \
                 Install the component toolchain and rebuild:\n  \
                 rustup target add wasm32-wasip2\n  \
                 cargo install cargo-component --locked\n\
                 (If TORVYN_SKIP_WASM_BUILD is set in the environment, unset it.)"
            )
        })
    }

    /// Absolute path to the compiled `echo-source` component.
    ///
    /// # Panics
    /// Panics if `build.rs` could not build the fixture.
    pub fn echo_source_wasm() -> &'static str {
        fixture_path(option_env!("TORVYN_ECHO_SOURCE_WASM"), "echo-source")
    }

    /// Absolute path to the compiled `identity-processor` component.
    ///
    /// # Panics
    /// Panics if `build.rs` could not build the fixture.
    pub fn identity_processor_wasm() -> &'static str {
        fixture_path(
            option_env!("TORVYN_IDENTITY_PROCESSOR_WASM"),
            "identity-processor",
        )
    }

    /// Absolute path to the compiled `echo-sink` component.
    ///
    /// # Panics
    /// Panics if `build.rs` could not build the fixture.
    pub fn echo_sink_wasm() -> &'static str {
        fixture_path(option_env!("TORVYN_ECHO_SINK_WASM"), "echo-sink")
    }

    /// Absolute path to the compiled `net-probe` component, which performs
    /// one network operation per `lifecycle.init` call and reports whether
    /// the sandbox allowed it.
    ///
    /// # Panics
    /// Panics if `build.rs` could not build the fixture.
    pub fn net_probe_wasm() -> &'static str {
        fixture_path(option_env!("TORVYN_NET_PROBE_WASM"), "net-probe")
    }

    /// Absolute path to the compiled `go-echo-source` component (TinyGo).
    ///
    /// # Panics
    /// Panics if `build.rs` could not build the fixture — most often
    /// because TinyGo or `wit-bindgen-go` is not installed.
    #[cfg(feature = "wasm-polyglot")]
    pub fn go_echo_source_wasm() -> &'static str {
        fixture_path(option_env!("TORVYN_GO_ECHO_SOURCE_WASM"), "go-echo-source")
    }

    /// `ComponentId` of the sink stage in the three-stage
    /// Source → Processor → Sink topology used by the real-Wasm
    /// integration tests. `instantiate_pipeline` maps node index `i`
    /// to `ComponentId::new((i as u64) + 1)`, so the sink at index 2
    /// becomes [`ComponentId::new(3)`].
    pub const SINK_COMPONENT_ID: ComponentId = ComponentId::new(3);
}
