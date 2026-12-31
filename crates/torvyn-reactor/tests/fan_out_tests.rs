//! Fan-out and fan-in through the flow driver.
//!
//! A stage feeding several streams used to deliver every element to the first
//! of them and to nothing else. `torvyn check` and `torvyn link` accepted such
//! a manifest, `torvyn run` reported `Completed` with `Errors: 0`, and every
//! branch but one received nothing. Fan-in had the opposite fault: the first
//! ready input always won, so a second source was not pulled until the first
//! ran dry — never, for a source that does not end.
//!
//! The invoker here manages real buffers in a real [`DefaultResourceManager`],
//! the way the Wasmtime invoker does: a producer allocates its output, writes
//! it, and transfers it to the host; every consumer reads its input and
//! releases it when its call returns. So these tests see the bytes a consumer
//! actually read, and whether every buffer was freed exactly once — a buffer
//! freed while a branch had yet to read it fails that branch's read, and one
//! never freed stays live.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::mpsc;

use torvyn_engine::{
    ComponentInstance, ComponentInvoker, OutputElement, ProcessResult, StreamElement,
};
use torvyn_resources::{DefaultResourceManager, OwnerId};
use torvyn_types::{
    BackpressurePolicy, BackpressureSignal, BufferHandle, ComponentId, ComponentRole, CopyReason,
    ElementMeta, EventSink, FlowId, FlowState, InvocationStatus, ObservabilityLevel, ProcessError,
    ResourceId, StreamId,
};

use torvyn_reactor::{
    CancellationReason, FlowCancellation, FlowConfig, FlowDriver, FlowTopology, StageDefinition,
    StreamConfig, StreamConnection, StreamState,
};

// ===========================================================================
// A buffer-managing invoker
// ===========================================================================

/// What a processor stage does with each element.
#[derive(Clone, Copy)]
enum Processing {
    /// Emit one element: the input's bytes followed by `|p<component>`.
    Tag,
    /// Return `n` routed elements, the `i`-th tagged `|r<i>`.
    Route(usize),
}

/// Something a sink received.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Received {
    sink: u64,
    sequence: u64,
    payload: String,
}

/// A [`ComponentInvoker`] whose buffers are real.
///
/// A source's `k`-th element carries `"<source>:<k>"`.
struct BufferInvoker {
    resources: Arc<DefaultResourceManager>,
    flow: FlowId,
    /// Elements a source produces before it completes, unless overridden.
    default_budget: u64,
    budgets: HashMap<u64, u64>,
    processing: Processing,
    /// Whether `share_payload` records the holder count. Turned off only to
    /// show what fan-out does without it.
    share: bool,
    /// Whether `share_payload` fails outright.
    refuse_share: bool,

    pulled: Mutex<HashMap<u64, u64>>,
    received: Mutex<Vec<Received>>,
    /// Each sink completed, with how many elements it had received by then.
    completed: Mutex<Vec<(u64, usize)>>,
    torn_down: Mutex<Vec<u64>>,
    shares: Mutex<Vec<u32>>,
    signals: Mutex<Vec<BackpressureSignal>>,
}

impl BufferInvoker {
    fn new(resources: Arc<DefaultResourceManager>, flow: FlowId, budget: u64) -> Self {
        Self {
            resources,
            flow,
            default_budget: budget,
            budgets: HashMap::new(),
            processing: Processing::Tag,
            share: true,
            refuse_share: false,
            pulled: Mutex::new(HashMap::new()),
            received: Mutex::new(Vec::new()),
            completed: Mutex::new(Vec::new()),
            torn_down: Mutex::new(Vec::new()),
            shares: Mutex::new(Vec::new()),
            signals: Mutex::new(Vec::new()),
        }
    }

    fn with_budget(mut self, source: u64, budget: u64) -> Self {
        self.budgets.insert(source, budget);
        self
    }

    fn with_processing(mut self, processing: Processing) -> Self {
        self.processing = processing;
        self
    }

    fn without_sharing(mut self) -> Self {
        self.share = false;
        self
    }

    fn refusing_to_share(mut self) -> Self {
        self.refuse_share = true;
        self
    }

    fn received(&self) -> Vec<Received> {
        self.received.lock().expect("test mutex").clone()
    }

    /// The payloads one sink received, in arrival order.
    fn payloads_at(&self, sink: u64) -> Vec<String> {
        self.received()
            .into_iter()
            .filter(|r| r.sink == sink)
            .map(|r| r.payload)
            .collect()
    }

    /// Each sink completed, in order, with how many elements it had received
    /// when it was.
    fn completed(&self) -> Vec<(u64, usize)> {
        self.completed.lock().expect("test mutex").clone()
    }

    /// The components torn down, in order.
    fn torn_down(&self) -> Vec<u64> {
        self.torn_down.lock().expect("test mutex").clone()
    }

    fn shares(&self) -> Vec<u32> {
        self.shares.lock().expect("test mutex").clone()
    }

    fn signals(&self) -> Vec<BackpressureSignal> {
        self.signals.lock().expect("test mutex").clone()
    }

    /// Allocate, fill, and hand to the host a buffer holding `bytes`, as a
    /// guest's emitted output is by the time the reactor sees it.
    fn emit(&self, producer: ComponentId, bytes: &[u8]) -> Result<BufferHandle, ProcessError> {
        let owner = OwnerId::Component(producer);
        let fail = |e: torvyn_types::ResourceError| ProcessError::Internal(e.to_string());
        let handle = self
            .resources
            .allocate(owner, bytes.len() as u32, self.flow)
            .map_err(fail)?;
        self.resources
            .write_payload(handle, owner, 0, bytes, self.flow)
            .map_err(fail)?;
        self.resources
            .transfer_ownership(handle, owner, OwnerId::Host)
            .map_err(fail)?;
        Ok(handle)
    }

    /// Read a consumed input and release it, as the Wasmtime invoker does
    /// when the guest's call returns.
    fn consume(&self, payload: BufferHandle) -> Result<String, ProcessError> {
        let fail = |e: torvyn_types::ResourceError| ProcessError::Internal(e.to_string());
        let len = self.resources.payload_len(payload).map_err(fail)?;
        let bytes = self
            .resources
            .read_payload(payload, OwnerId::Host, 0, len, self.flow)
            .map_err(fail)?;
        self.resources
            .release(payload, OwnerId::Host)
            .map_err(fail)?;
        Ok(String::from_utf8(bytes).expect("test payloads are UTF-8"))
    }

    fn output(&self, producer: ComponentId, text: &str) -> Result<OutputElement, ProcessError> {
        Ok(OutputElement {
            meta: ElementMeta::new(0, 0, "text/plain".into()),
            payload: self.emit(producer, text.as_bytes())?,
        })
    }
}

#[async_trait]
impl ComponentInvoker for BufferInvoker {
    async fn invoke_pull(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<Option<OutputElement>, ProcessError> {
        let source = component_id.as_u64();
        let budget = *self.budgets.get(&source).unwrap_or(&self.default_budget);
        let index = {
            let mut pulled = self.pulled.lock().expect("test mutex");
            let count = pulled.entry(source).or_insert(0);
            if *count >= budget {
                return Ok(None);
            }
            *count += 1;
            *count - 1
        };
        self.output(component_id, &format!("{source}:{index}"))
            .map(Some)
    }

    async fn invoke_process(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
        element: StreamElement,
    ) -> Result<ProcessResult, ProcessError> {
        let input = self.consume(element.payload)?;
        let me = component_id.as_u64();
        match self.processing {
            Processing::Tag => Ok(ProcessResult::Output(
                self.output(component_id, &format!("{input}|p{me}"))?,
            )),
            Processing::Route(n) => (0..n)
                .map(|i| self.output(component_id, &format!("{input}|r{i}")))
                .collect::<Result<Vec<_>, _>>()
                .map(ProcessResult::Multiple),
        }
    }

    async fn invoke_push(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
        element: StreamElement,
    ) -> Result<BackpressureSignal, ProcessError> {
        let payload = self.consume(element.payload)?;
        self.received.lock().expect("test mutex").push(Received {
            sink: component_id.as_u64(),
            sequence: element.meta.sequence,
            payload,
        });
        Ok(BackpressureSignal::Ready)
    }

    async fn invoke_complete(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<(), ProcessError> {
        let sink = component_id.as_u64();
        let received = self.payloads_at(sink).len();
        self.completed
            .lock()
            .expect("test mutex")
            .push((sink, received));
        Ok(())
    }

    fn share_payload(
        &self,
        _producer: &ComponentInstance,
        payload: BufferHandle,
        consumers: NonZeroU32,
    ) -> Result<(), ProcessError> {
        self.shares
            .lock()
            .expect("test mutex")
            .push(consumers.get());
        if self.refuse_share {
            return Err(ProcessError::Internal("refused by the test".into()));
        }
        if self.share {
            self.resources
                .share(payload, OwnerId::Host, consumers)
                .map_err(|e| ProcessError::Internal(e.to_string()))?;
        }
        Ok(())
    }

    fn release_payload(
        &self,
        _producer: &ComponentInstance,
        payload: BufferHandle,
    ) -> Result<(), ProcessError> {
        self.resources
            .release(payload, OwnerId::Host)
            .map_err(|e| ProcessError::Internal(e.to_string()))
    }

    async fn invoke_notify_backpressure(
        &self,
        _instance: &mut ComponentInstance,
        _component_id: ComponentId,
        signal: BackpressureSignal,
    ) -> Result<(), ProcessError> {
        self.signals.lock().expect("test mutex").push(signal);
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

    async fn invoke_teardown(&self, _instance: &mut ComponentInstance, component_id: ComponentId) {
        self.torn_down
            .lock()
            .expect("test mutex")
            .push(component_id.as_u64());
    }
}

// ===========================================================================
// Harness
// ===========================================================================

const FLOW: FlowId = FlowId::new(7);

fn stage(id: u64, role: ComponentRole) -> StageDefinition {
    StageDefinition {
        component_id: ComponentId::new(id),
        role,
        fuel_budget: None,
        config: String::new(),
    }
}

fn source(id: u64) -> StageDefinition {
    stage(id, ComponentRole::Source)
}

fn processor(id: u64) -> StageDefinition {
    stage(id, ComponentRole::Processor)
}

fn sink(id: u64) -> StageDefinition {
    stage(id, ComponentRole::Sink)
}

fn conn(from: usize, to: usize) -> StreamConnection {
    StreamConnection {
        from_stage: from,
        to_stage: to,
        config: StreamConfig::default(),
    }
}

fn manager_for(topology: &FlowTopology) -> Arc<DefaultResourceManager> {
    let resources = Arc::new(DefaultResourceManager::new_for_testing());
    resources.register_flow(FLOW);
    for stage in &topology.stages {
        resources.register_component(stage.component_id, None);
    }
    resources
}

/// An [`EventSink`] counting what observability counts a flow's elements by:
/// one entry per element a source emits, one delivery per element a sink
/// consumes — and keeping each backpressure transition, from which
/// observability derives how long a stream stalled.
#[derive(Default)]
struct ElementCounts {
    entered: AtomicU64,
    delivered: AtomicU64,
    backpressure: Mutex<Vec<(StreamId, bool, u64)>>,
}

impl EventSink for ElementCounts {
    fn record_invocation(&self, _: FlowId, _: ComponentId, _: u64, _: u64, _: InvocationStatus) {}

    fn record_element_transfer(&self, _: FlowId, _: StreamId, _: u64, _: u32) {}

    fn record_backpressure(
        &self,
        _: FlowId,
        stream: StreamId,
        activated: bool,
        _: u32,
        timestamp_ns: u64,
    ) {
        self.backpressure
            .lock()
            .unwrap()
            .push((stream, activated, timestamp_ns));
    }

    fn record_copy(
        &self,
        _: FlowId,
        _: ResourceId,
        _: ComponentId,
        _: ComponentId,
        _: u64,
        _: CopyReason,
    ) {
    }

    fn record_element_entered(&self, _: FlowId) {
        self.entered.fetch_add(1, Ordering::Relaxed);
    }

    fn record_flow_latency(&self, _: FlowId, _: u64) {
        self.delivered.fetch_add(1, Ordering::Relaxed);
    }

    fn level(&self) -> ObservabilityLevel {
        ObservabilityLevel::Production
    }
}

/// How a run ended.
struct Run {
    state: FlowState,
    reason: Option<CancellationReason>,
    elements_per_stream: Vec<u64>,
    /// Elements the sources emitted, as observability counts them.
    elements_entered: u64,
    /// Elements the sinks consumed, one per element per sink.
    elements_delivered: u64,
    /// Backpressure transitions reported, in order: stream, whether it
    /// activated, and when.
    backpressure: Vec<(StreamId, bool, u64)>,
}

/// Drive `topology` to completion with every queue `capacity` deep.
async fn run(topology: FlowTopology, invoker: &Arc<BufferInvoker>, capacity: usize) -> Run {
    use torvyn_engine::mock::MockEngine;
    use torvyn_engine::WasmEngine;

    topology
        .validate()
        .expect("the topology under test is valid");

    let streams: Vec<StreamState> = topology
        .connections
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            StreamState::new(
                StreamId::new(idx as u64),
                FLOW,
                topology.stages[c.from_stage].component_id,
                topology.stages[c.to_stage].component_id,
                capacity,
                BackpressurePolicy::BlockProducer,
                0.5,
            )
        })
        .collect();

    let engine = MockEngine::new();
    let mut instances = Vec::new();
    for stage in &topology.stages {
        let compiled = engine.compile_component(b"test").unwrap();
        instances.push(
            engine
                .instantiate(
                    &compiled,
                    MockEngine::mock_imports(),
                    stage.component_id,
                    &torvyn_engine::WasiConfiguration::deny_all(),
                    &torvyn_engine::ComponentLimits::inherit(),
                )
                .await
                .unwrap(),
        );
    }

    let cancellation = FlowCancellation::new();
    let observed = cancellation.clone();
    let counts = Arc::new(ElementCounts::default());
    let (event_tx, _event_rx) = mpsc::channel(4096);
    let driver = FlowDriver::new(
        FLOW,
        FlowConfig::default_with_topology(topology.clone()),
        instances,
        streams,
        Arc::clone(invoker),
        Arc::clone(&counts),
        cancellation,
        event_tx,
    );
    let (_, state, stats) = driver.run().await;

    let mut elements_per_stream = vec![0; topology.connections.len()];
    for (id, metrics) in &stats.stream_stats {
        elements_per_stream[id.as_u64() as usize] = metrics.elements_total;
    }
    let backpressure = counts.backpressure.lock().unwrap().clone();
    Run {
        state,
        reason: observed.reason().cloned(),
        elements_per_stream,
        elements_entered: counts.entered.load(Ordering::Relaxed),
        elements_delivered: counts.delivered.load(Ordering::Relaxed),
        backpressure,
    }
}

/// `"<source>:<k>"` for `k` in `0..count`, followed by `suffix`.
fn expected(source: u64, count: u64, suffix: &str) -> Vec<String> {
    (0..count)
        .map(|k| format!("{source}:{k}{suffix}"))
        .collect()
}

// ===========================================================================
// Fan-out
// ===========================================================================

/// The defect itself: a source with two outgoing streams. Both sinks must
/// receive every element, in order, carrying the bytes the source wrote.
#[tokio::test]
async fn a_source_fanned_out_to_two_sinks_delivers_every_element_to_both() {
    const N: u64 = 100;
    let topology = FlowTopology {
        stages: vec![source(1), sink(2), sink(3)],
        connections: vec![conn(0, 1), conn(0, 2)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    assert_eq!(invoker.payloads_at(2), expected(1, N, ""));
    assert_eq!(invoker.payloads_at(3), expected(1, N, ""));
    assert_eq!(outcome.elements_per_stream, vec![N, N]);

    // Observability counts each element once, at the source, and once per
    // sink it reached.
    assert_eq!(outcome.elements_entered, N);
    assert_eq!(outcome.elements_delivered, 2 * N);

    // Each element is one emission, so both branches see it under the same
    // sequence number.
    let received = invoker.received();
    for k in 0..N {
        let sequences: Vec<u64> = received
            .iter()
            .filter(|r| r.payload == format!("1:{k}"))
            .map(|r| r.sequence)
            .collect();
        assert_eq!(sequences.len(), 2, "element {k} reached {sequences:?}");
        assert_eq!(sequences[0], sequences[1], "element {k} was renumbered");
    }

    // One buffer per element, shared by both sinks and freed by the second.
    assert_eq!(invoker.shares(), vec![2; N as usize]);
    assert_eq!(
        resources.live_resource_count(),
        0,
        "a buffer outlived both sinks"
    );

    // The payload was written once and read once per sink — no copy was made
    // to give the second branch a buffer of its own.
    let copies = resources.flow_copy_stats(FLOW);
    assert_eq!(copies.copies_by_reason[1], N, "ComponentToHost writes");
    assert_eq!(copies.copies_by_reason[0], 2 * N, "HostToComponent reads");
    assert_eq!(copies.total_copy_ops, 3 * N);
}

/// The same fault one stage later: a processor whose output feeds two sinks.
#[tokio::test]
async fn a_processor_fanned_out_to_two_sinks_delivers_every_element_to_both() {
    const N: u64 = 100;
    let topology = FlowTopology {
        stages: vec![source(1), processor(2), sink(3), sink(4)],
        connections: vec![conn(0, 1), conn(1, 2), conn(1, 3)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    assert_eq!(invoker.payloads_at(3), expected(1, N, "|p2"));
    assert_eq!(invoker.payloads_at(4), expected(1, N, "|p2"));
    assert_eq!(outcome.elements_per_stream, vec![N, N, N]);
    // A processor's output is the same element, not a new one entering.
    assert_eq!(outcome.elements_entered, N);
    assert_eq!(outcome.elements_delivered, 2 * N);

    // Only the processor's output is shared; the source feeds one stream.
    assert_eq!(invoker.shares(), vec![2; N as usize]);
    assert_eq!(resources.live_resource_count(), 0);

    let copies = resources.flow_copy_stats(FLOW);
    assert_eq!(
        copies.copies_by_reason[1],
        2 * N,
        "source + processor writes"
    );
    assert_eq!(
        copies.copies_by_reason[0],
        3 * N,
        "processor + two sink reads"
    );
}

/// Branches need not be alike. Here one is a bare sink, one passes through a
/// processor first, and a third is another bare sink — so the shared buffer
/// is released by consumers at different depths, in an order the scheduler
/// chooses.
#[tokio::test]
async fn branches_of_different_depths_each_receive_every_element() {
    const N: u64 = 60;
    let topology = FlowTopology {
        stages: vec![source(1), sink(2), processor(3), sink(4), sink(5)],
        connections: vec![conn(0, 1), conn(0, 2), conn(2, 3), conn(0, 4)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    assert_eq!(invoker.payloads_at(2), expected(1, N, ""));
    assert_eq!(invoker.payloads_at(4), expected(1, N, "|p3"));
    assert_eq!(invoker.payloads_at(5), expected(1, N, ""));
    assert_eq!(invoker.shares(), vec![3; N as usize]);
    assert_eq!(resources.live_resource_count(), 0);
}

/// Fan-out that reconverges: two paths from one source into one sink. The
/// sink receives each element once per path, and nothing leaks.
#[tokio::test]
async fn a_diamond_delivers_each_element_once_along_each_path() {
    const N: u64 = 50;
    let topology = FlowTopology {
        stages: vec![source(1), processor(2), processor(3), sink(4)],
        connections: vec![conn(0, 1), conn(0, 2), conn(1, 3), conn(2, 3)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    let mut arrived = invoker.payloads_at(4);
    arrived.sort();
    let mut wanted: Vec<String> = expected(1, N, "|p2")
        .into_iter()
        .chain(expected(1, N, "|p3"))
        .collect();
    wanted.sort();
    assert_eq!(arrived, wanted);
    assert_eq!(resources.live_resource_count(), 0);
    assert_eq!(outcome.elements_entered, N);
    assert_eq!(outcome.elements_delivered, 2 * N);
}

/// A pipeline without fan-out must not pay for it: nothing is shared.
#[tokio::test]
async fn a_linear_pipeline_shares_nothing() {
    const N: u64 = 40;
    let topology = FlowTopology {
        stages: vec![source(1), processor(2), sink(3)],
        connections: vec![conn(0, 1), conn(1, 2)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    assert_eq!(invoker.payloads_at(3), expected(1, N, "|p2"));
    assert!(invoker.shares().is_empty(), "{:?}", invoker.shares());
    assert_eq!(resources.live_resource_count(), 0);
}

/// Why the payload is shared at all. If the holder count is not recorded,
/// the first branch to consume an element frees its buffer, and the next
/// branch's read finds it gone. The flow fails rather than delivering
/// garbage — this is the hazard `share_payload` exists to prevent.
#[tokio::test]
async fn without_sharing_the_first_branch_frees_the_buffer_the_others_need() {
    let topology = FlowTopology {
        stages: vec![source(1), sink(2), sink(3)],
        connections: vec![conn(0, 1), conn(0, 2)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, 10).without_sharing());

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Failed);
    assert_eq!(
        invoker.received().len(),
        1,
        "only the first branch should have read the element before it was freed"
    );
}

/// A payload that cannot be shared must not be delivered to some branches
/// and not others. The flow fails, and no branch receives the element.
#[tokio::test]
async fn a_payload_that_cannot_be_shared_fails_the_flow_and_reaches_no_branch() {
    let topology = FlowTopology {
        stages: vec![source(1), sink(2), sink(3)],
        connections: vec![conn(0, 1), conn(0, 2)],
    };
    let resources = manager_for(&topology);
    let invoker =
        Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, 10).refusing_to_share());

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Failed);
    assert!(invoker.received().is_empty(), "{:?}", invoker.received());
    match outcome.reason {
        Some(CancellationReason::DownstreamError { component, error }) => {
            assert_eq!(component, ComponentId::new(1), "the emitting stage");
            assert!(
                error.to_string().contains("could not share"),
                "the reason should say what failed: {error}"
            );
        }
        other => panic!("expected the source to be blamed, got {other:?}"),
    }
}

// ===========================================================================
// Fan-in
// ===========================================================================

/// Two sources feeding one sink are pulled in turn. The first ready source
/// used to win every time, so the second was not pulled until the first ran
/// dry — and a source that never ends would have starved it forever.
#[tokio::test]
async fn two_sources_feeding_one_sink_are_pulled_in_turn() {
    const N: u64 = 50;
    let topology = FlowTopology {
        stages: vec![source(1), source(2), sink(3)],
        connections: vec![conn(0, 2), conn(1, 2)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    let arrivals = invoker.payloads_at(3);
    assert_eq!(arrivals.len() as u64, 2 * N);
    // Two sources, N elements each: every one enters and is delivered once.
    assert_eq!(outcome.elements_entered, 2 * N);
    assert_eq!(outcome.elements_delivered, 2 * N);
    for (i, payload) in arrivals.iter().enumerate() {
        let source = if i % 2 == 0 { 1 } else { 2 };
        assert_eq!(
            *payload,
            format!("{source}:{}", i / 2),
            "arrival {i} is out of turn: {arrivals:?}"
        );
    }
    assert_eq!(resources.live_resource_count(), 0);
}

/// When one source of a fan-in finishes first, the other carries on alone,
/// and the flow completes once both are done.
#[tokio::test]
async fn a_fan_in_outlives_the_source_that_finishes_first() {
    let topology = FlowTopology {
        stages: vec![source(1), source(2), sink(3)],
        connections: vec![conn(0, 2), conn(1, 2)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(
        BufferInvoker::new(Arc::clone(&resources), FLOW, 0)
            .with_budget(1, 3)
            .with_budget(2, 6),
    );

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    assert_eq!(
        invoker.payloads_at(3),
        ["1:0", "2:0", "1:1", "2:1", "1:2", "2:2", "2:3", "2:4", "2:5"]
    );
}

/// A processor reading two streams takes them in turn too.
#[tokio::test]
async fn a_processor_reading_two_streams_takes_them_in_turn() {
    const N: u64 = 20;
    let topology = FlowTopology {
        stages: vec![source(1), source(2), processor(3), sink(4)],
        connections: vec![conn(0, 2), conn(1, 2), conn(2, 3)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    let arrivals = invoker.payloads_at(4);
    let interleaved: Vec<String> = (0..N)
        .flat_map(|k| [format!("1:{k}|p3"), format!("2:{k}|p3")])
        .collect();
    assert_eq!(arrivals, interleaved);
    assert_eq!(resources.live_resource_count(), 0);
}

// ===========================================================================
// Backpressure across branches
// ===========================================================================

/// A fanned-out source is congested while any of its streams is, so it must
/// hear one `Pause` when the first fills and one `Ready` when the last
/// drains. Relaying each stream's transitions would tell it to pause twice
/// and then to resume while a branch was still full.
#[tokio::test]
async fn a_fanned_out_source_hears_each_congestion_once() {
    let topology = FlowTopology {
        stages: vec![source(1), sink(2), sink(3)],
        connections: vec![conn(0, 1), conn(0, 2)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, 8));

    // Capacity 1: every element fills both streams at once, and they drain
    // one sink at a time.
    let outcome = run(topology, &invoker, 1).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    let signals = invoker.signals();
    assert!(
        signals.len() >= 2,
        "no congestion was signalled: {signals:?}"
    );
    assert_eq!(signals[0], BackpressureSignal::Pause, "{signals:?}");
    for pair in signals.windows(2) {
        assert_ne!(
            pair[0], pair[1],
            "consecutive identical signals: {signals:?}"
        );
    }

    // Backpressure throttled the source without costing either branch an
    // element.
    assert_eq!(invoker.payloads_at(2), expected(1, 8, ""));
    assert_eq!(invoker.payloads_at(3), expected(1, 8, ""));
    assert_eq!(resources.live_resource_count(), 0);

    // Observability measures a stall as the time between a stream's
    // activation and its deactivation, so each stream's transitions must
    // alternate, starting with an activation, in non-decreasing time — and
    // a completed flow has drained every queue, so none is left stalled.
    assert!(
        !outcome.backpressure.is_empty(),
        "no transition was reported"
    );
    for stream in [StreamId::new(0), StreamId::new(1)] {
        let transitions: Vec<(bool, u64)> = outcome
            .backpressure
            .iter()
            .filter(|(id, _, _)| *id == stream)
            .map(|&(_, activated, at)| (activated, at))
            .collect();
        for (i, (activated, _)) in transitions.iter().enumerate() {
            assert_eq!(*activated, i % 2 == 0, "stream {stream}: {transitions:?}");
        }
        assert!(
            transitions.windows(2).all(|pair| pair[0].1 <= pair[1].1),
            "stream {stream}: timestamps go backwards: {transitions:?}"
        );
        assert_eq!(
            transitions.len() % 2,
            0,
            "stream {stream} is still stalled: {transitions:?}"
        );
    }
}

/// The slowest branch sets the pace. With queues one deep, the source cannot
/// be pulled again until both sinks have taken its last element, so neither
/// branch is ever more than one element ahead of the other.
#[tokio::test]
async fn no_branch_runs_ahead_of_another_by_more_than_its_queue() {
    let topology = FlowTopology {
        stages: vec![source(1), sink(2), sink(3)],
        connections: vec![conn(0, 1), conn(0, 2)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, 30));

    let outcome = run(topology, &invoker, 1).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    let (mut a, mut b) = (0i64, 0i64);
    for received in invoker.received() {
        match received.sink {
            2 => a += 1,
            3 => b += 1,
            other => panic!("unexpected sink {other}"),
        }
        assert!((a - b).abs() <= 1, "one branch ran ahead: {a} vs {b}");
    }
    assert_eq!((a, b), (30, 30));
}

// ===========================================================================
// Routing by position
// ===========================================================================

/// `ProcessResult::Multiple` routes: element `i` goes to output stream `i`
/// and nowhere else, so nothing is shared, and a stream at a position the
/// result does not reach receives nothing.
#[tokio::test]
async fn a_routed_result_reaches_only_the_stream_at_each_position() {
    const N: u64 = 10;
    let topology = FlowTopology {
        stages: vec![source(1), processor(2), sink(3), sink(4), sink(5)],
        connections: vec![conn(0, 1), conn(1, 2), conn(1, 3), conn(1, 4)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(
        BufferInvoker::new(Arc::clone(&resources), FLOW, N).with_processing(Processing::Route(2)),
    );

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    assert_eq!(invoker.payloads_at(3), expected(1, N, "|r0"));
    assert_eq!(invoker.payloads_at(4), expected(1, N, "|r1"));
    assert!(invoker.payloads_at(5).is_empty());
    assert!(
        invoker.shares().is_empty(),
        "a routed element has one consumer"
    );
    assert_eq!(resources.live_resource_count(), 0);
}

/// A routed result with more elements than the stage has streams is the
/// component's error, and the flow fails naming it. The surplus used to be
/// dropped without a word.
#[tokio::test]
async fn a_routed_result_with_more_elements_than_streams_fails_the_flow() {
    let topology = FlowTopology {
        stages: vec![source(1), processor(2), sink(3), sink(4)],
        connections: vec![conn(0, 1), conn(1, 2), conn(1, 3)],
    };
    let resources = manager_for(&topology);
    let invoker = Arc::new(
        BufferInvoker::new(Arc::clone(&resources), FLOW, 5).with_processing(Processing::Route(3)),
    );

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Failed);
    assert!(invoker.received().is_empty(), "{:?}", invoker.received());
    match outcome.reason {
        Some(CancellationReason::DownstreamError { component, error }) => {
            assert_eq!(component, ComponentId::new(2));
            assert!(
                error.to_string().contains("3 routed elements"),
                "the reason should say what was wrong: {error}"
            );
        }
        other => panic!("expected the processor to be blamed, got {other:?}"),
    }

    // The undelivered buffers are still the flow's, so the terminal sweep the
    // coordinator runs returns them.
    let swept = resources.reclaim_flow_buffers(FLOW);
    assert_eq!(swept.returned_to_pool + swept.deallocated, 3);
    assert_eq!(resources.live_resource_count(), 0);
}

// ===========================================================================
// The end of the stream
// ===========================================================================

/// Every stream of `topology`, as `(producer, consumer)` component ids.
fn edges(topology: &FlowTopology) -> Vec<(u64, u64)> {
    topology
        .connections
        .iter()
        .map(|c| {
            (
                topology.stages[c.from_stage].component_id.as_u64(),
                topology.stages[c.to_stage].component_id.as_u64(),
            )
        })
        .collect()
}

/// Every component of the flow was torn down exactly once, each after every
/// stage it feeds — the reverse of the order data flows in.
fn assert_torn_down_downstream_first(
    invoker: &BufferInvoker,
    components: u64,
    edges: &[(u64, u64)],
) {
    let torn_down = invoker.torn_down();
    let mut each = torn_down.clone();
    each.sort_unstable();
    assert_eq!(each, (1..=components).collect::<Vec<_>>(), "{torn_down:?}");

    let position = |id: u64| torn_down.iter().position(|&c| c == id);
    for &(producer, consumer) in edges {
        assert!(
            position(consumer) < position(producer),
            "{consumer} was torn down after {producer}, which feeds it: {torn_down:?}"
        );
    }
}

/// When a fanned-out flow ends, each branch's sink is told so exactly once,
/// and only after every element meant for it has arrived — however deep the
/// branch, and whichever branch the scheduler finished first.
#[tokio::test]
async fn every_branch_of_a_fan_out_is_completed_once_after_its_last_element() {
    const N: u64 = 60;
    let topology = FlowTopology {
        stages: vec![source(1), sink(2), processor(3), sink(4), sink(5)],
        connections: vec![conn(0, 1), conn(0, 2), conn(2, 3), conn(0, 4)],
    };
    let edges = edges(&topology);
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    let mut completed = invoker.completed();
    completed.sort_unstable();
    let n = N as usize;
    assert_eq!(completed, vec![(2, n), (4, n), (5, n)]);
    assert_torn_down_downstream_first(&invoker, 5, &edges);
}

/// A sink two paths reconverge on is completed once, after both paths are
/// done, not when the first of them runs dry.
#[tokio::test]
async fn a_diamond_completes_its_sink_once_after_both_paths() {
    const N: u64 = 50;
    let topology = FlowTopology {
        stages: vec![source(1), processor(2), processor(3), sink(4)],
        connections: vec![conn(0, 1), conn(0, 2), conn(1, 3), conn(2, 3)],
    };
    let edges = edges(&topology);
    let resources = manager_for(&topology);
    let invoker = Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, N));

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    assert_eq!(invoker.completed(), vec![(4, 2 * N as usize)]);
    assert_torn_down_downstream_first(&invoker, 4, &edges);
}

/// A sink fed by two sources is completed once, after the longer-lived of
/// them has finished — not when the first source ends.
#[tokio::test]
async fn a_fan_in_completes_its_sink_once_after_every_source_ends() {
    let topology = FlowTopology {
        stages: vec![source(1), source(2), sink(3)],
        connections: vec![conn(0, 2), conn(1, 2)],
    };
    let edges = edges(&topology);
    let resources = manager_for(&topology);
    let invoker = Arc::new(
        BufferInvoker::new(Arc::clone(&resources), FLOW, 0)
            .with_budget(1, 3)
            .with_budget(2, 6),
    );

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Completed, "{:?}", outcome.reason);
    assert_eq!(invoker.completed(), vec![(3, 9)]);
    assert_torn_down_downstream_first(&invoker, 3, &edges);
}

/// A flow that failed has no complete stream to signal, so no sink is told
/// that it ended well. Every component still releases what it holds.
#[tokio::test]
async fn a_failed_fan_out_completes_no_sink_but_tears_every_component_down() {
    let topology = FlowTopology {
        stages: vec![source(1), sink(2), sink(3)],
        connections: vec![conn(0, 1), conn(0, 2)],
    };
    let edges = edges(&topology);
    let resources = manager_for(&topology);
    let invoker =
        Arc::new(BufferInvoker::new(Arc::clone(&resources), FLOW, 10).refusing_to_share());

    let outcome = run(topology, &invoker, 64).await;

    assert_eq!(outcome.state, FlowState::Failed);
    assert!(invoker.completed().is_empty(), "{:?}", invoker.completed());
    assert_torn_down_downstream_first(&invoker, 3, &edges);
}
