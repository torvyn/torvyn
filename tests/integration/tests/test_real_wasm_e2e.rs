//! Real-Wasm end-to-end integration test.
//!
//! Builds a Source → Processor → Sink topology backed by three
//! Component Model components compiled by `cargo component build`
//! (see [`build.rs`](../../build.rs)) and drives it through the real
//! [`WasmtimeEngine`], [`WasmtimeInvoker`], and reactor coordinator.
//! No `MockEngine` anywhere in this file.
//!
//! When this test passes, the project's "polyglot streaming runtime"
//! claim is operationally demonstrated:
//! 1. Real Wasm components are loaded from `file://` URIs.
//! 2. `instantiate_pipeline` walks topology order and runs
//!    `lifecycle.init` on each component.
//! 3. The reactor drives `pull → process → push` through real Wasm
//!    code.
//! 4. The `DefaultResourceManager` records **exactly** four measured
//!    copies per element on the Source → Processor → Sink hot path —
//!    the headline invariant of the ownership-aware design.

#![cfg(feature = "wasm-e2e")]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use torvyn_engine::{
    ComponentInvoker, ComponentLimits, WasiConfiguration, WasmEngine, WasmtimeEngine,
    WasmtimeEngineConfig, WasmtimeInvoker,
};
use torvyn_integration_tests::real_wasm::{
    await_flow_outcome, await_flow_terminal, echo_sink_wasm, echo_source_wasm, file_uri,
    identity_processor_wasm, net_probe_wasm, spawn_real_coordinator, wait_for_sink_count,
    wait_for_zero_live_buffers, Ending, EverySinkRecordingInvoker, RecordingInvoker,
    SINK_COMPONENT_ID,
};
use torvyn_pipeline::{
    instantiate_pipeline, NodeConfig, PipelineTopology, PipelineTopologyBuilder,
};
use torvyn_types::{BackpressureSignal, ComponentId, ComponentRole, FlowState};

fn build_pipeline_topology(name: &'static str, source_init: Option<String>) -> PipelineTopology {
    let mut source_cfg = NodeConfig::default();
    if let Some(s) = source_init {
        source_cfg.init_config = Some(s);
    }
    PipelineTopologyBuilder::new(name)
        .add_node(
            "source",
            ComponentRole::Source,
            &file_uri(echo_source_wasm()),
            source_cfg,
        )
        .add_node(
            "processor",
            ComponentRole::Processor,
            &file_uri(identity_processor_wasm()),
            NodeConfig::default(),
        )
        .add_node(
            "sink",
            ComponentRole::Sink,
            &file_uri(echo_sink_wasm()),
            NodeConfig::default(),
        )
        .add_edge("source", "output", "processor", "input")
        .add_edge("processor", "output", "sink", "input")
        .build()
        .expect("three-stage real-Wasm topology must build")
}

// ===========================================================================
// Tests
// ===========================================================================

/// **Test A** — Source → Processor → Sink with 100 elements. Asserts
/// that the flow reaches `Completed`, the sink receives exactly 100
/// elements, and the per-element sequence numbers it observes are
/// strictly monotonic.
#[tokio::test]
async fn test_real_source_to_sink_one_hundred_elements_completes() {
    const ELEMENT_COUNT: u64 = 100;

    let pushed = Arc::new(Mutex::new(Vec::<u64>::new()));
    let invoker: Arc<RecordingInvoker> = Arc::new(RecordingInvoker::new(
        SINK_COMPONENT_ID,
        Arc::clone(&pushed),
    ));

    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default())
        .expect("WasmtimeEngine must initialise");

    let topology = build_pipeline_topology(
        "e2e-source-processor-sink-100",
        Some(format!("{{\"count\":{ELEMENT_COUNT}}}")),
    );

    let (reactor, _coordinator_join) =
        spawn_real_coordinator(Arc::clone(&invoker), engine.resource_manager());

    let handle = instantiate_pipeline(&topology, &engine, &invoker, &reactor)
        .await
        .expect("instantiate_pipeline must succeed for the three-stage real-Wasm topology");

    let final_state =
        await_flow_terminal(&reactor, handle.flow_id(), Duration::from_secs(30)).await;
    assert_eq!(
        final_state,
        FlowState::Completed,
        "expected the flow to reach Completed; got {final_state:?}"
    );

    wait_for_sink_count(&pushed, ELEMENT_COUNT, Duration::from_secs(5)).await;

    let received = pushed.lock().expect("pushed_sequences mutex");
    assert_eq!(
        received.len() as u64,
        ELEMENT_COUNT,
        "sink received {} elements, expected {}",
        received.len(),
        ELEMENT_COUNT,
    );
    // The reactor's `FlowDriver` reassigns the `sequence` field at every
    // emit site (source pull, processor process). In a 3-stage Source →
    // Processor → Sink pipeline every element bumps the shared
    // `next_global_sequence` counter twice — once when the source's
    // output is enqueued onto stream 0 and once when the processor's
    // output is enqueued onto stream 1 — so the sink observes the odd
    // half of the counter: 1, 3, 5, ..., 2N-1. Assert strict
    // monotonicity (no gaps within the odd subsequence) rather than
    // hard-coding the spacing, which is a flow-driver implementation
    // detail.
    for window in received.windows(2) {
        assert!(
            window[0] < window[1],
            "sink-side sequences must be strictly monotonic; saw {:?} → {:?}",
            window[0],
            window[1],
        );
    }
}

/// **Regression** — a long-running pipeline must keep processing after a
/// component's *cumulative* fuel consumption exceeds `default_fuel`.
///
/// `default_fuel` is documented as a budget **per invocation**, but Wasmtime
/// never replenishes fuel on its own (its async yield interval yields without
/// adding fuel). Before the invoker refuelled each guest call, the initial
/// allocation therefore acted as a per-*lifetime* cap: this very pipeline
/// delivered only ~1,600 of its elements and then died with `Trap::OutOfFuel`,
/// silently dropping the rest. The element count here is deliberately an order
/// of magnitude past that cliff, so a regression fails loudly.
#[tokio::test]
async fn test_long_running_pipeline_survives_cumulative_fuel_use() {
    const ELEMENT_COUNT: u64 = 20_000;

    let pushed = Arc::new(Mutex::new(Vec::<u64>::new()));
    let invoker: Arc<RecordingInvoker> = Arc::new(RecordingInvoker::new(
        SINK_COMPONENT_ID,
        Arc::clone(&pushed),
    ));

    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default())
        .expect("WasmtimeEngine must initialise");

    let topology = build_pipeline_topology(
        "e2e-long-running-fuel",
        Some(format!("{{\"count\":{ELEMENT_COUNT}}}")),
    );

    let (reactor, _coordinator_join) =
        spawn_real_coordinator(Arc::clone(&invoker), engine.resource_manager());

    let handle = instantiate_pipeline(&topology, &engine, &invoker, &reactor)
        .await
        .expect("instantiate_pipeline must succeed");

    let final_state =
        await_flow_terminal(&reactor, handle.flow_id(), Duration::from_secs(120)).await;
    assert_eq!(
        final_state,
        FlowState::Completed,
        "the long-running flow must drain cleanly; got {final_state:?}",
    );

    // The real regression signal: every element reaches the sink. Fuel
    // exhaustion manifests as a partial delivery, not an error here.
    wait_for_sink_count(&pushed, ELEMENT_COUNT, Duration::from_secs(30)).await;
    let delivered = pushed.lock().expect("pushed mutex").len() as u64;
    assert_eq!(
        delivered, ELEMENT_COUNT,
        "sink received {delivered} of {ELEMENT_COUNT} elements; a shortfall means \
         components ran out of fuel mid-flow",
    );
}

/// **Test B** — The headline invariant: with a real Source → Processor
/// → Sink flow, the `CopyLedger` must record **exactly four** measured
/// copy events per element, all attributed to the flow's single
/// reactor-assigned `FlowId` (the reactor stamps it onto every component's
/// store before the driver runs). The per-reason breakdown pins the model:
///   - 2 `ComponentToHost` writes per element (source output, processor output)
///   - 2 `HostToComponent` reads  per element (processor input, sink input)
/// Total = 4N ops, 4 × 8 × N = 32N payload bytes.
#[tokio::test]
async fn test_real_pipeline_records_exactly_four_copies_per_element() {
    const ELEMENT_COUNT: u64 = 10;
    const SEQ_BYTES: u64 = 8;

    let pushed = Arc::new(Mutex::new(Vec::<u64>::new()));
    let invoker: Arc<RecordingInvoker> = Arc::new(RecordingInvoker::new(
        SINK_COMPONENT_ID,
        Arc::clone(&pushed),
    ));

    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default())
        .expect("WasmtimeEngine must initialise");
    let manager = engine.resource_manager();

    let topology = build_pipeline_topology(
        "e2e-copy-accounting",
        Some(format!("{{\"count\":{ELEMENT_COUNT}}}")),
    );

    let (reactor, _coordinator_join) =
        spawn_real_coordinator(Arc::clone(&invoker), engine.resource_manager());

    let handle = instantiate_pipeline(&topology, &engine, &invoker, &reactor)
        .await
        .expect("instantiate_pipeline must succeed");

    let final_state =
        await_flow_terminal(&reactor, handle.flow_id(), Duration::from_secs(15)).await;
    assert_eq!(final_state, FlowState::Completed);

    wait_for_sink_count(&pushed, ELEMENT_COUNT, Duration::from_secs(5)).await;

    // Every copy is attributed to the flow's single reactor-assigned id (the
    // reactor stamps it onto each component's store before the driver runs),
    // so the whole pipeline's copy accounting lives under one ledger entry.
    let stats = manager.flow_copy_stats(handle.flow_id());

    assert_eq!(
        stats.total_copy_ops,
        4 * ELEMENT_COUNT,
        "pipeline must record exactly 4 copies per element (= {}); got {}",
        4 * ELEMENT_COUNT,
        stats.total_copy_ops,
    );
    assert_eq!(
        stats.total_payload_bytes,
        4 * SEQ_BYTES * ELEMENT_COUNT,
        "pipeline byte total expected {} (= 4 × {SEQ_BYTES} × {}); got {}",
        4 * SEQ_BYTES * ELEMENT_COUNT,
        ELEMENT_COUNT,
        stats.total_payload_bytes,
    );

    // CopyReason index 0 = HostToComponent, 1 = ComponentToHost. The four
    // copies per element are two reads (processor input, sink input) and two
    // writes (source output, processor output). Together with the total above,
    // this also pins CrossComponent and PoolReturn copies to zero.
    assert_eq!(
        stats.copies_by_reason[0],
        2 * ELEMENT_COUNT,
        "expected {} HostToComponent reads (processor + sink input); got {}",
        2 * ELEMENT_COUNT,
        stats.copies_by_reason[0],
    );
    assert_eq!(
        stats.copies_by_reason[1],
        2 * ELEMENT_COUNT,
        "expected {} ComponentToHost writes (source + processor output); got {}",
        2 * ELEMENT_COUNT,
        stats.copies_by_reason[1],
    );
}

/// **Test C** — Source returns `None` on the first `pull`; the flow
/// must still reach `Completed` cleanly, the sink must receive zero
/// elements, and the copy ledger must record zero copy events.
#[tokio::test]
async fn test_real_pipeline_handles_source_completion_gracefully() {
    let pushed = Arc::new(Mutex::new(Vec::<u64>::new()));
    let invoker: Arc<RecordingInvoker> = Arc::new(RecordingInvoker::new(
        SINK_COMPONENT_ID,
        Arc::clone(&pushed),
    ));

    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default())
        .expect("WasmtimeEngine must initialise");
    let manager = engine.resource_manager();

    let topology =
        build_pipeline_topology("e2e-source-exhausted", Some("{\"count\":0}".to_owned()));

    let (reactor, _coordinator_join) =
        spawn_real_coordinator(Arc::clone(&invoker), engine.resource_manager());

    let handle = instantiate_pipeline(&topology, &engine, &invoker, &reactor)
        .await
        .expect("instantiate_pipeline must succeed even for an empty source");

    let final_state =
        await_flow_terminal(&reactor, handle.flow_id(), Duration::from_secs(15)).await;
    assert_eq!(
        final_state,
        FlowState::Completed,
        "an empty source must drain to Completed, got {final_state:?}",
    );

    assert!(
        pushed.lock().expect("pushed mutex").is_empty(),
        "sink must not receive any element when the source returns None immediately",
    );

    let stats = manager.flow_copy_stats(handle.flow_id());
    assert_eq!(
        stats.total_copy_ops, 0,
        "the flow must record zero copy events when no elements are produced; got {}",
        stats.total_copy_ops,
    );
}

// ===========================================================================
// Host-driven end-to-end: start a real pipeline through `TorvynHost`
// ===========================================================================

/// Build the canonical source → processor → sink `FlowDef` used by the
/// host-driven end-to-end tests, with the source configured to emit
/// `element_count` elements and the sink to expect them — so a flow that
/// completes has also had its sink completed, once, after the last one.
fn host_e2e_flow(element_count: u64) -> torvyn_config::FlowDef {
    use std::collections::BTreeMap;
    use torvyn_config::{EdgeDef, EdgeEndpoint, FlowDef, NodeDef};

    fn node(component: String, interface: &str, init: Option<String>) -> NodeDef {
        NodeDef {
            component,
            interface: interface.to_owned(),
            config: init,
            ..NodeDef::default()
        }
    }
    fn edge(from_node: &str, to_node: &str) -> EdgeDef {
        EdgeDef {
            from: EdgeEndpoint {
                node: from_node.to_owned(),
                port: "output".to_owned(),
            },
            to: EdgeEndpoint {
                node: to_node.to_owned(),
                port: "input".to_owned(),
            },
            queue_depth: None,
            backpressure: None,
        }
    }

    let mut nodes = BTreeMap::new();
    nodes.insert(
        "source".to_owned(),
        node(
            file_uri(echo_source_wasm()),
            "torvyn:streaming/source",
            Some(format!("{{\"count\":{element_count}}}")),
        ),
    );
    nodes.insert(
        "processor".to_owned(),
        node(
            file_uri(identity_processor_wasm()),
            "torvyn:streaming/processor",
            None,
        ),
    );
    nodes.insert(
        "sink".to_owned(),
        node(
            file_uri(echo_sink_wasm()),
            "torvyn:streaming/sink",
            Some(format!("{{\"expect\":{element_count}}}")),
        ),
    );

    FlowDef {
        nodes,
        edges: vec![edge("source", "processor"), edge("processor", "sink")],
        ..FlowDef::default()
    }
}

/// The host runtime starts a real source → processor → sink pipeline from a
/// flow definition — the same path `torvyn run` uses — and drives it to
/// completion. Unlike the tests above (which call `instantiate_pipeline`
/// directly), this exercises `TorvynHost::start_flow`, which resolves the flow
/// definition, builds the topology, and instantiates it through the reactor.
#[tokio::test]
async fn test_host_start_flow_runs_real_pipeline_to_completion() {
    use torvyn_host::HostBuilder;

    const ELEMENT_COUNT: u64 = 50;

    let mut host = HostBuilder::new()
        .with_flow_definition("e2e", host_e2e_flow(ELEMENT_COUNT))
        .build()
        .await
        .expect("host must build");

    let flow_id = host.start_flow("e2e").await.expect("flow must start");

    // Poll the host until the flow reaches a terminal state.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let final_state = loop {
        let state = host
            .flow_state(flow_id)
            .await
            .expect("the started flow must be known to the host");
        if state.is_terminal() {
            break state;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "flow did not reach a terminal state within 30s (last: {state:?})",
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    assert_eq!(
        final_state,
        FlowState::Completed,
        "the host-driven pipeline must complete cleanly",
    );

    // Observability: the run must have recorded metrics for this flow through
    // the collector the host wires into the reactor as its event sink. Before
    // this wiring the host installed a `NoopEventSink` and recorded nothing.
    // Metrics are retained post-terminal, so the snapshot is available after
    // completion.
    let snapshot = host
        .observability()
        .snapshot(flow_id)
        .expect("a completed flow must have recorded metrics");

    // `on_flow_start` registered all three stages (source, processor, sink).
    assert_eq!(
        snapshot.components.len(),
        3,
        "all three pipeline stages must be registered for observation",
    );
    // Every stage was actually invoked and observed.
    assert!(
        snapshot.components.iter().all(|c| c.invocations > 0),
        "every stage must record at least one invocation: {:?}",
        snapshot
            .components
            .iter()
            .map(|c| c.invocations)
            .collect::<Vec<_>>(),
    );
    // Each element is counted once, where it entered at the source, and once
    // where the sink consumed it. Counting invocations instead reported
    // 3 * ELEMENT_COUNT + 1 — one per stage per element, plus the source's
    // final empty pull.
    assert_eq!(
        snapshot.elements_total, ELEMENT_COUNT,
        "every element must be counted exactly once",
    );
    assert_eq!(
        snapshot.elements_delivered, ELEMENT_COUNT,
        "every element must be delivered to the sink exactly once",
    );
    assert_eq!(
        snapshot.errors_total, 0,
        "a clean run must record no invocation errors",
    );
    // Data-copy accounting reaches the collector too: the host wires it as the
    // resource manager's copy sink, and the reactor stamps the real flow id
    // onto every store, so all copies land under this flow — exactly four per
    // element (2 reads + 2 writes). A zero here would mean copies never reached
    // the collector; an undercount would mean they were misattributed.
    assert_eq!(
        snapshot.copies_total,
        4 * ELEMENT_COUNT,
        "the collector must record 4 copies per element (= {}); got {}",
        4 * ELEMENT_COUNT,
        snapshot.copies_total,
    );

    let _ = host.shutdown().await;
}

/// `TorvynHost::run` — the loop behind `torvyn run` — must return on its own
/// when a finite pipeline completes, without any external signal. Before flow
/// completion was detected, `run()` blocked on the shutdown signal and hung
/// forever on a finite pipeline. The wrapping timeout is the assertion: if
/// `run()` fails to detect completion, it never returns and the timeout fires.
#[tokio::test]
async fn test_host_run_returns_on_finite_pipeline_completion() {
    use torvyn_host::{HostBuilder, HostStatus};

    const ELEMENT_COUNT: u64 = 30;

    let mut host = HostBuilder::new()
        .with_flow_definition("e2e", host_e2e_flow(ELEMENT_COUNT))
        .build()
        .await
        .expect("host must build");

    // run() starts the flow, waits for it to reach a terminal state, shuts
    // down, and returns — all without a signal.
    tokio::time::timeout(Duration::from_secs(30), host.run())
        .await
        .expect("run() must return once the finite pipeline completes")
        .expect("run() must complete without error");

    assert_eq!(
        host.status(),
        HostStatus::Stopped,
        "run() must leave the host stopped after completion",
    );

    // Confirm run() returned because the pipeline genuinely completed (not a
    // spurious early exit): its recorded metrics show elements were processed.
    let flows = host.list_flows().await;
    assert_eq!(flows.len(), 1, "exactly one flow should have been started");
    let snapshot = host
        .observability()
        .snapshot(flows[0].flow_id)
        .expect("the completed flow must have recorded metrics");
    assert_eq!(
        snapshot.elements_total, ELEMENT_COUNT,
        "run() returned but the pipeline did not process every element",
    );
    assert_eq!(
        snapshot.errors_total, 0,
        "a clean run must record no invocation errors",
    );
}

/// Exercises the exact sequence `torvyn run` uses after the CLI fix: start only
/// the selected flow, wait for it via `wait_for_all_flows`, then read its
/// recorded metrics for the run summary. Verifies the flow runs exactly once
/// (no double-start) and that the snapshot yields the real numbers the CLI
/// reports — elements processed, zero errors, and the stage/edge counts.
#[tokio::test]
async fn test_host_run_single_flow_pattern_reports_real_metrics() {
    use torvyn_host::HostBuilder;

    const ELEMENT_COUNT: u64 = 40;

    let mut host = HostBuilder::new()
        .with_flow_definition("e2e", host_e2e_flow(ELEMENT_COUNT))
        .build()
        .await
        .expect("host must build");

    // Start ONLY the selected flow (no `run()`, which would start every
    // configured flow and double-start this one).
    let flow_id = host.start_flow("e2e").await.expect("flow must start");

    // Wait for just this flow to finish.
    tokio::time::timeout(Duration::from_secs(30), host.wait_for_all_flows())
        .await
        .expect("the finite flow must reach a terminal state");

    // Exactly one flow ran — the selected one — with no accidental second start.
    let flows = host.list_flows().await;
    assert_eq!(
        flows.len(),
        1,
        "the selected flow must run exactly once, not be double-started",
    );

    let _ = host.shutdown().await;

    // The run summary the CLI builds is sourced entirely from this snapshot.
    let snapshot = host
        .observability()
        .snapshot(flow_id)
        .expect("a completed flow must have recorded metrics");
    assert_eq!(
        snapshot.elements_total, ELEMENT_COUNT,
        "the run summary reports the elements the source produced",
    );
    assert_eq!(
        snapshot.elements_delivered, ELEMENT_COUNT,
        "the run summary reports the elements the sink consumed",
    );
    assert_eq!(snapshot.errors_total, 0, "a clean run reports no errors");
    assert_eq!(
        snapshot.components.len(),
        3,
        "component_count in the summary comes from the recorded stages",
    );
    assert_eq!(
        snapshot.streams.len(),
        2,
        "edge_count in the summary comes from the recorded stream connections",
    );

    // End-to-end latency is recorded at the sink from each element's
    // pipeline-entry timestamp (preserved across the processor), so the
    // flow-level latency percentiles `torvyn bench` reports are populated and
    // monotonically ordered — not a dead metric.
    assert!(
        snapshot.latency_p50_ns > 0,
        "end-to-end latency must be recorded (was a dead metric before)",
    );
    // Percentiles from the same histogram are monotonically non-decreasing,
    // and bounded by the latencies actually observed. Bucket interpolation
    // alone could put p99.9 above the maximum printed beside it.
    assert!(snapshot.latency_min_ns <= snapshot.latency_p50_ns);
    assert!(snapshot.latency_p50_ns <= snapshot.latency_p90_ns);
    assert!(snapshot.latency_p90_ns <= snapshot.latency_p95_ns);
    assert!(snapshot.latency_p95_ns <= snapshot.latency_p99_ns);
    assert!(snapshot.latency_p99_ns <= snapshot.latency_p999_ns);
    assert!(snapshot.latency_p999_ns <= snapshot.latency_max_ns);
    assert!(snapshot.latency_max_ns > 0, "max latency must be recorded");

    // The host records which stages each stream connects and how deep its
    // queue is, under the stream ids the metrics use — what lets `torvyn
    // bench` name a queue and give its real capacity.
    let streams: Vec<(u64, String, String, usize)> = flows[0]
        .streams
        .iter()
        .map(|s| {
            (
                s.stream_id.as_u64(),
                s.from.clone(),
                s.to.clone(),
                s.capacity,
            )
        })
        .collect();
    assert_eq!(
        streams,
        [
            (
                0,
                "source".to_owned(),
                "processor".to_owned(),
                torvyn_types::DEFAULT_QUEUE_DEPTH
            ),
            (
                1,
                "processor".to_owned(),
                "sink".to_owned(),
                torvyn_types::DEFAULT_QUEUE_DEPTH
            ),
        ]
    );
}

/// **Test G** — the ownership invariant: after a real Source → Processor
/// → Sink flow runs to completion, the resource manager must hold **zero**
/// live buffers.
///
/// This is the end-to-end statement of the claim that the host owns and
/// accounts for every buffer. It is asserted here, against real Wasm and
/// the real reactor, because no unit test can reach the sequence that
/// breaks it: a buffer is only orphaned once it has been *transferred*
/// from a component to the host on its way downstream, and that transfer
/// happens inside `WasmtimeInvoker` on the hot path.
///
/// Two distinct leaks are covered:
///
/// 1. **Per element.** The consumer of an element receives a borrow, so no
///    guest-side drop ever fires for it, and the buffer is owned by the
///    host rather than by any component, so component-keyed cleanup cannot
///    see it either. Without the invoker reclaiming each consumed element,
///    this grows by one buffer per element per stage for the whole life of
///    the flow — unbounded on a long-running stream.
/// 2. **At terminal.** Anything still queued when the flow ends is only
///    reachable through the flow index, which the coordinator's
///    flow-keyed sweep walks.
///
/// A element count well above the pool's tier size is used deliberately:
/// if buffers were not being recycled, the run would be visibly
/// accumulating rather than steady-state.
#[tokio::test]
async fn test_real_pipeline_leaks_no_buffers() {
    const ELEMENT_COUNT: u64 = 100;

    let pushed = Arc::new(Mutex::new(Vec::<u64>::new()));
    let invoker: Arc<RecordingInvoker> = Arc::new(RecordingInvoker::new(
        SINK_COMPONENT_ID,
        Arc::clone(&pushed),
    ));

    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default())
        .expect("WasmtimeEngine must initialise");
    let manager = engine.resource_manager();

    let topology = build_pipeline_topology(
        "e2e-no-buffer-leak",
        Some(format!("{{\"count\":{ELEMENT_COUNT}}}")),
    );

    let (reactor, _coordinator_join) =
        spawn_real_coordinator(Arc::clone(&invoker), engine.resource_manager());

    let handle = instantiate_pipeline(&topology, &engine, &invoker, &reactor)
        .await
        .expect("instantiate_pipeline must succeed");

    let final_state =
        await_flow_terminal(&reactor, handle.flow_id(), Duration::from_secs(30)).await;
    assert_eq!(final_state, FlowState::Completed);

    wait_for_sink_count(&pushed, ELEMENT_COUNT, Duration::from_secs(5)).await;

    // Every buffer allocated over the run must have returned to the pool.
    wait_for_zero_live_buffers(&manager, Duration::from_secs(10)).await;

    // The copy ledger is retained through terminal reclamation, so the
    // flow's accounting is still readable — and it confirms the run really
    // did move data rather than completing early with nothing to free.
    let stats = manager.flow_copy_stats(handle.flow_id());
    assert_eq!(
        stats.total_copy_ops,
        4 * ELEMENT_COUNT,
        "the flow must have actually processed {ELEMENT_COUNT} elements",
    );
}

/// Per-element tracing must produce real spans from a real Wasm pipeline.
///
/// Before this wiring the runtime recorded no spans at all — `record_span`
/// had no caller outside a unit test — so `torvyn trace` reported zeros after
/// successfully running a pipeline. This is the test that would have caught
/// that: it runs three real components at Diagnostic level and asserts the
/// spans that come back describe what actually happened.
#[tokio::test]
async fn test_diagnostic_level_records_spans_for_real_wasm_pipeline() {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use torvyn_host::HostBuilder;
    use torvyn_observability::config::TracingConfig;
    use torvyn_types::{EventSink, ObservabilityLevel};

    const ELEMENT_COUNT: u64 = 25;
    const STAGES: usize = 3;

    let base = torvyn_observability::ObservabilityConfig::default();
    let collector_config = torvyn_observability::ObservabilityConfig {
        level: ObservabilityLevel::Diagnostic,
        tracing: TracingConfig {
            sample_rate: 1.0,
            // One span per stage per element, rounded up to a power of two so
            // nothing is evicted during the run.
            ring_buffer_capacity: (ELEMENT_COUNT as usize * STAGES).next_power_of_two().max(8),
            ..base.tracing
        },
        ..base
    };

    let mut host = HostBuilder::new()
        .with_flow_definition("trace-e2e", host_e2e_flow(ELEMENT_COUNT))
        .with_collector_config(collector_config)
        .build()
        .await
        .expect("host must build");

    let flow_id = host.start_flow("trace-e2e").await.expect("flow must start");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let state = host.flow_state(flow_id).await.expect("flow must be known");
        if state.is_terminal() {
            assert_eq!(state, FlowState::Completed, "the traced flow must complete");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "traced flow did not finish within 30s (last: {state:?})",
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // The flow must carry a valid W3C trace context, which is also what the
    // guests see through `flow-context.trace-id()`.
    let trace_ctx = host
        .observability()
        .flow_trace_context(flow_id)
        .expect("a sampled flow at Diagnostic level must have a trace context");
    assert!(
        trace_ctx.trace_id.is_valid() && trace_ctx.span_id.is_valid(),
        "trace and span ids must be non-zero per the W3C spec",
    );

    assert!(
        !host.observability().flow_spans_wrapped(flow_id),
        "the span buffer was sized for this run and must not have wrapped",
    );

    let spans = host.observability().drain_flow_spans(flow_id);
    assert_eq!(
        spans.len(),
        ELEMENT_COUNT as usize * STAGES,
        "expected one span per stage per element",
    );

    // Every span must describe a real invocation: ordered epoch timestamps,
    // a non-zero span id, and no error on a clean run.
    let mut span_ids = HashSet::new();
    for span in &spans {
        assert!(
            span.end_ns >= span.start_ns,
            "span for component {} ends before it starts",
            span.component_id,
        );
        assert!(span.start_ns > 0, "spans must carry absolute timestamps");
        assert!(!span.is_error(), "a clean run must record no failed spans");
        assert!(
            span.span_id.is_valid(),
            "every span needs a non-zero id per the W3C spec",
        );
        assert!(
            span_ids.insert(span.span_id),
            "span ids must be unique within a trace",
        );
    }

    // Grouping by origin sequence must reconstruct each element's journey
    // across all three stages — the property `torvyn trace` renders.
    let mut by_element: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    for span in &spans {
        by_element
            .entry(span.element_sequence)
            .or_default()
            .insert(span.component_id.as_u64());
    }
    assert_eq!(
        by_element.len() as u64,
        ELEMENT_COUNT,
        "expected {ELEMENT_COUNT} distinct traced elements",
    );
    for (element, stages) in &by_element {
        assert_eq!(
            stages.len(),
            STAGES,
            "element {element} was seen by components {stages:?}, expected all {STAGES} stages",
        );
    }

    // Draining is destructive, as the export path requires.
    assert!(
        host.observability().drain_flow_spans(flow_id).is_empty(),
        "draining must empty the buffer",
    );

    let _ = host.shutdown().await;
}

/// At Production level the runtime must retain no per-element spans: the
/// level gate is what keeps the documented sub-microsecond overhead budget,
/// and a leak here would silently cost every production pipeline.
#[tokio::test]
async fn test_production_level_records_no_spans_for_real_wasm_pipeline() {
    use torvyn_host::HostBuilder;

    const ELEMENT_COUNT: u64 = 25;

    let mut host = HostBuilder::new()
        .with_flow_definition("no-trace-e2e", host_e2e_flow(ELEMENT_COUNT))
        .build()
        .await
        .expect("host must build");

    let flow_id = host
        .start_flow("no-trace-e2e")
        .await
        .expect("flow must start");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let state = host.flow_state(flow_id).await.expect("flow must be known");
        if state.is_terminal() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "flow did not finish"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Metrics still recorded — only the per-element spans are withheld.
    let snapshot = host
        .observability()
        .snapshot(flow_id)
        .expect("metrics are recorded at Production level");
    assert_eq!(
        snapshot.elements_total, ELEMENT_COUNT,
        "metrics must still be recorded"
    );

    assert!(
        host.observability().drain_flow_spans(flow_id).is_empty(),
        "Production level must retain no per-element spans",
    );

    let _ = host.shutdown().await;
}

/// The reactor reports invocation timings as absolute epoch timestamps, and
/// every sink derives a duration from `end_ns - start_ns`. This asserts the
/// per-component processing-time histogram is actually populated on a real
/// Wasm run.
///
/// The driver used to pass elapsed-since values rather than points in time,
/// which made `end_ns` smaller than `start_ns` and saturated every recorded
/// duration to zero — so this histogram read zero for every component on
/// every run.
#[tokio::test]
async fn test_component_processing_time_is_recorded_for_real_wasm() {
    use torvyn_host::HostBuilder;

    const ELEMENT_COUNT: u64 = 100;

    let mut host = HostBuilder::new()
        .with_flow_definition("timing-e2e", host_e2e_flow(ELEMENT_COUNT))
        .build()
        .await
        .expect("host must build");

    let flow_id = host
        .start_flow("timing-e2e")
        .await
        .expect("flow must start");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let state = host.flow_state(flow_id).await.expect("flow must be known");
        if state.is_terminal() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "flow did not finish"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let snapshot = host
        .observability()
        .snapshot(flow_id)
        .expect("a completed flow must have recorded metrics");

    // Assert on the mean, not a percentile. Percentiles are read off a
    // bucketed histogram and interpolated within the bucket they land in, so
    // a histogram of nothing but zeros still reports a non-zero p95 — it
    // interpolates inside the 0..100 ns bucket. The mean is the exact
    // `sum / count`, so it is zero if and only if every recorded duration was
    // zero, which is precisely the failure being guarded against.
    for component in &snapshot.components {
        assert!(
            component.invocations > 0,
            "component {} recorded no invocations",
            component.component_id,
        );
        assert!(
            component.processing_time_mean_ns > 0.0,
            "component {} reported a mean processing time of 0 ns across {} invocations; \
             every recorded duration was zero, which means durations are being computed \
             from ill-formed timestamps rather than that the guest was instantaneous",
            component.component_id,
            component.invocations,
        );
    }

    let _ = host.shutdown().await;
}

/// The backpressure signal must actually reach a real component.
///
/// `notify-backpressure` is declared in `torvyn:streaming/source`, generated
/// on the host side by bindgen, and implemented by every scaffolded source and
/// every documented example — and the runtime never called it. The reference
/// says it is "called by the runtime between `pull()` invocations", and the
/// shipped `backpressure-demo` gates its `pull` on a `paused` flag that only
/// `notify_backpressure` sets, so that branch could never be taken.
///
/// The reactor's own tests prove the driver delivers the signal to the right
/// stage in the right order. This proves the remaining link: that the host's
/// guest call reaches a genuine Component Model source, with the export name
/// and enum lowering the contract specifies. A wrong name or a bad lowering
/// traps, and the driver deliberately logs rather than fails — so without this
/// test a broken call would be silent.
#[tokio::test]
async fn a_real_source_receives_the_backpressure_signal() {
    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default()).expect("engine");
    let invoker = WasmtimeInvoker::new();

    let bytes = std::fs::read(echo_source_wasm()).expect("read the echo-source fixture");
    let compiled = engine.compile_component(&bytes).expect("compile");

    let component_id = ComponentId::new(1);
    let mut instance = engine
        .instantiate(
            &compiled,
            engine.default_imports(),
            component_id,
            &WasiConfiguration::deny_all(),
            &ComponentLimits::inherit(),
        )
        .await
        .expect("instantiate the echo-source component");

    // Both directions, in the order a congesting-then-draining stream
    // produces them. A source told to pause and never released would stall
    // for the life of the flow, so `Ready` matters as much as `Pause`.
    //
    // Returning `Ok` is not enough on its own — an implementation that
    // skipped the guest entirely would also return `Ok`. Fuel is the witness:
    // the invoker refuels to the full budget before the call, so any fuel
    // consumed afterwards was consumed by guest code. A skipped call leaves
    // the budget untouched.
    let budget = engine
        .fuel_remaining(&instance)
        .expect("fuel metering is on by default");

    for signal in [BackpressureSignal::Pause, BackpressureSignal::Ready] {
        invoker
            .invoke_notify_backpressure(&mut instance, component_id, signal)
            .await
            .unwrap_or_else(|e| {
                panic!("notify-backpressure did not reach the guest for {signal:?}: {e}")
            });

        let remaining = engine
            .fuel_remaining(&instance)
            .expect("fuel metering is on by default");
        assert!(
            remaining < budget,
            "no fuel was consumed for {signal:?}, so the guest never ran: \
             {remaining} of {budget} remaining"
        );
    }

    // And the component is still usable afterwards: the notification must not
    // leave the store in a state that breaks the element path.
    invoker
        .invoke_init(&mut instance, component_id, r#"{"count": 1}"#)
        .await
        .expect("lifecycle.init after a notification");
    assert!(
        invoker
            .invoke_pull(&mut instance, component_id)
            .await
            .expect("pull after a notification")
            .is_some(),
        "the source stopped producing after being notified"
    );
}

/// A component that is not a source exports no such hook, and telling it
/// about backpressure must be a no-op rather than an error. The driver only
/// calls this for source stages, but the invoker must not depend on that.
#[tokio::test]
async fn notifying_a_non_source_is_harmless() {
    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default()).expect("engine");
    let invoker = WasmtimeInvoker::new();

    let bytes = std::fs::read(echo_sink_wasm()).expect("read the echo-sink fixture");
    let compiled = engine.compile_component(&bytes).expect("compile");

    let component_id = ComponentId::new(2);
    let mut instance = engine
        .instantiate(
            &compiled,
            engine.default_imports(),
            component_id,
            &WasiConfiguration::deny_all(),
            &ComponentLimits::inherit(),
        )
        .await
        .expect("instantiate the echo-sink component");

    invoker
        .invoke_notify_backpressure(&mut instance, component_id, BackpressureSignal::Pause)
        .await
        .expect("notifying a sink must be a no-op, not an error");
}

// ===========================================================================
// Fan-out and fan-in
// ===========================================================================
//
// A stage whose output feeds several streams used to deliver every element to
// the first stream and to nothing else, and the run still reported
// `Completed`. These drive real components through the real engine, invoker,
// and resource manager, where the second branch is also the one that would
// read a buffer the first had already freed.

/// Run `topology` through a real coordinator and wait for it to finish,
/// returning the pushes every sink recorded and the flow's id.
async fn run_recording_every_sink(
    topology: &PipelineTopology,
    expected_pushes: u64,
) -> (
    Vec<(ComponentId, u64)>,
    torvyn_types::FlowId,
    Arc<torvyn_resources::DefaultResourceManager>,
) {
    let pushes = Arc::new(Mutex::new(Vec::new()));
    let invoker = Arc::new(EverySinkRecordingInvoker::new(Arc::clone(&pushes)));
    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default())
        .expect("WasmtimeEngine must initialise");
    let manager = engine.resource_manager();

    let (reactor, _coordinator_join) =
        spawn_real_coordinator(Arc::clone(&invoker), engine.resource_manager());
    let handle = instantiate_pipeline(topology, &engine, &invoker, &reactor)
        .await
        .expect("instantiate_pipeline must succeed");

    let final_state =
        await_flow_terminal(&reactor, handle.flow_id(), Duration::from_secs(30)).await;
    assert_eq!(final_state, FlowState::Completed);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while (pushes.lock().expect("pushes mutex").len() as u64) < expected_pushes {
        assert!(
            tokio::time::Instant::now() < deadline,
            "sinks received {} of {expected_pushes} elements",
            pushes.lock().expect("pushes mutex").len()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Every buffer must be freed exactly once: early, and a branch's read
    // would have failed; never, and it would still be live here.
    wait_for_zero_live_buffers(&manager, Duration::from_secs(10)).await;

    let recorded = pushes.lock().expect("pushes mutex").clone();
    assert_ended_well(topology, &invoker.endings(), &recorded);
    (recorded, handle.flow_id(), manager)
}

/// The end of a flow that completed, as the host saw it: every sink was
/// completed once, after the last element it received, and only then was
/// every component torn down — each once, and each before the stages that
/// feed it.
///
/// Node `i` of `topology` is component `i + 1`.
fn assert_ended_well(
    topology: &PipelineTopology,
    endings: &[Ending],
    pushes: &[(ComponentId, u64)],
) {
    let component = |node: usize| ComponentId::new(node as u64 + 1);

    // Completions first, then teardowns, and nothing out of turn.
    let split = endings
        .iter()
        .position(|e| matches!(e, Ending::TornDown(_)))
        .unwrap_or(endings.len());
    let (completed, torn_down) = endings.split_at(split);

    let mut completed: Vec<(ComponentId, usize, bool)> = completed
        .iter()
        .map(|e| match *e {
            Ending::Completed { sink, pushes, ok } => (sink, pushes, ok),
            Ending::TornDown(_) => unreachable!("split at the first teardown"),
        })
        .collect();
    completed.sort_unstable();
    let expected: Vec<(ComponentId, usize, bool)> = topology
        .sink_nodes()
        .into_iter()
        .map(|(node, _)| {
            let sink = component(node);
            let received = pushes.iter().filter(|(c, _)| *c == sink).count();
            (sink, received, true)
        })
        .collect();
    assert_eq!(completed, expected, "{endings:?}");

    let torn_down: Vec<ComponentId> = torn_down
        .iter()
        .map(|e| match *e {
            Ending::TornDown(c) => c,
            Ending::Completed { sink, .. } => {
                panic!("{sink} was completed after a teardown: {endings:?}")
            }
        })
        .collect();
    let mut each = torn_down.clone();
    each.sort_unstable();
    let all: Vec<ComponentId> = (0..topology.node_count()).map(component).collect();
    assert_eq!(each, all, "every component, torn down once: {torn_down:?}");
    let position = |c: ComponentId| torn_down.iter().position(|&t| t == c);
    for edge in topology.edges() {
        let (producer, consumer) = (component(edge.from_node()), component(edge.to_node()));
        assert!(
            position(consumer) < position(producer),
            "{consumer} was torn down after {producer}, which feeds it: {torn_down:?}"
        );
    }
}

fn sequences_at(pushes: &[(ComponentId, u64)], sink: u64) -> Vec<u64> {
    pushes
        .iter()
        .filter(|(component, _)| component.as_u64() == sink)
        .map(|(_, sequence)| *sequence)
        .collect()
}

/// A real source with two outgoing streams: both sinks receive every element,
/// one buffer serves both, and it is freed after the second has read it.
#[tokio::test]
async fn test_real_source_fanned_out_to_two_sinks_delivers_every_element_to_both() {
    const N: u64 = 50;
    const SEQ_BYTES: u64 = 8;

    let source_cfg = NodeConfig {
        init_config: Some(format!("{{\"count\":{N}}}")),
        ..NodeConfig::default()
    };
    let topology = PipelineTopologyBuilder::new("e2e-fan-out-source")
        .add_node(
            "source",
            ComponentRole::Source,
            &file_uri(echo_source_wasm()),
            source_cfg,
        )
        .add_node(
            "primary",
            ComponentRole::Sink,
            &file_uri(echo_sink_wasm()),
            NodeConfig::default(),
        )
        .add_node(
            "audit",
            ComponentRole::Sink,
            &file_uri(echo_sink_wasm()),
            NodeConfig::default(),
        )
        .add_edge("source", "output", "primary", "input")
        .add_edge("source", "output", "audit", "input")
        .build()
        .expect("a fanned-out topology must build");

    let (pushes, flow_id, manager) = run_recording_every_sink(&topology, 2 * N).await;

    // Node i is component i + 1: the sinks are 2 and 3.
    let primary = sequences_at(&pushes, 2);
    let audit = sequences_at(&pushes, 3);
    assert_eq!(primary.len() as u64, N, "primary received {primary:?}");
    assert_eq!(
        audit, primary,
        "both branches must see the same elements, in order"
    );
    assert!(primary.windows(2).all(|w| w[0] < w[1]), "{primary:?}");

    // One write by the source, one read per sink, and nothing copied to give
    // the second branch a buffer of its own.
    let stats = manager.flow_copy_stats(flow_id);
    assert_eq!(stats.copies_by_reason[1], N, "ComponentToHost writes");
    assert_eq!(stats.copies_by_reason[0], 2 * N, "HostToComponent reads");
    assert_eq!(stats.total_copy_ops, 3 * N);
    assert_eq!(stats.total_payload_bytes, 3 * SEQ_BYTES * N);
}

/// The same through a real processor whose output feeds two sinks.
#[tokio::test]
async fn test_real_processor_fanned_out_to_two_sinks_delivers_every_element_to_both() {
    const N: u64 = 50;

    let source_cfg = NodeConfig {
        init_config: Some(format!("{{\"count\":{N}}}")),
        ..NodeConfig::default()
    };
    let topology = PipelineTopologyBuilder::new("e2e-fan-out-processor")
        .add_node(
            "source",
            ComponentRole::Source,
            &file_uri(echo_source_wasm()),
            source_cfg,
        )
        .add_node(
            "processor",
            ComponentRole::Processor,
            &file_uri(identity_processor_wasm()),
            NodeConfig::default(),
        )
        .add_node(
            "primary",
            ComponentRole::Sink,
            &file_uri(echo_sink_wasm()),
            NodeConfig::default(),
        )
        .add_node(
            "audit",
            ComponentRole::Sink,
            &file_uri(echo_sink_wasm()),
            NodeConfig::default(),
        )
        .add_edge("source", "output", "processor", "input")
        .add_edge("processor", "output", "primary", "input")
        .add_edge("processor", "output", "audit", "input")
        .build()
        .expect("a fanned-out topology must build");

    let (pushes, flow_id, manager) = run_recording_every_sink(&topology, 2 * N).await;

    let primary = sequences_at(&pushes, 3);
    let audit = sequences_at(&pushes, 4);
    assert_eq!(primary.len() as u64, N, "primary received {primary:?}");
    assert_eq!(audit, primary);

    // Source write; processor read and write; one read per sink.
    let stats = manager.flow_copy_stats(flow_id);
    assert_eq!(
        stats.copies_by_reason[1],
        2 * N,
        "source + processor writes"
    );
    assert_eq!(
        stats.copies_by_reason[0],
        3 * N,
        "processor + two sink reads"
    );
    assert_eq!(stats.total_copy_ops, 5 * N);
}

/// Two real sources feeding one sink: everything both produce arrives, and
/// every buffer is freed.
#[tokio::test]
async fn test_real_fan_in_delivers_every_element_from_both_sources() {
    const FIRST: u64 = 30;
    const SECOND: u64 = 20;

    let first_cfg = NodeConfig {
        init_config: Some(format!("{{\"count\":{FIRST}}}")),
        ..NodeConfig::default()
    };
    let second_cfg = NodeConfig {
        init_config: Some(format!("{{\"count\":{SECOND}}}")),
        ..NodeConfig::default()
    };
    let topology = PipelineTopologyBuilder::new("e2e-fan-in")
        .add_node(
            "first",
            ComponentRole::Source,
            &file_uri(echo_source_wasm()),
            first_cfg,
        )
        .add_node(
            "second",
            ComponentRole::Source,
            &file_uri(echo_source_wasm()),
            second_cfg,
        )
        .add_node(
            "sink",
            ComponentRole::Sink,
            &file_uri(echo_sink_wasm()),
            NodeConfig::default(),
        )
        .add_edge("first", "output", "sink", "input")
        .add_edge("second", "output", "sink", "input")
        .build()
        .expect("a fanned-in topology must build");

    let (pushes, flow_id, manager) = run_recording_every_sink(&topology, FIRST + SECOND).await;

    assert_eq!(sequences_at(&pushes, 3).len() as u64, FIRST + SECOND);
    let stats = manager.flow_copy_stats(flow_id);
    assert_eq!(stats.copies_by_reason[1], FIRST + SECOND, "source writes");
    assert_eq!(stats.copies_by_reason[0], FIRST + SECOND, "sink reads");
}

/// The path `torvyn run` takes: a flow definition with a fanned-out
/// processor, started through the host. Every stream carries every element,
/// and both sinks are invoked once per element.
///
/// This also pins the observability record of each stream. Transfers used to
/// be recorded only where a source emitted into its first stream, so a
/// processor's output stream always reported zero elements to `torvyn trace`
/// and `torvyn bench` — as would every fan-out branch but the first.
#[tokio::test]
async fn test_host_runs_a_fanned_out_flow_definition_to_completion() {
    use torvyn_config::EdgeDef;
    use torvyn_host::HostBuilder;

    const N: u64 = 40;

    let mut flow = host_e2e_flow(N);
    let mut audit = flow.nodes["sink"].clone();
    audit.component = file_uri(echo_sink_wasm());
    flow.nodes.insert("audit".to_owned(), audit);
    let mut to_audit: EdgeDef = flow.edges[1].clone();
    to_audit.to.node = "audit".to_owned();
    to_audit.queue_depth = Some(8);
    flow.edges.push(to_audit);

    let mut host = HostBuilder::new()
        .with_flow_definition("e2e-fan-out", flow)
        .build()
        .await
        .expect("host must build");
    let flow_id = host
        .start_flow("e2e-fan-out")
        .await
        .expect("flow must start");
    tokio::time::timeout(Duration::from_secs(30), host.wait_for_all_flows())
        .await
        .expect("the finite flow must reach a terminal state");
    assert_eq!(
        host.flow_state(flow_id).await.expect("the flow's state"),
        FlowState::Completed
    );
    let _ = host.shutdown().await;

    let snapshot = host
        .observability()
        .snapshot(flow_id)
        .expect("a completed flow must have recorded metrics");
    assert_eq!(snapshot.errors_total, 0);

    assert_eq!(
        snapshot.streams.len(),
        3,
        "source→processor, and two branches"
    );
    for stream in &snapshot.streams {
        assert_eq!(
            stream.elements, N,
            "stream {} carried {} of {N} elements",
            stream.stream_id, stream.elements
        );
    }

    // The processor is invoked once per element. The source is pulled once
    // more than it produces, to learn it is done, and each sink is invoked
    // once more than it receives, to be told the stream is over.
    let mut invocations: Vec<u64> = snapshot.components.iter().map(|c| c.invocations).collect();
    invocations.sort_unstable();
    assert_eq!(invocations, vec![N, N + 1, N + 1, N + 1]);

    // N elements entered; each reached both sinks.
    assert_eq!(snapshot.elements_total, N);
    assert_eq!(snapshot.elements_delivered, 2 * N);

    // The branch's own queue depth is the one the host reports for it.
    let record = host
        .list_flows()
        .await
        .into_iter()
        .find(|record| record.flow_id == flow_id)
        .expect("the flow's record");
    let audit_stream = record
        .streams
        .iter()
        .find(|s| s.to == "audit")
        .expect("the branch to audit");
    assert_eq!(audit_stream.from, "processor");
    assert_eq!(audit_stream.capacity, 8);
    assert!(record
        .streams
        .iter()
        .filter(|s| s.to != "audit")
        .all(|s| s.capacity == torvyn_types::DEFAULT_QUEUE_DEPTH));
}

// ===========================================================================
// The end of the stream
// ===========================================================================
//
// A sink is told when its stream is over, through `sink.complete`, so that it
// can flush what it has buffered; then every component's
// `lifecycle.teardown` runs. The runtime used to call neither: a sink that
// buffered its writes lost them, and every flow reported success.

/// Source → processor → sink, with the source emitting `count` elements and
/// the echo sink configured to expect `expect` of them.
fn three_stage_expecting(name: &'static str, count: u64, expect: u64) -> PipelineTopology {
    PipelineTopologyBuilder::new(name)
        .add_node(
            "source",
            ComponentRole::Source,
            &file_uri(echo_source_wasm()),
            NodeConfig {
                init_config: Some(format!("{{\"count\":{count}}}")),
                ..NodeConfig::default()
            },
        )
        .add_node(
            "processor",
            ComponentRole::Processor,
            &file_uri(identity_processor_wasm()),
            NodeConfig::default(),
        )
        .add_node(
            "sink",
            ComponentRole::Sink,
            &file_uri(echo_sink_wasm()),
            NodeConfig {
                init_config: Some(format!("{{\"expect\":{expect}}}")),
                ..NodeConfig::default()
            },
        )
        .add_edge("source", "output", "processor", "input")
        .add_edge("processor", "output", "sink", "input")
        .build()
        .expect("three-stage real-Wasm topology must build")
}

/// Run `topology` until the reactor has reaped it, returning how it ended
/// and how each component's part in it ended.
async fn run_to_outcome(topology: &PipelineTopology) -> (torvyn_reactor::FlowOutcome, Vec<Ending>) {
    let invoker = Arc::new(EverySinkRecordingInvoker::new(Arc::default()));
    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default())
        .expect("WasmtimeEngine must initialise");
    let (reactor, _coordinator_join) =
        spawn_real_coordinator(Arc::clone(&invoker), engine.resource_manager());
    let handle = instantiate_pipeline(topology, &engine, &invoker, &reactor)
        .await
        .expect("instantiate_pipeline must succeed");

    let outcome = await_flow_outcome(&reactor, handle.flow_id(), Duration::from_secs(30)).await;
    (outcome, invoker.endings())
}

/// The sink — a real guest that checks, when it is completed, that every
/// element it was promised has arrived — is completed once, after the last
/// of them. Then every component is torn down, sink first.
#[tokio::test]
async fn test_real_sink_is_completed_after_its_last_element_then_all_are_torn_down() {
    const N: u64 = 100;
    let topology = three_stage_expecting("e2e-complete", N, N);

    let (outcome, endings) = run_to_outcome(&topology).await;

    assert_eq!(outcome.state, FlowState::Completed, "{outcome}");
    assert_eq!(
        endings,
        vec![
            Ending::Completed {
                sink: ComponentId::new(3),
                pushes: N as usize,
                ok: true,
            },
            Ending::TornDown(ComponentId::new(3)),
            Ending::TornDown(ComponentId::new(2)),
            Ending::TornDown(ComponentId::new(1)),
        ]
    );
}

/// A sink that cannot complete its stream — here, one told to expect an
/// element more than the source produces — fails the flow. The outcome names
/// the sink and carries the guest's own message, and every component is still
/// torn down.
#[tokio::test]
async fn test_real_sink_that_cannot_complete_fails_the_flow() {
    const N: u64 = 20;
    let topology = three_stage_expecting("e2e-complete-fails", N, N + 1);

    let (outcome, endings) = run_to_outcome(&topology).await;

    assert_eq!(outcome.state, FlowState::Failed, "{outcome}");
    assert_eq!(outcome.failing_component(), Some(ComponentId::new(3)));
    let error = outcome
        .component_error()
        .expect("the outcome must carry the sink's error")
        .to_string();
    assert!(
        error.contains("expected 21 elements, received 20"),
        "the guest's message must reach the outcome: {error}"
    );
    assert_eq!(
        endings,
        vec![
            Ending::Completed {
                sink: ComponentId::new(3),
                pushes: N as usize,
                ok: false,
            },
            Ending::TornDown(ComponentId::new(3)),
            Ending::TornDown(ComponentId::new(2)),
            Ending::TornDown(ComponentId::new(1)),
        ]
    );
}

/// A host that stops two endless pipelines reports how each of them ended,
/// which is known only once its sink has been completed. One sink can be. The
/// other was told to expect more elements than it will ever get, so it
/// refuses, as one that could not flush would.
///
/// The host used to say `Instantiated` of both while they ran, record both as
/// cancelled when they had stopped, and count neither.
#[tokio::test]
async fn test_host_reports_how_a_pipeline_it_stopped_ended() {
    use torvyn_host::{HostBuilder, ShutdownOutcome};

    const ENDLESS: u64 = u64::MAX;
    let mut flushes = host_e2e_flow(ENDLESS);
    flushes
        .nodes
        .get_mut("sink")
        .expect("the flow's sink")
        .config = None;
    let cannot_flush = host_e2e_flow(ENDLESS);

    let mut host = HostBuilder::new()
        .with_flow_definition("flushes", flushes)
        .with_flow_definition("cannot-flush", cannot_flush)
        .build()
        .await
        .expect("host must build");
    let flushes = host.start_flow("flushes").await.expect("flow must start");
    let cannot_flush = host
        .start_flow("cannot-flush")
        .await
        .expect("flow must start");

    // Both are seen to be running, and have got somewhere.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    for flow in [flushes, cannot_flush] {
        loop {
            let delivered = host
                .observability()
                .snapshot(flow)
                .map_or(0, |snapshot| snapshot.elements_delivered);
            if delivered >= 50 {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "flow {flow} delivered only {delivered} elements"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            host.flow_state(flow).await.expect("state"),
            FlowState::Running
        );
    }

    let outcome = host.shutdown().await.expect("both flows must stop in time");
    assert_eq!(
        outcome,
        ShutdownOutcome {
            completed: 0,
            cancelled: 1,
            failed: 1,
            timed_out: 0,
        }
    );

    let records = host.list_flows().await;
    let record = |flow| {
        records
            .iter()
            .find(|record| record.flow_id == flow)
            .expect("the flow's record")
    };
    assert_eq!(record(flushes).state, FlowState::Cancelled);
    assert_eq!(record(cannot_flush).state, FlowState::Failed);

    // The failure names the sink, with the guest's own account of it.
    let sink = record(cannot_flush)
        .stages
        .iter()
        .find(|stage| stage.name == "sink")
        .expect("the flow's sink");
    let failure = host.flow_outcome(cannot_flush).await.expect("outcome");
    assert_eq!(failure.failing_component(), Some(sink.component_id));
    let error = failure.component_error().expect("an error").to_string();
    assert!(
        error.contains(&format!("expected {ENDLESS} elements, received")),
        "{error}"
    );

    // And nothing that was in flight was lost on the way out.
    let snapshot = host
        .observability()
        .snapshot(flushes)
        .expect("the flow's metrics");
    assert_eq!(snapshot.elements_delivered, snapshot.elements_total);
}

// ===========================================================================
// A sink that asks to pause
// ===========================================================================
//
// A sink answers each push `ready` or `pause`, and the contract defines
// `pause` as "accepted, but pause upstream delivery". The runtime used to
// discard the answer and deliver the next element at once.

/// Source → sink, as a flow definition: the source emits `count` elements
/// into a queue of `queue_depth`, and the echo sink is initialised with
/// `sink_config`.
fn source_to_sink_flow(
    count: u64,
    queue_depth: usize,
    sink_config: String,
) -> torvyn_config::FlowDef {
    use std::collections::BTreeMap;
    use torvyn_config::{EdgeDef, EdgeEndpoint, FlowDef, NodeDef};

    let mut nodes = BTreeMap::new();
    nodes.insert(
        "source".to_owned(),
        NodeDef {
            component: file_uri(echo_source_wasm()),
            interface: "torvyn:streaming/source".to_owned(),
            config: Some(format!("{{\"count\":{count}}}")),
            ..NodeDef::default()
        },
    );
    nodes.insert(
        "sink".to_owned(),
        NodeDef {
            component: file_uri(echo_sink_wasm()),
            interface: "torvyn:streaming/sink".to_owned(),
            config: Some(sink_config),
            ..NodeDef::default()
        },
    );
    FlowDef {
        nodes,
        edges: vec![EdgeDef {
            from: EdgeEndpoint {
                node: "source".to_owned(),
                port: "output".to_owned(),
            },
            to: EdgeEndpoint {
                node: "sink".to_owned(),
                port: "input".to_owned(),
            },
            queue_depth: Some(queue_depth),
            backpressure: None,
        }],
        ..FlowDef::default()
    }
}

/// A real sink that answers every push with `pause`, run the way `torvyn
/// run` runs a flow, is held back as the contract says: each element waits
/// out the pause that followed the one before, each pause twice as long as
/// the last; the queue in front of the sink fills; and the backpressure that
/// follows holds the source back. Every element still arrives — the sink,
/// told to expect them, checks when it is completed.
#[tokio::test]
async fn a_real_sink_that_answers_pause_is_held_back_and_still_gets_every_element() {
    use torvyn_host::HostBuilder;
    use torvyn_types::{DEFAULT_SINK_PAUSE_INITIAL_BACKOFF_MS, DEFAULT_SINK_PAUSE_MAX_BACKOFF_MS};

    const N: u64 = 10;
    const QUEUE_DEPTH: usize = 4;

    let mut host = HostBuilder::new()
        .with_flow_definition(
            "pausing",
            source_to_sink_flow(
                N,
                QUEUE_DEPTH,
                format!("{{\"expect\":{N},\"pause_every\":1}}"),
            ),
        )
        .build()
        .await
        .expect("host must build");

    let started = std::time::Instant::now();
    let flow_id = host.start_flow("pausing").await.expect("flow must start");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let final_state = loop {
        let state = host
            .flow_state(flow_id)
            .await
            .expect("the started flow must be known to the host");
        if state.is_terminal() {
            break state;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "flow did not reach a terminal state within 60s (last: {state:?})",
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    let elapsed = started.elapsed();

    assert_eq!(final_state, FlowState::Completed);

    // The sink paused after each element. The pause after the last one
    // delays nothing; each of the others delayed the next element by twice
    // the one before, from the initial backoff.
    let least: Duration = (0..N - 1)
        .map(|k| {
            let wait = DEFAULT_SINK_PAUSE_INITIAL_BACKOFF_MS << k;
            Duration::from_millis(wait.min(DEFAULT_SINK_PAUSE_MAX_BACKOFF_MS))
        })
        .sum();
    assert!(
        elapsed >= least,
        "the sink's pauses add up to {least:?}, but the flow took {elapsed:?}"
    );

    let snapshot = host
        .observability()
        .snapshot(flow_id)
        .expect("a completed flow must have recorded metrics");
    assert_eq!(snapshot.elements_delivered, N);
    assert_eq!(snapshot.errors_total, 0);
    let [stream] = snapshot.streams.as_slice() else {
        panic!("one edge, one stream: {:?}", snapshot.streams);
    };
    assert_eq!(
        stream.queue_depth_peak, QUEUE_DEPTH as u64,
        "the queue in front of a paused sink must fill"
    );
    assert!(
        stream.backpressure_events >= 1,
        "a full queue must engage backpressure: {stream:?}"
    );

    let _ = host.shutdown().await;
}

// ===========================================================================
// What a full queue does
// ===========================================================================
//
// A manifest can say what happens to an element produced for a full queue.
// Whatever it said, the runtime held the source back.

/// An endless source feeding a sink that answers every push with `pause`,
/// run on a host whose `[runtime.backpressure]` gives every queue two places
/// and the policy named. The edge itself says nothing about its queue.
async fn host_with_an_overrun_sink(
    policy: torvyn_types::BackpressurePolicy,
) -> (torvyn_host::TorvynHost, torvyn_types::FlowId) {
    use torvyn_config::{BackpressureConfig, RuntimeConfig};

    let mut flow = source_to_sink_flow(u64::MAX, 1, "{\"pause_every\":1}".to_owned());
    flow.edges[0].queue_depth = None;
    let mut host = torvyn_host::HostBuilder::new()
        .with_runtime_config(RuntimeConfig {
            backpressure: BackpressureConfig {
                default_queue_depth: 2,
                backpressure_policy: policy.name().to_owned(),
            },
            ..RuntimeConfig::default()
        })
        .with_flow_definition("overrun", flow)
        .build()
        .await
        .expect("host must build");
    let flow_id = host.start_flow("overrun").await.expect("flow must start");
    (host, flow_id)
}

/// A queue that drops lets a real source run on while its sink is paused,
/// counts every element it discards, and gives back its buffer at once: a
/// flow that sheds load for hours must not hold on to what it has shed.
#[tokio::test]
async fn a_queue_that_drops_never_holds_a_real_source_back_and_frees_what_it_drops() {
    use torvyn_types::BackpressurePolicy;

    const DROPS: u64 = 500;

    for policy in [
        BackpressurePolicy::DropOldest,
        BackpressurePolicy::DropNewest,
    ] {
        let (mut host, flow_id) = host_with_an_overrun_sink(policy).await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        loop {
            let dropped = host
                .observability()
                .snapshot(flow_id)
                .map_or(0, |snapshot| snapshot.elements_dropped());
            if dropped >= DROPS {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "{policy:?}: only {dropped} elements dropped, in state {:?}",
                host.flow_state(flow_id).await
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Two elements are queued, and at any moment one more is being
        // produced and one consumed.
        let live = host.engine().resource_manager().live_resource_count();
        assert!(
            live <= 4,
            "{policy:?}: {live} buffers held after at least {DROPS} drops"
        );
        assert_eq!(
            host.flow_state(flow_id).await.expect("state"),
            FlowState::Running,
            "{policy:?}: dropping is not a failure"
        );

        host.shutdown().await.expect("the flow must stop in time");
        assert_eq!(
            host.flow_state(flow_id).await.expect("state"),
            FlowState::Cancelled,
            "{policy:?}"
        );
        let snapshot = host
            .observability()
            .snapshot(flow_id)
            .expect("the flow's metrics");
        let [stream] = snapshot.streams.as_slice() else {
            panic!("one edge, one stream: {:?}", snapshot.streams);
        };
        // Every element is accounted for: the sink got it, or it was dropped.
        assert_eq!(
            snapshot.elements_delivered + stream.elements_dropped,
            snapshot.elements_total,
            "{policy:?}: {stream:?}"
        );
        // One dropped is not read by anything: each element is written once,
        // and only those delivered are read.
        assert_eq!(
            snapshot.copies_total,
            snapshot.elements_total + snapshot.elements_delivered,
            "{policy:?}"
        );
        assert_eq!(stream.queue_depth_peak, 2, "{policy:?}");
        assert_eq!(stream.backpressure_events, 0, "{policy:?}");
        assert_eq!(snapshot.errors_total, 0, "{policy:?}");
        assert_eq!(
            host.engine().resource_manager().live_resource_count(),
            0,
            "{policy:?}: buffers outlived their flow"
        );
    }
}

/// Under the `error` policy, the same pipeline fails as soon as its source
/// gets ahead, and the outcome says which queue overflowed.
#[tokio::test]
async fn a_queue_that_may_not_overflow_fails_a_real_flow_when_it_does() {
    use torvyn_host::CancellationReason;
    use torvyn_types::BackpressurePolicy;

    let (mut host, flow_id) = host_with_an_overrun_sink(BackpressurePolicy::Error).await;
    tokio::time::timeout(Duration::from_secs(60), host.wait_for_all_flows())
        .await
        .expect("an endless source must be stopped by the overflow");

    let outcome = host.flow_outcome(flow_id).await.expect("outcome");
    assert_eq!(outcome.state, FlowState::Failed, "{outcome}");
    let records = host.list_flows().await;
    let stage = |name: &str| {
        records[0]
            .stages
            .iter()
            .find(|stage| stage.name == name)
            .unwrap_or_else(|| panic!("no stage {name}: {records:?}"))
            .component_id
    };
    assert_eq!(
        outcome.reason,
        Some(CancellationReason::QueueOverflow {
            producer: stage("source"),
            consumer: stage("sink"),
            capacity: 2,
        })
    );

    let snapshot = host
        .observability()
        .snapshot(flow_id)
        .expect("the flow's metrics");
    assert_eq!(snapshot.elements_dropped(), 0, "refused is not dropped");
    host.shutdown().await.expect("nothing left to stop");
    assert_eq!(host.engine().resource_manager().live_resource_count(), 0);
}

// ===========================================================================
// Network capabilities
// ===========================================================================
//
// A network grant used to reduce to "network on": its host and port scope was
// parsed and then discarded, and the sandbox let the component reach any
// address on any port. A grant to connect was also a grant to listen. These
// drive a real component's `std::net` calls through the real engine, so what
// they observe is what a grant actually permits.

/// The net-probe fixture, compiled once per test.
struct Probe {
    engine: WasmtimeEngine,
    compiled: torvyn_engine::CompiledComponent,
    invoker: WasmtimeInvoker,
}

impl Probe {
    fn new() -> Self {
        let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default())
            .expect("WasmtimeEngine must initialise");
        let bytes = std::fs::read(net_probe_wasm()).expect("read the net-probe fixture");
        let compiled = engine.compile_component(&bytes).expect("compile net-probe");
        Self {
            engine,
            compiled,
            invoker: WasmtimeInvoker::new(),
        }
    }

    /// Run `command` in a fresh net-probe instance sandboxed by `grants`.
    ///
    /// Returns the probe's error message when the operation failed.
    async fn run(&self, grants: &[&str], command: &str) -> Result<(), String> {
        let wasi = WasiConfiguration::from_grant_strings(grants)
            .unwrap_or_else(|e| panic!("{grants:?} must be valid grants: {e}"));
        let component_id = ComponentId::new(1);
        let mut instance = self
            .engine
            .instantiate(
                &self.compiled,
                self.engine.default_imports(),
                component_id,
                &wasi,
                &ComponentLimits::inherit(),
            )
            .await
            .expect("instantiate the net-probe component");
        self.invoker
            .invoke_init(&mut instance, component_id, command)
            .await
            .map_err(|e| e.to_string())
    }

    /// Assert the sandbox refused `command` under `grants`.
    async fn assert_refused(&self, grants: &[&str], command: &str) {
        match self.run(grants, command).await {
            Err(e) if e.contains("PermissionDenied") => {}
            Err(e) => panic!(
                "{command:?} under {grants:?} failed, but not because the sandbox refused it: {e}"
            ),
            Ok(()) => panic!("{command:?} under {grants:?} was allowed; it must be refused"),
        }
    }

    /// Assert `command` succeeded under `grants`.
    async fn assert_allowed(&self, grants: &[&str], command: &str) {
        if let Err(e) = self.run(grants, command).await {
            panic!("{command:?} under {grants:?} must be allowed, but failed: {e}");
        }
    }
}

/// A TCP listener on an ephemeral loopback port, accepting in the background
/// so a connection attempt to it succeeds.
async fn loopback_listener() -> (tokio::net::TcpListener, u16) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let port = listener.local_addr().expect("listener address").port();
    (listener, port)
}

/// A loopback port nothing is listening on, found by binding one and
/// releasing it.
fn free_loopback_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("find a free loopback port")
        .port()
}

/// The defect itself. A connect grant scoped to one port reaches that port,
/// and is refused at any other — while an unscoped grant reaches both, which
/// proves the refusal comes from the scope and not from the address.
#[tokio::test]
async fn a_scoped_connect_grant_reaches_only_its_scope() {
    let probe = Probe::new();
    let (_granted, granted_port) = loopback_listener().await;
    let (_other, other_port) = loopback_listener().await;
    let scoped = format!("network:tcp-connect:127.0.0.1:{granted_port}");

    probe
        .assert_allowed(&[&scoped], &format!("connect 127.0.0.1:{granted_port}"))
        .await;
    probe
        .assert_refused(&[&scoped], &format!("connect 127.0.0.1:{other_port}"))
        .await;
    probe
        .assert_allowed(
            &["network:tcp-connect"],
            &format!("connect 127.0.0.1:{other_port}"),
        )
        .await;
}

/// A grant to connect is not a grant to accept connections, or to use UDP.
#[tokio::test]
async fn a_connect_grant_cannot_listen_or_use_udp() {
    let probe = Probe::new();
    let (_listener, port) = loopback_listener().await;
    let connect = format!("network:tcp-connect:127.0.0.1:{port}");

    probe
        .assert_refused(&[&connect], "listen 127.0.0.1:0")
        .await;
    probe
        .assert_refused(&[&connect], &format!("udp-send 127.0.0.1:{port}"))
        .await;

    // Without a scope too: a grant to connect anywhere is still not a grant
    // to listen anywhere, or to use UDP.
    probe
        .assert_refused(&["network:tcp-connect"], "listen 127.0.0.1:0")
        .await;
    probe
        .assert_refused(
            &["network:tcp-connect"],
            &format!("udp-send 127.0.0.1:{port}"),
        )
        .await;
}

/// A listen grant binds only the interface and port it names, and does not
/// let the component connect out.
#[tokio::test]
async fn a_scoped_listen_grant_binds_only_its_scope_and_cannot_connect() {
    let probe = Probe::new();
    let port = free_loopback_port();
    let listen = format!("network:tcp-listen:127.0.0.1:{port}");
    let (_listener, open_port) = loopback_listener().await;

    probe
        .assert_allowed(&[&listen], &format!("listen 127.0.0.1:{port}"))
        .await;
    // An OS-chosen port, and every interface, are both broader than the grant.
    probe.assert_refused(&[&listen], "listen 127.0.0.1:0").await;
    probe
        .assert_refused(&[&listen], &format!("listen 0.0.0.0:{port}"))
        .await;
    probe
        .assert_refused(&[&listen], &format!("connect 127.0.0.1:{open_port}"))
        .await;
}

/// A UDP grant sends only to the peers in its scope, from the ephemeral local
/// port every UDP client needs, and gives no TCP access.
#[tokio::test]
async fn a_scoped_udp_grant_sends_only_to_its_scope() {
    let probe = Probe::new();
    let peer = tokio::net::UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind a UDP peer");
    let peer_port = peer.local_addr().expect("peer address").port();
    let other_port = free_loopback_port();
    let udp = format!("network:udp:127.0.0.1:{peer_port}");

    probe
        .assert_allowed(&[&udp], &format!("udp-send 127.0.0.1:{peer_port}"))
        .await;
    probe
        .assert_refused(&[&udp], &format!("udp-send 127.0.0.1:{other_port}"))
        .await;
    probe
        .assert_refused(&[&udp], &format!("udp-bind 0.0.0.0:{other_port}"))
        .await;
    probe
        .assert_refused(&[&udp], &format!("connect 127.0.0.1:{peer_port}"))
        .await;
}

/// A component with no network grant has no network.
#[tokio::test]
async fn a_component_without_a_network_grant_has_no_network() {
    let probe = Probe::new();
    let (_listener, port) = loopback_listener().await;

    probe
        .assert_refused(&["stdio:stdout"], &format!("connect 127.0.0.1:{port}"))
        .await;
    probe.assert_refused(&[], "listen 127.0.0.1:0").await;
    probe
        .assert_refused(&[], &format!("udp-send 127.0.0.1:{port}"))
        .await;
    assert!(
        probe.run(&[], "lookup localhost").await.is_err(),
        "a component with no network grant must not resolve names"
    );
}

/// Names resolve only for a component that may connect to any host: for any
/// other, a lookup would be a query the scope does not allow, and the address
/// it returned could not be connected to anyway.
#[tokio::test]
async fn only_a_grant_to_any_host_resolves_names() {
    let probe = Probe::new();
    let (_listener, port) = loopback_listener().await;

    probe
        .assert_allowed(&["network:tcp-connect"], "lookup localhost")
        .await;
    let any_host = format!("network:tcp-connect:*:{port}");
    probe
        .assert_allowed(&[&any_host], &format!("connect localhost:{port}"))
        .await;
    assert!(
        probe
            .run(
                &[&format!("network:tcp-connect:127.0.0.1:{port}")],
                "lookup localhost"
            )
            .await
            .is_err(),
        "a grant scoped to addresses must not resolve names"
    );
}
