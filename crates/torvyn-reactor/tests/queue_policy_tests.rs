//! What a full queue does, under each [`BackpressurePolicy`].
//!
//! Three of the four policies used to do nothing. A manifest could ask for
//! `drop-oldest`; the request was parsed, validated, and carried as far as
//! the stream it was for, and nothing there read it. Every full queue blocked
//! its producer.
//!
//! These run on a paused clock. The source here takes a millisecond to
//! produce each element, as one reading an instrument would, and that is the
//! only thing that takes time, so what a queue holds when its sink's pause
//! ends does not depend on the machine. The buffers are real: a discarded
//! element whose buffer is not released leaves it live when the flow is over,
//! and one released twice, or while another branch had yet to read it, fails
//! the flow.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::time::Instant;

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
    CancellationReason, ErrorPolicy, FlowCancellation, FlowCompletionStats, FlowConfig, FlowDriver,
    FlowTopology, SinkPauseConfig, StageDefinition, StreamConfig, StreamConnection, StreamState,
};

const FLOW: FlowId = FlowId::new(9);
const MS: Duration = Duration::from_millis(1);

/// How long a sink goes without an element after its first `pause`. Several
/// queues' worth of elements are produced meanwhile.
const PAUSE: Duration = Duration::from_millis(20);

/// How many elements every queue here holds.
const CAPACITY: usize = 4;

// ===========================================================================
// The components
// ===========================================================================

/// What a processor stage does with each element.
#[derive(Clone, Copy)]
enum Processing {
    /// Pass its bytes on.
    Forward,
    /// Pass its bytes on to each of the first `n` streams, separately.
    Route(usize),
}

/// A [`ComponentInvoker`] whose buffers are real and whose source keeps time.
///
/// The source's `k`-th element carries the text `k`.
struct Components {
    resources: Arc<DefaultResourceManager>,
    /// Elements the source produces before it completes.
    elements: u32,
    processing: Processing,
    /// Sinks that answer `pause` to the element numbered.
    pauses_at: HashMap<ComponentId, u32>,

    pulled: Mutex<Vec<Instant>>,
    /// Buffers live at each pull.
    live: Mutex<Vec<u32>>,
    received: Mutex<Vec<(ComponentId, u32, Instant)>>,
    completed: Mutex<Vec<ComponentId>>,
    signals: Mutex<Vec<BackpressureSignal>>,
    shares: Mutex<Vec<u32>>,
}

impl Components {
    fn new(topology: &FlowTopology, elements: u32) -> Self {
        let resources = Arc::new(DefaultResourceManager::new_for_testing());
        resources.register_flow(FLOW);
        for stage in &topology.stages {
            resources.register_component(stage.component_id, None);
        }
        Self {
            resources,
            elements,
            processing: Processing::Forward,
            pauses_at: HashMap::new(),
            pulled: Mutex::default(),
            live: Mutex::default(),
            received: Mutex::default(),
            completed: Mutex::default(),
            signals: Mutex::default(),
            shares: Mutex::default(),
        }
    }

    /// With `sink` answering `pause` to `element`, and `ready` to the rest.
    fn pausing(mut self, sink: u64, element: u32) -> Self {
        self.pauses_at.insert(ComponentId::new(sink), element);
        self
    }

    fn routing_to(mut self, streams: usize) -> Self {
        self.processing = Processing::Route(streams);
        self
    }

    /// The elements `sink` received, in order, and when.
    fn deliveries_to(&self, sink: u64) -> Vec<(u32, Instant)> {
        let sink = ComponentId::new(sink);
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|(to, _, _)| *to == sink)
            .map(|(_, element, at)| (*element, *at))
            .collect()
    }

    /// The elements `sink` received, in order.
    fn received_by(&self, sink: u64) -> Vec<u32> {
        self.deliveries_to(sink).iter().map(|d| d.0).collect()
    }

    /// The elements `sink` did not receive.
    fn missed_by(&self, sink: u64) -> Vec<u32> {
        let received = self.received_by(sink);
        (0..self.elements)
            .filter(|element| !received.contains(element))
            .collect()
    }

    /// The longest the source went between one element and the next.
    fn longest_gap_between_pulls(&self) -> Duration {
        self.pulled
            .lock()
            .unwrap()
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .max()
            .expect("the source was pulled more than once")
    }

    fn most_buffers_live(&self) -> u32 {
        *self.live.lock().unwrap().iter().max().expect("a pull")
    }

    /// Allocate and fill a buffer, and hand it to the host, as a guest's
    /// output is by the time the reactor sees it.
    fn emit(&self, producer: ComponentId, element: u32) -> Result<OutputElement, ProcessError> {
        let owner = OwnerId::Component(producer);
        let bytes = element.to_string();
        let payload = self
            .resources
            .allocate(owner, bytes.len() as u32, FLOW)
            .map_err(internal)?;
        self.resources
            .write_payload(payload, owner, 0, bytes.as_bytes(), FLOW)
            .map_err(internal)?;
        self.resources
            .transfer_ownership(payload, owner, OwnerId::Host)
            .map_err(internal)?;
        Ok(OutputElement {
            meta: ElementMeta::new(0, 0, "text/plain".into()),
            payload,
        })
    }

    /// Read an input and release it, as the Wasmtime invoker does when the
    /// guest's call returns.
    fn consume(&self, payload: BufferHandle) -> Result<u32, ProcessError> {
        let len = self.resources.payload_len(payload).map_err(internal)?;
        let bytes = self
            .resources
            .read_payload(payload, OwnerId::Host, 0, len, FLOW)
            .map_err(internal)?;
        self.resources
            .release(payload, OwnerId::Host)
            .map_err(internal)?;
        Ok(String::from_utf8(bytes)
            .expect("payloads are text")
            .parse()
            .expect("payloads are numbers"))
    }
}

fn internal(e: torvyn_types::ResourceError) -> ProcessError {
    ProcessError::Internal(e.to_string())
}

#[async_trait]
impl ComponentInvoker for Components {
    async fn invoke_pull(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<Option<OutputElement>, ProcessError> {
        self.live
            .lock()
            .unwrap()
            .push(self.resources.live_resource_count());
        let element = self.pulled.lock().unwrap().len() as u32;
        if element == self.elements {
            return Ok(None);
        }
        tokio::time::sleep(MS).await;
        self.pulled.lock().unwrap().push(Instant::now());
        self.emit(component_id, element).map(Some)
    }

    async fn invoke_process(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
        element: StreamElement,
    ) -> Result<ProcessResult, ProcessError> {
        let element = self.consume(element.payload)?;
        match self.processing {
            Processing::Forward => self.emit(component_id, element).map(ProcessResult::Output),
            Processing::Route(streams) => (0..streams)
                .map(|_| self.emit(component_id, element))
                .collect::<Result<_, _>>()
                .map(ProcessResult::Multiple),
        }
    }

    async fn invoke_push(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
        element: StreamElement,
    ) -> Result<BackpressureSignal, ProcessError> {
        let element = self.consume(element.payload)?;
        self.received
            .lock()
            .unwrap()
            .push((component_id, element, Instant::now()));
        Ok(if self.pauses_at.get(&component_id) == Some(&element) {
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
        self.completed.lock().unwrap().push(component_id);
        Ok(())
    }

    fn share_payload(
        &self,
        _producer: &ComponentInstance,
        payload: BufferHandle,
        consumers: NonZeroU32,
    ) -> Result<(), ProcessError> {
        self.shares.lock().unwrap().push(consumers.get());
        self.resources
            .share(payload, OwnerId::Host, consumers)
            .map_err(internal)
    }

    fn release_payload(
        &self,
        _producer: &ComponentInstance,
        payload: BufferHandle,
    ) -> Result<(), ProcessError> {
        self.resources
            .release(payload, OwnerId::Host)
            .map_err(internal)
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
        _component_id: ComponentId,
        signal: BackpressureSignal,
    ) -> Result<(), ProcessError> {
        self.signals.lock().unwrap().push(signal);
        Ok(())
    }

    async fn invoke_teardown(&self, _instance: &mut ComponentInstance, _: ComponentId) {}
}

/// Every element reported dropped: the stream, and its sequence number.
#[derive(Default)]
struct Drops(Mutex<Vec<(u64, u64)>>);

impl EventSink for Drops {
    fn record_invocation(&self, _: FlowId, _: ComponentId, _: u64, _: u64, _: InvocationStatus) {}

    fn record_element_transfer(&self, _: FlowId, _: StreamId, _: u64, _: u32) {}

    fn record_element_dropped(&self, flow: FlowId, stream: StreamId, sequence: u64) {
        assert_eq!(flow, FLOW);
        self.0.lock().unwrap().push((stream.as_u64(), sequence));
    }

    fn record_backpressure(&self, _: FlowId, _: StreamId, _: bool, _: u32, _: u64) {}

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

    fn level(&self) -> ObservabilityLevel {
        ObservabilityLevel::Production
    }
}

// ===========================================================================
// Harness
// ===========================================================================

use BackpressurePolicy::{BlockProducer, DropNewest, DropOldest, Error};

fn stage(id: u64, role: ComponentRole) -> StageDefinition {
    StageDefinition {
        component_id: ComponentId::new(id),
        role,
        fuel_budget: None,
        config: String::new(),
    }
}

/// A flow whose stages, numbered from 1, have `roles`, joined by `edges`:
/// from which stage, to which, and what a full queue there does.
fn flow(roles: &[ComponentRole], edges: &[(u64, u64, BackpressurePolicy)]) -> FlowTopology {
    let topology = FlowTopology {
        stages: roles
            .iter()
            .zip(1..)
            .map(|(role, id)| stage(id, *role))
            .collect(),
        connections: edges
            .iter()
            .map(|(from, to, policy)| StreamConnection {
                from_stage: *from as usize - 1,
                to_stage: *to as usize - 1,
                config: StreamConfig {
                    capacity: Some(CAPACITY),
                    backpressure_policy: Some(*policy),
                    low_watermark_ratio: None,
                },
            })
            .collect(),
    };
    topology.validate().expect("the topology is valid");
    topology
}

/// A source feeding a sink through one queue.
fn source_to_sink(policy: BackpressurePolicy) -> FlowTopology {
    flow(
        &[ComponentRole::Source, ComponentRole::Sink],
        &[(1, 2, policy)],
    )
}

/// How a flow ended.
struct Ended {
    state: FlowState,
    reason: Option<CancellationReason>,
    stats: FlowCompletionStats,
    /// The sequence numbers of the elements reported dropped, by stream.
    reported: Vec<(u64, u64)>,
    /// Buffers still live once it had.
    live: u32,
}

impl Ended {
    /// Elements stream `id` counted as dropped.
    fn dropped_on(&self, id: u64) -> u64 {
        self.stats.stream_stats[&StreamId::new(id)].elements_dropped
    }

    fn backpressure_events_on(&self, id: u64) -> u64 {
        self.stats.stream_stats[&StreamId::new(id)].backpressure_events
    }
}

async fn run(topology: FlowTopology, components: &Arc<Components>) -> Ended {
    run_with(topology, components, |_| {}).await
}

async fn run_with(
    topology: FlowTopology,
    components: &Arc<Components>,
    configure: impl FnOnce(&mut FlowConfig),
) -> Ended {
    use torvyn_engine::mock::MockEngine;
    use torvyn_engine::WasmEngine;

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
    let streams = topology
        .connections
        .iter()
        .zip(0..)
        .map(|(c, id)| {
            StreamState::new(
                StreamId::new(id),
                FLOW,
                topology.stages[c.from_stage].component_id,
                topology.stages[c.to_stage].component_id,
                c.config.capacity.expect("set by `flow`"),
                c.config.backpressure_policy.expect("set by `flow`"),
                0.5,
            )
        })
        .collect();

    let mut config = FlowConfig::default_with_topology(topology);
    config.sink_pause = SinkPauseConfig {
        initial_backoff: PAUSE,
        max_backoff: PAUSE,
    };
    configure(&mut config);

    let cancellation = FlowCancellation::new();
    let drops = Arc::new(Drops::default());
    let (event_tx, _event_rx) = mpsc::channel(4096);
    let driver = FlowDriver::new(
        FLOW,
        config,
        instances,
        streams,
        Arc::clone(components),
        Arc::clone(&drops),
        cancellation.clone(),
        event_tx,
    );
    let (_, state, stats) = driver.run().await;
    let reported = drops.0.lock().unwrap().clone();
    Ended {
        state,
        reason: cancellation.reason().cloned(),
        stats,
        reported,
        live: components.resources.live_resource_count(),
    }
}

/// Assert that `elements` are consecutive, and return the first and last.
#[track_caller]
fn consecutive(elements: &[u32]) -> (u32, u32) {
    let (first, last) = (
        *elements.first().expect("some elements"),
        *elements.last().expect("some elements"),
    );
    assert_eq!(elements, (first..=last).collect::<Vec<_>>());
    (first, last)
}

/// The same, for the elements reported dropped on `stream` of a flow in which
/// an element and its sequence number are the same.
fn reported_on(ended: &Ended, stream: u64) -> Vec<u32> {
    ended
        .reported
        .iter()
        .filter(|(on, _)| *on == stream)
        .map(|(_, sequence)| *sequence as u32)
        .collect()
}

// ===========================================================================
// One queue
// ===========================================================================

/// The control: what every policy used to do. The source stops while its sink
/// does, and nothing is lost.
#[tokio::test(start_paused = true)]
async fn block_producer_holds_the_source_back_and_loses_nothing() {
    let topology = source_to_sink(BlockProducer);
    let components = Arc::new(Components::new(&topology, 60).pausing(2, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Completed);
    assert_eq!(components.received_by(2), (0..60).collect::<Vec<_>>());
    assert!(
        components.longest_gap_between_pulls() > PAUSE / 2,
        "the source ran on while the queue was full"
    );
    assert_eq!(ended.backpressure_events_on(0), 1);
    assert_eq!(
        *components.signals.lock().unwrap(),
        [BackpressureSignal::Pause, BackpressureSignal::Ready]
    );
    assert_eq!(ended.stats.total_elements_dropped, 0);
    assert_eq!(ended.reported, []);
    assert_eq!(ended.live, 0);
}

/// `drop-oldest`: the source runs on, and a sink that comes back from a pause
/// is given what is freshest.
#[tokio::test(start_paused = true)]
async fn drop_oldest_keeps_the_source_running_and_the_freshest_elements() {
    let topology = source_to_sink(DropOldest);
    let components = Arc::new(Components::new(&topology, 60).pausing(2, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Completed);
    assert_eq!(ended.reason, Some(CancellationReason::SourceComplete));

    // Everything produced from the pause on made way, up to the queue's worth
    // that was newest when the pause ended.
    let missed = components.missed_by(2);
    let (first, last) = consecutive(&missed);
    assert_eq!(first, 6, "the oldest element queued goes first");
    let deliveries = components.deliveries_to(2);
    let (resumed_with, resumed_at) = deliveries[6];
    assert_eq!(resumed_with, last + 1);
    let produced = components.pulled.lock().unwrap().clone();
    let newest_then = produced.iter().filter(|at| **at <= resumed_at).count() as u32 - 1;
    assert_eq!(
        newest_then - resumed_with + 1,
        CAPACITY as u32,
        "the queue held the newest {CAPACITY} elements"
    );

    // Each is counted and reported once.
    assert_eq!(ended.dropped_on(0), missed.len() as u64);
    assert_eq!(ended.stats.total_elements_dropped, missed.len() as u64);
    assert_eq!(reported_on(&ended, 0), missed);

    // The source is not held back, so it is not told to pause.
    assert!(components.longest_gap_between_pulls() < 3 * MS);
    assert_eq!(ended.backpressure_events_on(0), 0);
    assert_eq!(*components.signals.lock().unwrap(), []);

    // And the buffers of what was dropped do not wait for the flow to end.
    assert!(
        components.most_buffers_live() <= CAPACITY as u32,
        "{} buffers were live at once",
        components.most_buffers_live()
    );
    assert_eq!(ended.live, 0);
    assert_eq!(
        *components.completed.lock().unwrap(),
        [ComponentId::new(2)],
        "losing elements it was asked to lose does not fail the flow"
    );
}

/// `drop-newest`: the source runs on, and what was queued first stays.
#[tokio::test(start_paused = true)]
async fn drop_newest_keeps_the_source_running_and_the_elements_already_queued() {
    let topology = source_to_sink(DropNewest);
    let components = Arc::new(Components::new(&topology, 60).pausing(2, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Completed);
    let missed = components.missed_by(2);
    let (first, _) = consecutive(&missed);
    assert_eq!(
        first,
        6 + CAPACITY as u32,
        "the queue filled, and then arrivals were turned away"
    );
    assert_eq!(ended.dropped_on(0), missed.len() as u64);
    assert_eq!(reported_on(&ended, 0), missed);

    // Both dropping policies lose the elements of the same few milliseconds;
    // only which ones differs.
    let pause = PAUSE.as_millis() as usize;
    assert!(
        (pause - 2 * CAPACITY..=pause).contains(&missed.len()),
        "{} dropped over a pause of {pause} elements",
        missed.len()
    );

    assert!(components.longest_gap_between_pulls() < 3 * MS);
    assert_eq!(ended.backpressure_events_on(0), 0);
    assert_eq!(*components.signals.lock().unwrap(), []);
    assert!(components.most_buffers_live() <= CAPACITY as u32);
    assert_eq!(ended.live, 0);
}

/// An element dropped on arrival was never queued; one that made way was.
#[tokio::test(start_paused = true)]
async fn an_element_counts_as_queued_only_if_it_was() {
    for policy in [DropOldest, DropNewest] {
        let topology = source_to_sink(policy);
        let components = Arc::new(Components::new(&topology, 60).pausing(2, 5));

        let ended = run(topology, &components).await;

        let stream = &ended.stats.stream_stats[&StreamId::new(0)];
        assert!(stream.elements_dropped > 0, "{policy}");
        let turned_away = match policy {
            DropNewest => stream.elements_dropped,
            _ => 0,
        };
        assert_eq!(stream.elements_total, 60 - turned_away, "{policy}");
        assert_eq!(stream.peak_queue_depth, CAPACITY as u32, "{policy}");
    }
}

/// No policy does anything until a queue is full.
#[tokio::test(start_paused = true)]
async fn a_queue_that_never_fills_loses_nothing_under_any_policy() {
    for policy in BackpressurePolicy::ALL {
        let topology = source_to_sink(policy);
        let components = Arc::new(Components::new(&topology, 30));
        let ended = run(topology, &components).await;
        assert_eq!(ended.state, FlowState::Completed, "{policy}");
        assert_eq!(components.received_by(2), (0..30).collect::<Vec<_>>());
        assert_eq!(ended.stats.total_elements_dropped, 0, "{policy}");
        assert_eq!(ended.live, 0, "{policy}");
    }
}

/// `error`: falling a queue behind is itself the fault. The flow fails,
/// naming both ends of the queue, and its sink is not told that its stream
/// completed.
#[tokio::test(start_paused = true)]
async fn error_fails_the_flow_when_an_element_finds_its_queue_full() {
    let topology = source_to_sink(Error);
    let components = Arc::new(Components::new(&topology, 60).pausing(2, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Failed);
    assert_eq!(
        ended.reason,
        Some(CancellationReason::QueueOverflow {
            producer: ComponentId::new(1),
            consumer: ComponentId::new(2),
            capacity: CAPACITY,
        })
    );
    // A full queue is not an error. One element more is.
    let last_queued = 5 + CAPACITY as u32;
    assert_eq!(
        components.pulled.lock().unwrap().len() as u32 - 1,
        last_queued + 1
    );
    // What was queued by then is still delivered as the flow drains.
    assert_eq!(
        components.received_by(2),
        (0..=last_queued).collect::<Vec<_>>()
    );
    assert_eq!(*components.completed.lock().unwrap(), []);
    // The element refused failed the flow; it was not dropped under a policy.
    assert_eq!(ended.stats.total_elements_dropped, 0);
    assert_eq!(ended.live, 0, "the element refused was not released");
}

/// Under an error policy that carries on, a refused element is skipped like
/// any other that failed, and holds on to nothing.
#[tokio::test(start_paused = true)]
async fn an_element_refused_by_a_full_queue_can_be_skipped() {
    let topology = source_to_sink(Error);
    let components = Arc::new(Components::new(&topology, 60).pausing(2, 5));

    let ended = run_with(topology, &components, |config| {
        config.error_policy = ErrorPolicy::SkipElement;
    })
    .await;

    assert_eq!(ended.state, FlowState::Completed);
    let (first, _) = consecutive(&components.missed_by(2));
    assert_eq!(first, 6 + CAPACITY as u32);
    assert!(components.most_buffers_live() <= CAPACITY as u32);
    assert_eq!(ended.live, 0);
}

/// The policy belongs to the stream, not to its source. Here the full queue
/// is a processor's output, so it is the processor that runs on.
#[tokio::test(start_paused = true)]
async fn a_processor_runs_on_when_its_output_drops() {
    use ComponentRole::{Processor, Sink, Source};
    let topology = flow(
        &[Source, Processor, Sink],
        &[(1, 2, BlockProducer), (2, 3, DropOldest)],
    );
    let components = Arc::new(Components::new(&topology, 60).pausing(3, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Completed);
    let missed = components.missed_by(3);
    assert_eq!(consecutive(&missed).0, 6);
    assert_eq!(ended.dropped_on(0), 0);
    assert_eq!(ended.dropped_on(1), missed.len() as u64);
    assert_eq!(
        ended.stats.stream_stats[&StreamId::new(0)].peak_queue_depth,
        1
    );
    assert_eq!(ended.live, 0);
}

/// Dropping holds back nothing, but a blocking queue further down still does:
/// it stops the processor, whose own input then fills and drops.
#[tokio::test(start_paused = true)]
async fn an_input_drops_while_a_blocking_output_holds_its_consumer_back() {
    use ComponentRole::{Processor, Sink, Source};
    let topology = flow(
        &[Source, Processor, Sink],
        &[(1, 2, DropOldest), (2, 3, BlockProducer)],
    );
    let components = Arc::new(Components::new(&topology, 60).pausing(3, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Completed);
    let missed = components.missed_by(3);
    assert_eq!(
        consecutive(&missed).0,
        6 + CAPACITY as u32,
        "the blocking queue kept what it held"
    );
    assert_eq!(ended.dropped_on(0), missed.len() as u64);
    assert_eq!(ended.dropped_on(1), 0);
    assert_eq!(ended.backpressure_events_on(1), 1);
    assert_eq!(
        *components.signals.lock().unwrap(),
        [],
        "the source feeds a queue that never holds it back"
    );
    assert_eq!(ended.live, 0);
}

// ===========================================================================
// Several queues
// ===========================================================================

fn fan_out(first: BackpressurePolicy, second: BackpressurePolicy) -> FlowTopology {
    use ComponentRole::{Sink, Source};
    flow(&[Source, Sink, Sink], &[(1, 2, first), (1, 3, second)])
}

/// A branch that drops no longer sets the pace of the one that must not lose
/// anything. That is what a live view beside a store of record needs.
#[tokio::test(start_paused = true)]
async fn a_branch_that_drops_does_not_hold_back_the_others() {
    for policy in [DropOldest, DropNewest] {
        // On either side of the branch that keeps everything, because the
        // last stream to queue an element is given it and the rest a clone.
        for (keeps, drops, topology) in [
            (2, 3, fan_out(BlockProducer, policy)),
            (3, 2, fan_out(policy, BlockProducer)),
        ] {
            let components = Arc::new(Components::new(&topology, 60).pausing(drops, 5));

            let ended = run(topology, &components).await;

            assert_eq!(ended.state, FlowState::Completed, "{:?}", ended.reason);
            assert_eq!(components.received_by(keeps), (0..60).collect::<Vec<_>>());
            assert!(components.longest_gap_between_pulls() < 3 * MS);
            let missed = components.missed_by(drops);
            consecutive(&missed);
            assert_eq!(ended.dropped_on(drops - 2), missed.len() as u64);
            assert_eq!(ended.dropped_on(keeps - 2), 0);

            // A buffer is shared among the branches that will read it: both,
            // unless one turned the element away. One that made way had been
            // shared, and only its own branch let go of it.
            let shares = components.shares.lock().unwrap();
            assert!(shares.iter().all(|holders| *holders == 2));
            let unshared = if policy == DropNewest {
                missed.len()
            } else {
                0
            };
            assert_eq!(shares.len(), 60 - unshared, "{policy}");
            assert_eq!(ended.live, 0, "{policy}");
        }
    }
}

/// With more branches than two, some can take an element that another turns
/// away. The buffer has as many holders as there are takers: with one more, it
/// would never be freed.
#[tokio::test(start_paused = true)]
async fn an_element_is_shared_among_only_the_branches_that_take_it() {
    use ComponentRole::{Sink, Source};
    // Whichever position the branch that drops is in.
    for drops in [2, 3, 4] {
        let edges = [2, 3, 4].map(|sink| {
            let policy = if sink == drops {
                DropNewest
            } else {
                BlockProducer
            };
            (1, sink, policy)
        });
        let topology = flow(&[Source, Sink, Sink, Sink], &edges);
        let components = Arc::new(Components::new(&topology, 60).pausing(drops, 5));

        let ended = run(topology, &components).await;

        assert_eq!(ended.state, FlowState::Completed, "{:?}", ended.reason);
        let missed = components.missed_by(drops).len();
        assert!(missed > 0, "sink {drops} missed nothing");
        for keeps in [2, 3, 4].into_iter().filter(|sink| *sink != drops) {
            assert_eq!(components.received_by(keeps), (0..60).collect::<Vec<_>>());
        }
        let shares = components.shares.lock().unwrap();
        let among = |holders: u32| shares.iter().filter(|n| **n == holders).count();
        assert_eq!((among(3), among(2)), (60 - missed, missed), "sink {drops}");
        assert_eq!(ended.live, 0, "sink {drops}");
    }
}

/// Every branch still has a say: one that blocks stops the source for all.
#[tokio::test(start_paused = true)]
async fn a_blocking_branch_holds_the_source_back_whatever_the_others_do() {
    let topology = fan_out(BlockProducer, DropOldest);
    let components = Arc::new(Components::new(&topology, 60).pausing(2, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Completed);
    assert!(components.longest_gap_between_pulls() > PAUSE / 2);
    for sink in [2, 3] {
        assert_eq!(components.received_by(sink), (0..60).collect::<Vec<_>>());
    }
    assert_eq!(ended.stats.total_elements_dropped, 0);
    assert_eq!(ended.live, 0);
}

/// An element every branch turns away has no one left to release its buffer.
#[tokio::test(start_paused = true)]
async fn an_element_that_every_branch_turns_away_is_released() {
    let topology = fan_out(DropNewest, DropNewest);
    let components = Arc::new(Components::new(&topology, 60).pausing(2, 5).pausing(3, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Completed, "{:?}", ended.reason);
    let missed = components.missed_by(2);
    assert_eq!(components.missed_by(3), missed);
    assert!(!missed.is_empty());
    assert_eq!(ended.dropped_on(0), missed.len() as u64);
    assert_eq!(ended.dropped_on(1), missed.len() as u64);
    // One per branch: the element was lost twice.
    assert_eq!(ended.stats.total_elements_dropped, 2 * missed.len() as u64);
    assert!(components.most_buffers_live() <= CAPACITY as u32);
    assert_eq!(ended.live, 0);
}

/// An element that one branch refuses reaches none, so no branch has an
/// element that another failed the flow over.
#[tokio::test(start_paused = true)]
async fn an_element_one_branch_refuses_reaches_no_other() {
    let topology = fan_out(BlockProducer, Error);
    let components = Arc::new(Components::new(&topology, 60).pausing(3, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Failed);
    assert_eq!(
        ended.reason,
        Some(CancellationReason::QueueOverflow {
            producer: ComponentId::new(1),
            consumer: ComponentId::new(3),
            capacity: CAPACITY,
        })
    );
    let queued = (0..=5 + CAPACITY as u32).collect::<Vec<_>>();
    assert_eq!(components.received_by(2), queued);
    assert_eq!(components.received_by(3), queued);
    assert_eq!(ended.live, 0);
}

/// A router's elements are each their own buffer, and each stream deals with
/// the one that is its.
#[tokio::test(start_paused = true)]
async fn a_routed_element_is_dropped_by_its_own_stream_alone() {
    use ComponentRole::{Processor, Sink, Source};
    for policy in [DropOldest, DropNewest] {
        let topology = flow(
            &[Source, Processor, Sink, Sink],
            &[(1, 2, BlockProducer), (2, 3, BlockProducer), (2, 4, policy)],
        );
        let components = Arc::new(Components::new(&topology, 60).routing_to(2).pausing(4, 5));

        let ended = run(topology, &components).await;

        assert_eq!(ended.state, FlowState::Completed, "{:?}", ended.reason);
        assert_eq!(components.received_by(3), (0..60).collect::<Vec<_>>());
        let missed = components.missed_by(4);
        let first = if policy == DropOldest {
            6
        } else {
            6 + CAPACITY as u32
        };
        assert_eq!(consecutive(&missed).0, first, "{policy}");
        assert_eq!(ended.dropped_on(2), missed.len() as u64);
        assert_eq!(ended.dropped_on(1), 0);
        assert!(components.shares.lock().unwrap().is_empty());
        assert_eq!(ended.live, 0, "{policy}");
    }
}

/// As for a stage whose output goes everywhere: refused by one, sent to none.
#[tokio::test(start_paused = true)]
async fn a_routed_element_that_is_refused_releases_every_buffer_it_came_with() {
    use ComponentRole::{Processor, Sink, Source};
    let topology = flow(
        &[Source, Processor, Sink, Sink],
        &[(1, 2, BlockProducer), (2, 3, BlockProducer), (2, 4, Error)],
    );
    let components = Arc::new(Components::new(&topology, 60).routing_to(2).pausing(4, 5));

    let ended = run(topology, &components).await;

    assert_eq!(ended.state, FlowState::Failed);
    assert_eq!(components.received_by(3), components.received_by(4));
    assert_eq!(ended.live, 0);
}

// ===========================================================================
// A flow that is never idle
// ===========================================================================

/// The deadline of a flow used to be looked at only when no stage was ready
/// to run. A flow that keeps up is never in that position, and one whose
/// queues drop need not be even while its sink is paused.
#[tokio::test(start_paused = true)]
async fn a_flow_that_is_never_idle_still_has_a_deadline() {
    for (policy, pauses_at) in [(BlockProducer, None), (DropOldest, Some(0))] {
        let topology = source_to_sink(policy);
        let mut components = Components::new(&topology, 1_000);
        if let Some(element) = pauses_at {
            components = components.pausing(2, element);
        }
        let components = Arc::new(components);

        let ended = run_with(topology, &components, |config| {
            config.timeouts.flow_deadline = Some(50 * MS);
        })
        .await;

        assert_eq!(ended.state, FlowState::Failed, "{policy}");
        assert!(
            matches!(ended.reason, Some(CancellationReason::Timeout { .. })),
            "{policy}: {:?}",
            ended.reason
        );
        let produced = components.pulled.lock().unwrap().len();
        assert!((20..=51).contains(&produced), "{policy}: {produced}");
        assert_eq!(ended.live, 0, "{policy}");
    }
}
