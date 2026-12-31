//! How a flow that is told to stop is reported, while it stops and after.
//!
//! A flow whose source never finishes ends only by being stopped, and
//! stopping is where it delivers what it has in flight and its sinks flush.
//! That can fail, or never finish, and these tests hold the reactor to saying
//! so: in the state a live flow reports, in what shutdown counts, and in the
//! outcome that is kept.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{mpsc, Notify};

use torvyn_engine::mock::MockEngine;
use torvyn_engine::{
    ComponentInstance, ComponentInvoker, OutputElement, ProcessResult, StreamElement, WasmEngine,
};
use torvyn_reactor::cancellation::CancellationReason;
use torvyn_reactor::config::{FlowConfig, StreamConfig};
use torvyn_reactor::coordinator::ReactorCoordinator;
use torvyn_reactor::events::{ReactorCommand, ReactorEvent, ShutdownResult};
use torvyn_reactor::handle::ReactorHandle;
use torvyn_reactor::topology::{FlowTopology, StageDefinition, StreamConnection};
use torvyn_resources::{DefaultResourceManager, OwnerId};
use torvyn_types::{
    BackpressureSignal, BufferHandle, ComponentId, ComponentRole, ElementMeta, FlowId, FlowState,
    NoopEventSink, ProcessError, ResourceId,
};

/// Long enough for anything here that is going to happen to have happened.
const PATIENCE: Duration = Duration::from_secs(10);

/// What a sink does when it is told that its stream is over. A sink that has
/// none of these completes at once.
#[derive(Clone)]
enum Completion {
    Fail(&'static str),
    /// Waits to be released, then succeeds.
    WhenReleased(Arc<Notify>),
    Never,
}

/// Runs any number of flows of synthetic components. A source produces as
/// many elements as it is given, or without end; every sink accepts all it is
/// pushed; and each sink completes as it is told to.
#[derive(Default)]
struct Stage {
    /// Elements a source has left to produce. A source not listed is endless.
    remaining: HashMap<ComponentId, AtomicU64>,
    completions: HashMap<ComponentId, Completion>,
    pulls: AtomicU64,
    /// Sinks waiting inside `complete`.
    completing: AtomicUsize,
    teardowns: AtomicUsize,
}

impl Stage {
    fn finite(mut self, source: u64, elements: u64) -> Self {
        self.remaining
            .insert(ComponentId::new(source), AtomicU64::new(elements));
        self
    }

    fn completing(mut self, sink: u64, completion: Completion) -> Self {
        self.completions.insert(ComponentId::new(sink), completion);
        self
    }
}

/// Counts a call into a sink's `complete` for as long as it lasts, whether it
/// returns or is dropped.
struct Inside<'a>(&'a AtomicUsize);

impl<'a> Inside<'a> {
    fn of(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Inside<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl ComponentInvoker for Stage {
    async fn invoke_pull(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<Option<OutputElement>, ProcessError> {
        if let Some(remaining) = self.remaining.get(&component_id) {
            let took = remaining.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            });
            if took.is_err() {
                return Ok(None);
            }
        }
        let sequence = self.pulls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(OutputElement {
            meta: ElementMeta::new(sequence, 0, String::new()),
            payload: BufferHandle::new(ResourceId::new(sequence as u32, 0)),
        }))
    }

    async fn invoke_process(
        &self,
        _instance: &mut ComponentInstance,
        _component_id: ComponentId,
        element: StreamElement,
    ) -> Result<ProcessResult, ProcessError> {
        Ok(ProcessResult::Output(OutputElement {
            meta: element.meta,
            payload: element.payload,
        }))
    }

    async fn invoke_push(
        &self,
        _instance: &mut ComponentInstance,
        _component_id: ComponentId,
        _element: StreamElement,
    ) -> Result<BackpressureSignal, ProcessError> {
        Ok(BackpressureSignal::Ready)
    }

    async fn invoke_complete(
        &self,
        _instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<(), ProcessError> {
        let _inside = Inside::of(&self.completing);
        match self.completions.get(&component_id) {
            None => Ok(()),
            Some(Completion::Fail(why)) => Err(ProcessError::Internal((*why).to_owned())),
            Some(Completion::WhenReleased(release)) => {
                release.notified().await;
                Ok(())
            }
            Some(Completion::Never) => std::future::pending().await,
        }
    }

    fn share_payload(
        &self,
        _producer: &ComponentInstance,
        _payload: BufferHandle,
        _consumers: NonZeroU32,
    ) -> Result<(), ProcessError> {
        Ok(())
    }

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
        self.teardowns.fetch_add(1, Ordering::SeqCst);
    }
}

/// A reactor running `stage`'s flows.
struct Reactor {
    stage: Arc<Stage>,
    resources: Arc<DefaultResourceManager>,
    handle: ReactorHandle,
}

impl Reactor {
    fn running(stage: Stage) -> Self {
        let stage = Arc::new(stage);
        let resources = Arc::new(DefaultResourceManager::new_for_testing());
        let (cmd_tx, cmd_rx) = mpsc::channel::<ReactorCommand>(64);
        let (event_tx, _) = mpsc::channel::<ReactorEvent>(64);
        let coordinator = ReactorCoordinator::new(
            cmd_rx,
            event_tx,
            Arc::clone(&stage),
            Arc::new(NoopEventSink),
            Arc::clone(&resources),
        );
        tokio::spawn(coordinator.run());
        Self {
            stage,
            resources,
            handle: ReactorHandle::new(cmd_tx),
        }
    }

    /// Start a flow of `source` feeding each of `sinks`. No call into a
    /// component times out before a test would.
    async fn flow(&self, source: u64, sinks: &[u64]) -> FlowId {
        let stage = |id: u64, role| StageDefinition {
            component_id: ComponentId::new(id),
            role,
            fuel_budget: None,
            config: String::new(),
        };
        let topology = FlowTopology {
            stages: std::iter::once(stage(source, ComponentRole::Source))
                .chain(sinks.iter().map(|&sink| stage(sink, ComponentRole::Sink)))
                .collect(),
            connections: (1..=sinks.len())
                .map(|to_stage| StreamConnection {
                    from_stage: 0,
                    to_stage,
                    config: StreamConfig::default(),
                })
                .collect(),
        };

        let engine = MockEngine::new();
        let mut instances = Vec::new();
        for stage in &topology.stages {
            let compiled = engine.compile_component(b"test").expect("compile");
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
                    .expect("instantiate"),
            );
        }

        let mut config = FlowConfig::default_with_topology(topology);
        config.timeouts.component_invocation_timeout = Duration::from_secs(3600);
        self.handle
            .spawn_flow(config, instances)
            .await
            .expect("spawn")
    }

    async fn state(&self, flow: FlowId) -> Option<FlowState> {
        self.handle.flow_state(flow).await.ok()
    }

    /// The flow's state once it is `wanted`, which it must come to be.
    async fn await_state(&self, flow: FlowId, wanted: FlowState) {
        let deadline = Instant::now() + PATIENCE;
        while self.state(flow).await != Some(wanted) {
            assert!(
                Instant::now() < deadline,
                "the flow never came to be {wanted}; it is {:?}",
                self.state(flow).await
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// Wait until the flow is over and its outcome is on record.
    async fn await_end(&self, flow: FlowId) {
        let deadline = Instant::now() + PATIENCE;
        while self.state(flow).await.is_some() {
            assert!(Instant::now() < deadline, "the flow never ended");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
}

// ---------------------------------------------------------------------------
// The state of a live flow
// ---------------------------------------------------------------------------

/// A live flow reports the state it is in. It used to report `Instantiated`
/// from the moment it was spawned until it was gone, because the state its
/// handle held was set once and never written again.
#[tokio::test]
async fn a_live_flow_reports_running_then_draining() {
    let release = Arc::new(Notify::new());
    let reactor =
        Reactor::running(Stage::default().completing(2, Completion::WhenReleased(release.clone())));
    let flow = reactor.flow(1, &[2]).await;

    reactor.await_state(flow, FlowState::Running).await;
    assert_eq!(
        reactor.handle.list_flows().await,
        vec![(flow, FlowState::Running)]
    );
    let running = reactor.handle.flow_outcome(flow).await.expect("outcome");
    assert_eq!(running.state, FlowState::Running);
    assert_eq!(running.reason, None);
    assert_eq!(running.duration, None);

    // Told to stop, it drains, and goes on draining while its sink flushes.
    reactor
        .handle
        .cancel_flow(flow, CancellationReason::OperatorRequest)
        .await
        .expect("cancel");
    reactor.await_state(flow, FlowState::Draining).await;
    let draining = reactor.handle.flow_outcome(flow).await.expect("outcome");
    assert_eq!(draining.state, FlowState::Draining);
    assert_eq!(draining.reason, Some(CancellationReason::OperatorRequest));
    assert_eq!(draining.duration, None);

    // `notify_one` leaves a permit if the sink has not begun waiting yet.
    release.notify_one();
    reactor.await_end(flow).await;
    let ended = reactor.handle.flow_outcome(flow).await.expect("outcome");
    assert_eq!(ended.state, FlowState::Cancelled);
}

/// A flow is seen to be over only together with how it went: whatever a
/// caller is told while polling, a terminal state comes with the flow's
/// duration. `torvyn run` reports both, and stops asking at the first
/// terminal state it sees.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_terminal_state_always_comes_with_the_flows_duration() {
    const FLOWS: u64 = 200;
    let stage = (0..FLOWS).fold(Stage::default(), |stage, i| stage.finite(2 * i + 1, i % 7));
    let reactor = Reactor::running(stage);

    for i in 0..FLOWS {
        let flow = reactor.flow(2 * i + 1, &[2 * i + 2]).await;
        let deadline = Instant::now() + PATIENCE;
        loop {
            let outcome = reactor.handle.flow_outcome(flow).await.expect("outcome");
            if outcome.state.is_terminal() {
                assert_eq!(outcome.state, FlowState::Completed);
                assert!(outcome.duration.is_some(), "flow {i}: {outcome:?}");
                break;
            }
            assert!(Instant::now() < deadline, "flow {i} never ended");
            tokio::task::yield_now().await;
        }
    }
}

// ---------------------------------------------------------------------------
// What shutdown reports
// ---------------------------------------------------------------------------

/// Shutdown says how each flow it ended came to end. It used to count every
/// one of them as nothing at all: `completed` and `cancelled` were always
/// zero, and there was no count of the failed.
#[tokio::test]
async fn shutdown_counts_each_flow_by_how_it_ended() {
    let release = Arc::new(Notify::new());
    let reactor = Reactor::running(
        Stage::default()
            // 1 → 2: ends before the shutdown, on its own.
            .finite(1, 3)
            // 3 → 4: its source has finished, and its sink is still flushing.
            .finite(3, 3)
            .completing(4, Completion::WhenReleased(release.clone()))
            // 5 → 6 and 7 → 8: endless, and stop when they are told to.
            // 9 → 10: endless, and its sink cannot flush.
            .completing(10, Completion::Fail("disk full"))
            // 11 → 12: endless, and its sink never finishes flushing.
            .completing(12, Completion::Never),
    );

    let over = reactor.flow(1, &[2]).await;
    reactor.await_end(over).await;
    let finishing = reactor.flow(3, &[4]).await;
    reactor.await_state(finishing, FlowState::Draining).await;
    let stopping = [reactor.flow(5, &[6]).await, reactor.flow(7, &[8]).await];
    let failing = reactor.flow(9, &[10]).await;
    let stuck = reactor.flow(11, &[12]).await;
    for flow in stopping.into_iter().chain([failing, stuck]) {
        reactor.await_state(flow, FlowState::Running).await;
    }

    // Released once the shutdown is under way, so that the shutdown sees the
    // flow end.
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_one();
    });
    let result = reactor.handle.shutdown(Duration::from_millis(400)).await;

    assert_eq!(
        result,
        ShutdownResult {
            completed: 1,
            cancelled: 2,
            failed: 1,
            timed_out: 1,
        }
    );
    assert_eq!(
        result.to_string(),
        "ShutdownResult(completed=1, cancelled=2, failed=1, timed_out=1)"
    );

    // And it answers for each of them afterwards.
    for (flow, state) in [
        (over, FlowState::Completed),
        (finishing, FlowState::Completed),
        (stopping[0], FlowState::Cancelled),
        (stopping[1], FlowState::Cancelled),
        (failing, FlowState::Failed),
        (stuck, FlowState::Failed),
    ] {
        let outcome = reactor.handle.flow_outcome(flow).await.expect("outcome");
        assert_eq!(outcome.state, state, "flow {flow}: {outcome}");
    }
    let failure = reactor.handle.flow_outcome(failing).await.expect("outcome");
    assert_eq!(failure.failing_component(), Some(ComponentId::new(10)));
    assert!(
        failure.to_string().contains("disk full"),
        "the sink's own error must reach the outcome: {failure}"
    );

    // Everything has been accounted for once.
    assert_eq!(
        reactor.handle.shutdown(PATIENCE).await,
        ShutdownResult::default()
    );
}

/// A flow that had ended when the shutdown began did not end in it, even if
/// nobody had asked after it since, and so the reactor had yet to notice.
#[tokio::test]
async fn a_flow_that_ended_before_the_shutdown_is_not_counted() {
    let reactor = Reactor::running(Stage::default().finite(1, 3));
    let flow = reactor.flow(1, &[2]).await;

    // Asking the reactor would have it notice, so watch the components.
    let deadline = Instant::now() + PATIENCE;
    while reactor.stage.teardowns.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline, "the flow never ended");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;

    assert_eq!(
        reactor.handle.shutdown(PATIENCE).await,
        ShutdownResult::default()
    );
    let outcome = reactor.handle.flow_outcome(flow).await.expect("outcome");
    assert_eq!(outcome.state, FlowState::Completed);
}

/// A flow that will not stop is aborted: its task is gone, what it held is
/// reclaimed, and it is recorded as failed, with the reason. It used to be
/// counted, and left running.
#[tokio::test]
async fn a_flow_that_does_not_stop_in_time_is_aborted_and_fails() {
    let timeout = Duration::from_millis(100);
    let reactor = Reactor::running(Stage::default().completing(2, Completion::Never));

    // A buffer the flow's source still holds when the flow is cut short.
    let source = ComponentId::new(1);
    let owner = FlowId::new(source.as_u64());
    reactor.resources.register_flow(owner);
    reactor.resources.register_component(source, None);
    reactor
        .resources
        .allocate(OwnerId::Component(source), 256, owner)
        .expect("allocate");

    let flow = reactor.flow(1, &[2]).await;
    reactor.await_state(flow, FlowState::Running).await;

    let began = Instant::now();
    let result = reactor.handle.shutdown(timeout).await;
    let took = began.elapsed();

    assert_eq!(result.timed_out, 1, "{result}");
    assert!(
        took >= timeout && took < PATIENCE / 2,
        "shutdown allowed {timeout:?} and took {took:?}"
    );
    assert_eq!(
        reactor.stage.completing.load(Ordering::SeqCst),
        0,
        "the flow's task is still inside its sink's `complete`"
    );
    assert_eq!(reactor.resources.live_resource_count(), 0);

    let outcome = reactor.handle.flow_outcome(flow).await.expect("outcome");
    assert!(outcome.failed(), "{outcome}");
    assert_eq!(
        outcome.reason,
        Some(CancellationReason::ShutdownTimeout { timeout })
    );
    assert_eq!(outcome.duration, None);
}

/// When one sink cannot flush and the next never returns, the first is why
/// the flow failed, and having to abort the flow does not hide that.
#[tokio::test]
async fn aborting_a_flow_that_is_already_failing_keeps_why_it_failed() {
    let reactor = Reactor::running(
        Stage::default()
            .completing(2, Completion::Fail("disk full"))
            .completing(3, Completion::Never),
    );
    let flow = reactor.flow(1, &[2, 3]).await;
    reactor.await_state(flow, FlowState::Running).await;

    let result = reactor.handle.shutdown(Duration::from_millis(100)).await;

    assert_eq!(result.timed_out, 1, "{result}");
    let outcome = reactor.handle.flow_outcome(flow).await.expect("outcome");
    assert!(outcome.failed(), "{outcome}");
    assert_eq!(outcome.failing_component(), Some(ComponentId::new(2)));
    assert!(outcome.to_string().contains("disk full"), "{outcome}");
}

/// Flows drain at the same time, against one deadline: a second stuck flow
/// does not get its own timeout after the first has used up its.
#[tokio::test]
async fn every_flow_shares_the_shutdown_timeout() {
    const FLOWS: u64 = 8;
    let timeout = Duration::from_millis(200);
    let stage = (0..FLOWS).fold(Stage::default(), |stage, i| {
        stage.completing(2 * i + 2, Completion::Never)
    });
    let reactor = Reactor::running(stage);
    for i in 0..FLOWS {
        let flow = reactor.flow(2 * i + 1, &[2 * i + 2]).await;
        reactor.await_state(flow, FlowState::Running).await;
    }

    let began = Instant::now();
    let result = reactor.handle.shutdown(timeout).await;
    let took = began.elapsed();

    assert_eq!(result.timed_out, FLOWS as usize);
    assert!(
        took < timeout * 4,
        "{FLOWS} stuck flows share {timeout:?}, yet shutdown took {took:?}"
    );
}

/// The reactor keeps a bounded number of outcomes while it runs, and all of
/// those it creates as it shuts down: whoever shut it down is about to ask.
#[tokio::test]
async fn shutdown_keeps_the_outcome_of_every_flow_it_ended() {
    // More than the coordinator retains while it is running.
    const FLOWS: u64 = 80;
    let reactor = Reactor::running(Stage::default());
    let mut flows = Vec::new();
    for i in 0..FLOWS {
        flows.push(reactor.flow(2 * i + 1, &[2 * i + 2]).await);
    }

    let result = reactor.handle.shutdown(PATIENCE).await;

    assert_eq!(result.cancelled, FLOWS as usize, "{result}");
    for flow in flows {
        let outcome = reactor.handle.flow_outcome(flow).await;
        assert_eq!(
            outcome.map(|outcome| outcome.state),
            Some(FlowState::Cancelled),
            "flow {flow}"
        );
    }
}
