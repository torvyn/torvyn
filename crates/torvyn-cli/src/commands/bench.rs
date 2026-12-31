//! `torvyn bench` — benchmark a pipeline.
//!
//! Runs a pipeline under sustained load with warmup period, then produces
//! a performance report with latency percentiles, throughput, resource
//! usage, and scheduling statistics.
//!
//! A benchmark assumes an unbounded source. A *finite* flow — the shape every
//! example and the scaffolded project ships — completes in milliseconds, long
//! before the default two-second warmup ends, so the measurement window that
//! followed observed a flow that had already stopped. The report was a page of
//! zeros: no elements, no copies, no latency, presented as a successful
//! benchmark. Both phases now watch the flow's state, end as soon as it
//! reaches a terminal state, and report what the run actually did over the
//! time it actually ran.
//!
//! Every figure in the report is one the runtime measured, over the window
//! the report names. The report used to mix in figures nothing measured —
//! buffer allocations, pool reuse, peak memory and scheduler wakeups, all
//! printed as zero, and a queue capacity of 64 whatever the manifest set — and
//! figures measured wrongly: elements per second counted component
//! invocations, three per element in a three-stage pipeline, and latency
//! percentiles included the warmup the counters excluded.

use crate::cli::{BenchArgs, ReportFormat};
use crate::commands::run::parse_duration;
use crate::commands::unsupported_flag;
use crate::errors::CliError;
use crate::output::terminal;
use crate::output::{CommandResult, HumanRenderable, OutputContext};
use serde::Serialize;
use std::path::PathBuf;
use std::time::Instant;
use torvyn_host::{FlowStage, FlowStream};
use torvyn_observability::FlowMetricsSnapshot;
use torvyn_resources::PoolTier;

/// Complete benchmark report.
#[derive(Debug, Serialize)]
pub struct BenchReport {
    /// Flow that was benchmarked.
    pub flow_name: String,
    /// Warmup duration in seconds.
    pub warmup_secs: f64,
    /// Measurement duration in seconds.
    pub measurement_secs: f64,
    /// Throughput section.
    pub throughput: ThroughputReport,
    /// Latency section.
    pub latency: LatencyReport,
    /// Per-component latency.
    pub per_component: Vec<ComponentBenchRow>,
    /// Resource section.
    pub resources: ResourceReport,
    /// Scheduling section.
    pub scheduling: SchedulingReport,
    /// Set when the flow finished on its own rather than being measured under
    /// sustained load, explaining what the figures above therefore describe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_note: Option<String>,
    /// File where results were saved (if any).
    pub saved_to: Option<PathBuf>,
}

/// Throughput over the measurement window.
#[derive(Debug, Serialize)]
pub struct ThroughputReport {
    /// Elements the flow's sources produced, per second.
    pub elements_per_sec: f64,
    /// Elements the flow's sinks consumed, per second: one per element per
    /// sink, so a fan-out to two sinks delivers twice the elements it takes
    /// in.
    pub deliveries_per_sec: f64,
    /// Bytes copied across component boundaries, per second.
    pub copied_bytes_per_sec: f64,
}

/// End-to-end latency over the measurement window, from an element's entry
/// at its source to its consumption at a sink.
///
/// Computed from the latencies recorded in the window alone, so warmup does
/// not reach them. The figures are estimates from a fixed-bucket histogram,
/// bounded by the latencies actually observed; `max_us` is exact whenever the
/// window holds the run's largest latency, and otherwise the upper edge of the
/// highest bucket the window reached.
#[derive(Debug, Serialize)]
pub struct LatencyReport {
    /// 50th percentile latency in microseconds.
    pub p50_us: f64,
    /// 90th percentile latency in microseconds.
    pub p90_us: f64,
    /// 95th percentile latency in microseconds.
    pub p95_us: f64,
    /// 99th percentile latency in microseconds.
    pub p99_us: f64,
    /// 99.9th percentile latency in microseconds.
    pub p999_us: f64,
    /// Maximum latency in microseconds.
    pub max_us: f64,
}

/// One component's processing time per invocation over the measurement
/// window.
#[derive(Debug, Serialize)]
pub struct ComponentBenchRow {
    /// The node name the manifest gives the component.
    pub component: String,
    /// 50th percentile latency in microseconds.
    pub p50_us: f64,
    /// 99th percentile latency in microseconds.
    pub p99_us: f64,
}

/// Resource use over the measurement window.
#[derive(Debug, Serialize)]
pub struct ResourceReport {
    /// Buffers allocated: those a pool served plus those the system allocator
    /// supplied because the pool for their size was empty. Counted across the
    /// host, which runs only the benchmarked flow.
    pub buffer_allocs: u64,
    /// Percentage of those allocations a pool served, reusing a buffer rather
    /// than allocating one. `None` when nothing was allocated.
    pub pool_reuse_pct: Option<f64>,
    /// Total buffer copies.
    pub total_copies: u64,
}

/// Scheduling metrics.
#[derive(Debug, Serialize)]
pub struct SchedulingReport {
    /// Times backpressure activated, on any stream, in the window.
    pub backpressure_events: u64,
    /// Elements full queues discarded, on any stream, in the window. Under a
    /// fan-out, one element dropped by two branches counts twice.
    pub elements_dropped: u64,
    /// Each stream connection's queue, in topology edge order.
    pub queues: Vec<QueueBenchRow>,
}

/// One stream connection's queue.
#[derive(Debug, Serialize)]
pub struct QueueBenchRow {
    /// The producing node.
    pub from: String,
    /// The consuming node.
    pub to: String,
    /// The deepest the queue got. A high-water mark cannot be windowed, so
    /// this covers the whole run, warmup included.
    pub peak: u64,
    /// How many elements the queue holds. `None` if the host has no record
    /// of the stream.
    pub capacity: Option<u64>,
    /// What the queue does with an element produced while it is full, as the
    /// manifest names it. `None` if the host has no record of the stream.
    pub backpressure_policy: Option<&'static str>,
    /// Times backpressure activated on this stream in the window. Only a
    /// queue that blocks its producer applies any.
    pub backpressure_events: u64,
    /// Elements the queue discarded in the window. Only a queue that drops
    /// has any.
    pub elements_dropped: u64,
}

impl HumanRenderable for BenchReport {
    fn render_human(&self, ctx: &OutputContext) {
        // `completion_note` is not printed here: it is also one of the
        // command's warnings, which are printed after the report.
        terminal::print_header(ctx, "Throughput");
        terminal::print_kv(
            ctx,
            "Measured over",
            &terminal::format_duration(self.measurement_secs),
        );
        terminal::print_kv(
            ctx,
            "Elements/s",
            &format!("{:.0}", self.throughput.elements_per_sec),
        );
        terminal::print_kv(
            ctx,
            "Delivered/s",
            &format!("{:.0}", self.throughput.deliveries_per_sec),
        );
        terminal::print_kv(
            ctx,
            "Copied/s",
            &terminal::format_bytes(self.throughput.copied_bytes_per_sec as u64),
        );

        terminal::print_header(ctx, "Latency (µs)");
        terminal::print_kv(ctx, "p50", &format!("{:.1}", self.latency.p50_us));
        terminal::print_kv(ctx, "p90", &format!("{:.1}", self.latency.p90_us));
        terminal::print_kv(ctx, "p95", &format!("{:.1}", self.latency.p95_us));
        terminal::print_kv(ctx, "p99", &format!("{:.1}", self.latency.p99_us));
        terminal::print_kv(ctx, "p999", &format!("{:.1}", self.latency.p999_us));
        terminal::print_kv(ctx, "max", &format!("{:.1}", self.latency.max_us));

        if !self.per_component.is_empty() {
            terminal::print_header(ctx, "Per-Component Latency (µs, p50)");
            for row in &self.per_component {
                terminal::print_kv(ctx, &row.component, &format!("{:.1}", row.p50_us));
            }
        }

        terminal::print_header(ctx, "Resources");
        terminal::print_kv(
            ctx,
            "Buffer allocs",
            &format!("{}", self.resources.buffer_allocs),
        );
        terminal::print_kv(
            ctx,
            "Pool reuse rate",
            &self.resources.pool_reuse_pct.map_or_else(
                || "n/a (no buffers allocated)".to_owned(),
                |pct| format!("{pct:.1}%"),
            ),
        );
        terminal::print_kv(
            ctx,
            "Total copies",
            &format!("{}", self.resources.total_copies),
        );

        terminal::print_header(ctx, "Scheduling");
        terminal::print_kv(
            ctx,
            "Backpressure events",
            &format!("{}", self.scheduling.backpressure_events),
        );
        // Only a queue that is configured to drop does, so for most flows the
        // line would only ever say zero.
        if self.scheduling.elements_dropped > 0 {
            terminal::print_kv(
                ctx,
                "Elements dropped",
                &super::run::dropped_by_full_queues(self.scheduling.elements_dropped),
            );
        }

        if !self.scheduling.queues.is_empty() {
            terminal::print_header(ctx, "Queue Peaks (whole run)");
            for queue in &self.scheduling.queues {
                let depth = queue.capacity.map_or_else(
                    || format!("{} / unknown capacity", queue.peak),
                    |capacity| format!("{} / {capacity}", queue.peak),
                );
                terminal::print_kv(ctx, &format!("{} → {}", queue.from, queue.to), &depth);
            }
        }

        if let Some(path) = &self.saved_to {
            eprintln!();
            eprintln!("  Result saved to: {}", path.display());
        }
    }
}

/// Execute the `torvyn bench` command.
///
/// COLD PATH (setup), delegates to runtime.
///
/// # Postconditions
/// - Returns `BenchReport` with full metrics.
/// - Saves report to `.torvyn/bench/` with ISO 8601 timestamp filename.
///
/// # Errors
/// - Same as `torvyn run`.
pub async fn execute(
    args: &BenchArgs,
    ctx: &OutputContext,
) -> Result<CommandResult<BenchReport>, CliError> {
    if let Some(err) = unsupported_option(args) {
        return Err(err);
    }

    let manifest_path = &args.manifest;

    if !manifest_path.exists() {
        return Err(CliError::Config {
            detail: format!("Manifest not found: {}", manifest_path.display()),
            file: Some(manifest_path.display().to_string()),
            suggestion: "Run this command from a Torvyn project directory.".into(),
        });
    }

    let warmup_dur = parse_duration(&args.warmup).map_err(|e| CliError::Config {
        detail: format!("Invalid warmup duration: {e}"),
        file: None,
        suggestion: "Use a duration like '2s' or '5s'.".into(),
    })?;

    let bench_dur = parse_duration(&args.duration).map_err(|e| CliError::Config {
        detail: format!("Invalid benchmark duration: {e}"),
        file: None,
        suggestion: "Use a duration like '10s' or '30s'.".into(),
    })?;

    let manifest_content = std::fs::read_to_string(manifest_path).map_err(|e| CliError::Io {
        detail: e.to_string(),
        path: Some(manifest_path.display().to_string()),
    })?;

    let manifest = torvyn_config::ComponentManifest::from_toml_str(
        &manifest_content,
        manifest_path.to_str().unwrap_or("Torvyn.toml"),
    )
    .map_err(|errors| CliError::Config {
        detail: format!("Manifest has {} error(s)", errors.len()),
        file: Some(manifest_path.display().to_string()),
        suggestion: "Run `torvyn check` first.".into(),
    })?;

    let flow_name = args
        .flow
        .clone()
        .or_else(|| manifest.flow.keys().next().cloned())
        .ok_or_else(|| crate::commands::no_flow_defined(manifest_path, &manifest))?;

    if !ctx.quiet && ctx.format == crate::cli::OutputFormat::Human {
        eprintln!(
            "▶ Benchmarking flow \"{}\" (warmup: {:.0}s, duration: {:.0}s)",
            flow_name,
            warmup_dur.as_secs_f64(),
            bench_dur.as_secs_f64(),
        );
    }

    // Initialize host with metrics collection enabled
    let obs_config = torvyn_config::ObservabilityConfig {
        metrics_enabled: true,
        ..Default::default()
    };

    let mut host = torvyn_host::HostBuilder::new()
        .with_config_file(manifest_path)
        .with_observability_config(obs_config)
        .build()
        .await
        .map_err(|e| CliError::Runtime {
            detail: format!("Failed to initialize host: {e}"),
            context: None,
        })?;

    // Start the flow.
    let flow_id = host
        .start_flow(&flow_name)
        .await
        .map_err(|e| CliError::Runtime {
            detail: format!("Failed to start flow: {e}"),
            context: Some(flow_name.clone()),
        })?;

    // The flow's counters at t=0, so a flow that finishes during warmup can
    // still be reported over its whole life rather than over an empty window.
    let baseline_snapshot = host.observability().snapshot(flow_id);
    let baseline_pools = PoolReading::of(&host);

    // Warmup phase — let the pipeline reach steady state, then snapshot so the
    // measurement excludes warmup. Ends early if the flow finishes: there is
    // nothing to warm up once the source is exhausted, and waiting out the
    // remaining seconds only delays the report.
    let warmup_start = Instant::now();
    let finished_in_warmup = await_phase(&host, flow_id, warmup_dur).await;
    let warmup_elapsed = warmup_start.elapsed();
    let warmup_snapshot = host.observability().snapshot(flow_id);
    let warmup_pools = PoolReading::of(&host);

    // Measurement phase — skipped entirely when the flow has already finished.
    let bench_start = Instant::now();
    let finished_in_measurement = if finished_in_warmup {
        true
    } else {
        await_phase(&host, flow_id, bench_dur).await
    };
    let bench_elapsed = bench_start.elapsed();
    let end_snapshot = host.observability().snapshot(flow_id);
    let end_pools = PoolReading::of(&host);

    // The flow's shape, to label components and queues by the names the
    // manifest gives them.
    let (stages, streams) = host
        .list_flows()
        .await
        .into_iter()
        .find(|record| record.flow_id == flow_id)
        .map(|record| (record.stages, record.streams))
        .unwrap_or_default();

    // Shutdown, which is when a flow the window did not see the end of stops:
    // it drains, and its sinks flush. One that would not stop is aborted, and
    // its outcome says so.
    host.shutdown().await.ok();

    // How the flow ended — asked now that it has, so that a sink that could
    // not flush as the benchmark stopped it is not reported as a success. A
    // flow that died partway through still produces numbers, and they describe
    // the time before it died rather than the pipeline's performance.
    let outcome = host.flow_outcome(flow_id).await.ok();

    // A flow that ended during warmup was never measured under load. Report its
    // whole run instead — the counters from flow start to completion, over the
    // time it actually ran — rather than the empty window that followed it.
    // How long it ran is the runtime's measurement when there is one: the
    // warmup's clock also counts the polling interval in which the end was
    // noticed, which for a flow this short is a large part of the total.
    let (window_start, window_pools, reported_warmup_secs, window_secs, completion_note) =
        if finished_in_warmup {
            let whole_run = outcome
                .as_ref()
                .and_then(|outcome| outcome.duration)
                .unwrap_or(warmup_elapsed)
                .as_secs_f64();
            (
                baseline_snapshot,
                baseline_pools,
                // No warmup was excluded — the reported window is the whole run.
                0.0,
                whole_run,
                Some(format!(
                    "Flow \"{flow_name}\" completed during warmup, after {}. It has a finite \
                     source, so there was no sustained load to measure; the report covers the \
                     whole run. Use `--warmup 0s` to drop the warmup, or benchmark a flow whose \
                     source does not terminate.",
                    terminal::format_duration(whole_run)
                )),
            )
        } else {
            let note = finished_in_measurement.then(|| {
                format!(
                    "Flow \"{flow_name}\" completed after {} of the {:.0}s measurement \
                     window. The window was truncated at that point, so throughput reflects the \
                     time the flow was running rather than the full requested duration.",
                    terminal::format_duration(bench_elapsed.as_secs_f64()),
                    bench_dur.as_secs_f64()
                )
            });
            (
                warmup_snapshot,
                warmup_pools,
                warmup_elapsed.as_secs_f64(),
                bench_elapsed.as_secs_f64(),
                note,
            )
        };

    // Build the report from what was recorded over the measured window:
    // counters, latency distributions and buffer allocations alike are the
    // difference between the window's two ends.
    let mut report = match (window_start, end_snapshot) {
        (Some(start_snap), Some(end_snap)) => build_bench_report(
            flow_name.clone(),
            reported_warmup_secs,
            window_secs,
            &Measurement {
                metrics: &torvyn_observability::metrics::delta(&start_snap, &end_snap),
                allocations: end_pools.since(&window_pools),
                stages: &stages,
                streams: &streams,
            },
        ),
        _ => empty_bench_report(flow_name.clone(), reported_warmup_secs, window_secs),
    };
    report.completion_note = completion_note.clone();

    // Save report to .torvyn/bench/
    let project_dir = manifest_path.parent().unwrap_or(std::path::Path::new("."));
    let bench_dir = project_dir.join(".torvyn").join("bench");
    std::fs::create_dir_all(&bench_dir).ok();

    let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S").to_string();
    let report_path = bench_dir.join(format!("{timestamp}.json"));

    let saved_to = if let Ok(json) = serde_json::to_string_pretty(&report) {
        if std::fs::write(&report_path, &json).is_ok() {
            Some(report_path)
        } else {
            None
        }
    } else {
        None
    };

    report.saved_to = saved_to;

    let command_result = CommandResult {
        success: true,
        failure: None,
        command: "bench".into(),
        data: report,
        warnings: completion_note.into_iter().collect(),
    };

    // A benchmark of a flow that failed is not a benchmark. The figures are
    // still reported — they say how far it got — but the command must not
    // present them as a measurement, nor exit zero.
    Ok(match outcome.filter(torvyn_host::FlowOutcome::failed) {
        Some(failed) => command_result.failed(
            super::run::describe_failure(&flow_name, &failed, &stages),
            if finished_in_warmup || finished_in_measurement {
                "The figures above cover the time before the flow stopped, so they do not \
                 measure the pipeline's throughput."
            } else {
                "The flow ran for the whole of the measurement window, which the figures \
                 above cover, and failed afterwards, as the benchmark stopped it."
            },
        ),
        None => command_result,
    })
}

/// How often the benchmark checks whether the flow has finished.
///
/// The check is one lock acquisition on the flow registry, so 10 ms costs a
/// negligible fraction of a benchmark while bounding how long a completed flow
/// goes unnoticed.
const FLOW_STATE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(10);

/// Wait up to `duration`, returning early once the flow reaches a terminal
/// state.
///
/// Returns `true` if the flow finished before the duration elapsed.
///
/// COLD PATH — the benchmark's own timing loop, not the pipeline's.
async fn await_phase(
    host: &torvyn_host::TorvynHost,
    flow_id: torvyn_types::FlowId,
    duration: std::time::Duration,
) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        if matches!(host.flow_state(flow_id).await, Ok(state) if state.is_terminal()) {
            return true;
        }
        tokio::time::sleep(remaining.min(FLOW_STATE_POLL_INTERVAL)).await;
    }
}

/// What a benchmark measured over its window, with the flow's shape to label
/// it by.
struct Measurement<'a> {
    /// The flow's metrics over the window: the delta between the snapshots
    /// at its two ends.
    metrics: &'a FlowMetricsSnapshot,
    /// Buffer allocations over the window.
    allocations: BufferAllocations,
    /// The flow's stages, to name its components.
    stages: &'a [FlowStage],
    /// The flow's stream connections, to name its queues and give their
    /// capacities.
    streams: &'a [FlowStream],
}

/// The host's buffer-pool allocation counters at one instant, per tier:
/// allocations a pool served, and allocations that fell back to the system
/// allocator because the pool was empty.
///
/// The counters are host-wide, which is what a benchmark wants: its host runs
/// only the benchmarked flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PoolReading([(u32, u32); PoolTier::ALL.len()]);

impl PoolReading {
    /// Read every tier's counters. COLD PATH.
    fn of(host: &torvyn_host::TorvynHost) -> Self {
        let resources = host.engine().resource_manager();
        Self(PoolTier::ALL.map(|tier| {
            let metrics = resources.pool_metrics(tier);
            (metrics.alloc_count, metrics.fallback_count)
        }))
    }

    /// The allocations made between `earlier` and this reading.
    ///
    /// The counters are 32-bit and wrap, so each tier's difference is taken
    /// modulo 2^32: exact unless a single tier wraps twice within the window,
    /// four billion allocations into it.
    fn since(&self, earlier: &Self) -> BufferAllocations {
        self.0
            .iter()
            .zip(&earlier.0)
            .fold(BufferAllocations::default(), |total, (now, then)| {
                BufferAllocations {
                    pooled: total.pooled + u64::from(now.0.wrapping_sub(then.0)),
                    fallback: total.fallback + u64::from(now.1.wrapping_sub(then.1)),
                }
            })
    }
}

/// Buffer allocations over a window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct BufferAllocations {
    /// Allocations a pool served by handing out a buffer it held.
    pooled: u64,
    /// Allocations the system allocator served because the pool was empty.
    fallback: u64,
}

impl BufferAllocations {
    /// Every allocation, however it was served.
    fn total(self) -> u64 {
        self.pooled + self.fallback
    }

    /// The percentage a pool served, or `None` when there were none to serve.
    fn pool_reuse_pct(self) -> Option<f64> {
        let total = self.total();
        (total > 0).then(|| self.pooled as f64 / total as f64 * 100.0)
    }
}

/// Assemble a benchmark report from what was recorded over the measurement
/// window.
///
/// COLD PATH — called once when a benchmark finishes.
fn build_bench_report(
    flow_name: String,
    warmup_secs: f64,
    measurement_secs: f64,
    measured: &Measurement<'_>,
) -> BenchReport {
    let metrics = measured.metrics;
    let per_sec = |n: u64| {
        if measurement_secs > 0.0 {
            n as f64 / measurement_secs
        } else {
            0.0
        }
    };
    let ns_to_us = |ns: u64| ns as f64 / 1_000.0;

    let per_component = metrics
        .components
        .iter()
        .map(|c| ComponentBenchRow {
            component: measured
                .stages
                .iter()
                .find(|stage| stage.component_id == c.component_id)
                .map_or_else(
                    || format!("component {}", c.component_id.as_u64()),
                    |stage| stage.name.clone(),
                ),
            p50_us: ns_to_us(c.processing_time_p50_ns),
            p99_us: ns_to_us(c.processing_time_p99_ns),
        })
        .collect();

    let queues = metrics
        .streams
        .iter()
        .map(|s| {
            let stream = measured
                .streams
                .iter()
                .find(|stream| stream.stream_id == s.stream_id);
            let (from, to) = stream.map_or_else(
                || (format!("stream {}", s.stream_id.as_u64()), "?".to_owned()),
                |stream| (stream.from.clone(), stream.to.clone()),
            );
            QueueBenchRow {
                from,
                to,
                peak: s.queue_depth_peak,
                capacity: stream.map(|stream| stream.capacity as u64),
                backpressure_policy: stream.map(|stream| stream.policy.name()),
                backpressure_events: s.backpressure_events,
                elements_dropped: s.elements_dropped,
            }
        })
        .collect();

    BenchReport {
        flow_name,
        warmup_secs,
        measurement_secs,
        throughput: ThroughputReport {
            elements_per_sec: per_sec(metrics.elements_total),
            deliveries_per_sec: per_sec(metrics.elements_delivered),
            copied_bytes_per_sec: per_sec(metrics.copy_bytes_total),
        },
        latency: LatencyReport {
            p50_us: ns_to_us(metrics.latency_p50_ns),
            p90_us: ns_to_us(metrics.latency_p90_ns),
            p95_us: ns_to_us(metrics.latency_p95_ns),
            p99_us: ns_to_us(metrics.latency_p99_ns),
            p999_us: ns_to_us(metrics.latency_p999_ns),
            max_us: ns_to_us(metrics.latency_max_ns),
        },
        per_component,
        resources: ResourceReport {
            buffer_allocs: measured.allocations.total(),
            pool_reuse_pct: measured.allocations.pool_reuse_pct(),
            total_copies: metrics.copies_total,
        },
        scheduling: SchedulingReport {
            backpressure_events: metrics.streams.iter().map(|s| s.backpressure_events).sum(),
            elements_dropped: metrics.elements_dropped(),
            queues,
        },
        completion_note: None,
        saved_to: None,
    }
}

/// A report with nothing in it, used only when no metrics snapshot is
/// available (for example if the flow failed to register). COLD PATH.
fn empty_bench_report(flow_name: String, warmup_secs: f64, measurement_secs: f64) -> BenchReport {
    BenchReport {
        flow_name,
        warmup_secs,
        measurement_secs,
        throughput: ThroughputReport {
            elements_per_sec: 0.0,
            deliveries_per_sec: 0.0,
            copied_bytes_per_sec: 0.0,
        },
        latency: LatencyReport {
            p50_us: 0.0,
            p90_us: 0.0,
            p95_us: 0.0,
            p99_us: 0.0,
            p999_us: 0.0,
            max_us: 0.0,
        },
        per_component: vec![],
        resources: ResourceReport {
            buffer_allocs: 0,
            pool_reuse_pct: None,
            total_copies: 0,
        },
        scheduling: SchedulingReport {
            backpressure_events: 0,
            elements_dropped: 0,
            queues: vec![],
        },
        completion_note: None,
        saved_to: None,
    }
}

/// Report the first option this command parses but does not implement.
///
/// `--compare` is the one that mattered. The observability guide presented it
/// as a CI regression gate — "compare against a baseline and fail the
/// pipeline if latency regressions exceed a threshold" — and the CLI
/// reference gave exit code 3 for a detected regression. Nothing compared
/// anything: a baseline claiming a billion elements per second against a real
/// twenty-eight thousand still exited zero. A gate that cannot fail is worse
/// than no gate, because someone stopped watching once they built it.
///
/// `--baseline` compounded it. The two-step workflow in the performance guide
/// saves a named baseline and then compares against
/// `.torvyn/bench/<name>.json`; the save ignored the name and wrote a
/// timestamped file, so step two pointed at a file step one never created.
///
/// `--report-format pretty` is what the command already produces, so it
/// passes; any other value is refused.
///
/// COLD PATH.
fn unsupported_option(args: &BenchArgs) -> Option<CliError> {
    if args.compare.is_some() {
        return Some(unsupported_flag(
            "--compare",
            "benchmark results are not compared against a baseline, so no regression can be \
             detected and the documented exit code 3 never occurs",
            "Do not gate a pipeline on this. Compare the JSON reports under .torvyn/bench/ \
             yourself, or use the repository's own gate: `cargo run -p torvyn-benchmarks \
             --bin check-thresholds`, which fails on a regression against benches/thresholds.json.",
        ));
    }
    if args.baseline.is_some() {
        return Some(unsupported_flag(
            "--baseline",
            "the report is always written to .torvyn/bench/<timestamp>.json, and the name is \
             not used",
            "Copy or rename that file yourself: its path is printed in the report and \
             returned as `saved_to` under --format json.",
        ));
    }
    if args.report.is_some() {
        return Some(unsupported_flag(
            "--report",
            "the report is always written to .torvyn/bench/<timestamp>.json, and the path is \
             not used",
            "Read `saved_to` from the report and copy the file, or capture the command's \
             JSON with --format json.",
        ));
    }
    if args.report_format != ReportFormat::Pretty {
        return Some(unsupported_flag(
            "--report-format",
            "only the terminal report is rendered; json, csv and markdown were accepted and \
             produced the same output",
            "Use the global `--format json`, which emits the whole report as one JSON \
             document on stdout. Note that piping the command's stdout also captures the \
             pipeline's own output, so read the file named by `saved_to` instead.",
        ));
    }
    if args.input.is_some() {
        return Some(unsupported_flag(
            "--input",
            "overriding a source's input is not wired up",
            "Set the source node's `config` in Torvyn.toml and re-run without --input.",
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use torvyn_observability::metrics::{ComponentMetricsSnapshot, StreamMetricsSnapshot};
    use torvyn_types::{BackpressurePolicy, ComponentId, ComponentRole, FlowId, StreamId};

    /// A `measured` snapshot (a delta) with distinctive values in every field
    /// the report maps.
    fn sample_metrics() -> FlowMetricsSnapshot {
        let component = |id: u64, p50: u64, p99: u64| ComponentMetricsSnapshot {
            component_id: ComponentId::new(id),
            invocations: 10,
            errors: 0,
            processing_time_p50_ns: p50,
            processing_time_p95_ns: p50,
            processing_time_p99_ns: p99,
            processing_time_mean_ns: p50 as f64,
            fuel_consumed: 0,
            memory_current: 0,
            memory_peak: 0,
            processing_time_histogram: Default::default(),
        };
        let stream = |id: u64, bp: u64, dropped: u64, peak: u64| StreamMetricsSnapshot {
            stream_id: StreamId::new(id),
            elements: 100,
            elements_dropped: dropped,
            queue_depth: 0,
            queue_depth_peak: peak,
            backpressure_events: bp,
            backpressure_duration_ns: 0,
        };
        FlowMetricsSnapshot {
            flow_id: FlowId::new(1),
            elements_total: 200,
            elements_delivered: 400,
            errors_total: 0,
            copies_total: 800,
            copy_bytes_total: 1_600,
            latency_p50_ns: 1_000,
            latency_p90_ns: 2_000,
            latency_p95_ns: 3_000,
            latency_p99_ns: 4_000,
            latency_p999_ns: 5_000,
            latency_min_ns: 500,
            latency_max_ns: 6_000,
            latency_mean_ns: 1_500.0,
            components: vec![component(1, 500, 1_500), component(2, 700, 1_700)],
            streams: vec![stream(0, 3, 0, 10), stream(1, 2, 45, 20)],
            latency_histogram: Default::default(),
        }
    }

    fn sample_stages() -> Vec<FlowStage> {
        vec![
            FlowStage {
                component_id: ComponentId::new(1),
                name: "source".into(),
                role: ComponentRole::Source,
            },
            FlowStage {
                component_id: ComponentId::new(2),
                name: "sink".into(),
                role: ComponentRole::Sink,
            },
        ]
    }

    fn sample_streams() -> Vec<FlowStream> {
        vec![
            FlowStream {
                stream_id: StreamId::new(0),
                from: "source".into(),
                to: "sink".into(),
                capacity: 64,
                policy: BackpressurePolicy::BlockProducer,
            },
            FlowStream {
                stream_id: StreamId::new(1),
                from: "source".into(),
                to: "audit".into(),
                capacity: 8,
                policy: BackpressurePolicy::DropOldest,
            },
        ]
    }

    fn report_over(seconds: f64, allocations: BufferAllocations) -> BenchReport {
        build_bench_report(
            "bench-flow".into(),
            2.0,
            seconds,
            &Measurement {
                metrics: &sample_metrics(),
                allocations,
                stages: &sample_stages(),
                streams: &sample_streams(),
            },
        )
    }

    #[test]
    fn test_build_bench_report_maps_all_metrics() {
        let report = report_over(
            2.0,
            BufferAllocations {
                pooled: 90,
                fallback: 10,
            },
        );

        // Throughput: counters over a 2s window. Elements are counted at
        // entry; deliveries are twice that here, as under a fan-out to two
        // sinks.
        assert_eq!(report.throughput.elements_per_sec, 100.0); // 200 / 2s
        assert_eq!(report.throughput.deliveries_per_sec, 200.0); // 400 / 2s
        assert_eq!(report.throughput.copied_bytes_per_sec, 800.0); // 1600 / 2s

        // Flow-level latency: ns -> µs.
        assert_eq!(report.latency.p50_us, 1.0);
        assert_eq!(report.latency.p90_us, 2.0);
        assert_eq!(report.latency.p95_us, 3.0);
        assert_eq!(report.latency.p99_us, 4.0);
        assert_eq!(report.latency.p999_us, 5.0);
        assert_eq!(report.latency.max_us, 6.0);

        // Per-component rows, in order, under the manifest's node names.
        assert_eq!(report.per_component.len(), 2);
        assert_eq!(report.per_component[0].component, "source");
        assert_eq!(report.per_component[0].p50_us, 0.5);
        assert_eq!(report.per_component[0].p99_us, 1.5);
        assert_eq!(report.per_component[1].component, "sink");

        // Resources: real allocation counts over the window.
        assert_eq!(report.resources.buffer_allocs, 100);
        assert_eq!(report.resources.pool_reuse_pct, Some(90.0));
        assert_eq!(report.resources.total_copies, 800);

        // Scheduling: backpressure and drops summed; each queue named, with
        // its own capacity rather than a constant.
        assert_eq!(report.scheduling.backpressure_events, 5); // 3 + 2
        assert_eq!(report.scheduling.elements_dropped, 45); // 0 + 45
        let queues: Vec<_> = report
            .scheduling
            .queues
            .iter()
            .map(|q| {
                (
                    q.from.as_str(),
                    q.to.as_str(),
                    q.peak,
                    q.capacity,
                    q.backpressure_policy,
                    q.backpressure_events,
                    q.elements_dropped,
                )
            })
            .collect();
        assert_eq!(
            queues,
            [
                ("source", "sink", 10, Some(64), Some("block-producer"), 3, 0),
                ("source", "audit", 20, Some(8), Some("drop-oldest"), 2, 45),
            ]
        );
    }

    /// The report carries only what was measured. Peak memory and scheduler
    /// wakeups were printed as zero for every benchmark; nothing measures
    /// them.
    #[test]
    fn test_bench_report_json_has_no_unmeasured_fields() {
        let report = report_over(1.0, BufferAllocations::default());
        let json = serde_json::to_value(&report).unwrap();
        assert!(
            json["resources"].get("peak_memory_bytes").is_none(),
            "{json}"
        );
        assert!(json["scheduling"].get("total_wakeups").is_none(), "{json}");
        assert!(json["throughput"].get("bytes_per_sec").is_none(), "{json}");
        assert_eq!(json["throughput"]["copied_bytes_per_sec"], 1_600.0);
    }

    #[test]
    fn test_pool_reuse_is_unreported_when_nothing_was_allocated() {
        let report = report_over(1.0, BufferAllocations::default());
        assert_eq!(report.resources.buffer_allocs, 0);
        assert_eq!(report.resources.pool_reuse_pct, None);
        let json = serde_json::to_value(&report).unwrap();
        assert!(json["resources"]["pool_reuse_pct"].is_null());
    }

    #[test]
    fn test_unknown_components_and_streams_are_labelled_by_id() {
        let report = build_bench_report(
            "f".into(),
            0.0,
            1.0,
            &Measurement {
                metrics: &sample_metrics(),
                allocations: BufferAllocations::default(),
                stages: &[],
                streams: &[],
            },
        );
        assert_eq!(report.per_component[0].component, "component 1");
        assert_eq!(report.scheduling.queues[1].from, "stream 1");
        // Without a record of the stream its capacity is unknown, not 64.
        assert_eq!(report.scheduling.queues[1].capacity, None);
        assert_eq!(report.scheduling.queues[1].backpressure_policy, None);
    }

    #[test]
    fn test_build_bench_report_zero_duration_is_safe() {
        let report = report_over(0.0, BufferAllocations::default());
        // No division by zero — throughput collapses to 0.
        assert_eq!(report.throughput.elements_per_sec, 0.0);
        assert_eq!(report.throughput.deliveries_per_sec, 0.0);
        assert_eq!(report.throughput.copied_bytes_per_sec, 0.0);
        // Latency percentiles are still reported (they are not rate-based).
        assert_eq!(report.latency.p50_us, 1.0);
    }

    #[test]
    fn test_empty_bench_report_is_all_zero() {
        let report = empty_bench_report("f".into(), 1.0, 5.0);
        assert_eq!(report.throughput.elements_per_sec, 0.0);
        assert_eq!(report.latency.p99_us, 0.0);
        assert!(report.per_component.is_empty());
        assert_eq!(report.resources.total_copies, 0);
        assert_eq!(report.resources.pool_reuse_pct, None);
        assert!(report.scheduling.queues.is_empty());
    }

    #[test]
    fn test_buffer_allocations_reuse_percentage() {
        let all_pooled = BufferAllocations {
            pooled: 7,
            fallback: 0,
        };
        assert_eq!(all_pooled.total(), 7);
        assert_eq!(all_pooled.pool_reuse_pct(), Some(100.0));

        let none_pooled = BufferAllocations {
            pooled: 0,
            fallback: 4,
        };
        assert_eq!(none_pooled.pool_reuse_pct(), Some(0.0));

        let quarter = BufferAllocations {
            pooled: 1,
            fallback: 3,
        };
        assert_eq!(quarter.pool_reuse_pct(), Some(25.0));
    }

    #[test]
    fn test_pool_reading_sums_every_tier_over_the_window() {
        let start = PoolReading([(10, 0), (5, 1), (0, 0), (0, 2)]);
        let end = PoolReading([(30, 0), (6, 4), (0, 0), (0, 9)]);
        assert_eq!(
            end.since(&start),
            BufferAllocations {
                pooled: 20 + 1,
                fallback: 3 + 7,
            }
        );
    }

    #[test]
    fn test_pool_reading_survives_a_counter_wrapping() {
        // The resource manager's counters are `u32` and wrap.
        let start = PoolReading([(u32::MAX - 1, 0), (0, 0), (0, 0), (0, u32::MAX)]);
        let end = PoolReading([(3, 0), (0, 0), (0, 0), (0, 1)]);
        assert_eq!(
            end.since(&start),
            BufferAllocations {
                pooled: 5,
                fallback: 2,
            }
        );
    }
}
