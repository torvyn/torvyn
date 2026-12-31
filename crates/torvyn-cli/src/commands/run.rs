//! `torvyn run` — execute a pipeline locally.
//!
//! Instantiates the Torvyn host runtime, loads components, and runs
//! the pipeline. Prints a summary when the flow ends.
//!
//! A pipeline that fails says so and exits non-zero. It used to exit 0 with a
//! summary that mentioned only a bare error count: a flow whose first element
//! killed it produced no output, reported `Errors: 1` between throughput and
//! peak memory, and returned success. The failure was recorded — the driver
//! logs it and the reactor stores the reason — but the CLI installs no log
//! subscriber and never asked the reactor, so nothing reached the user.
//!
//! A flow whose source never finishes ends only by being stopped: by
//! `--timeout`, Ctrl+C, or the SIGTERM a service manager sends. Stopping is
//! where such a flow delivers what it has in flight and its sinks flush, so
//! how it ended is asked once it has stopped. It used to be asked just before,
//! which reported a sink that could not flush as a success; and SIGTERM was
//! not handled at all, so it ended the process with nothing flushed.
//!
//! The summary reports what was measured and nothing else. Its element count
//! was the number of component invocations — three per element in a
//! three-stage pipeline, plus the source's final empty pull — so a run of
//! 1 000 elements reported 3 001 and three times the real throughput. Its
//! duration was the command's own wait, which polls for the flow's end in
//! 25 ms steps and so more than doubled a 26 ms run. And it printed a peak
//! memory of `0 B` for every run, because nothing measures one.

use crate::cli::RunArgs;
use crate::errors::CliError;
use crate::output::terminal;
use crate::output::{CommandResult, HumanRenderable, OutputContext};
use serde::Serialize;
use std::time::{Duration, Instant};
use torvyn_host::{
    CancellationReason, FlowOutcome, FlowStage, HostError, ShutdownSignal, ShutdownSignals,
};
use torvyn_observability::FlowMetricsSnapshot;
use torvyn_types::{ComponentId, FlowState};

/// What stopped a flow that had not finished by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StopCause {
    /// The run reached its `--timeout`.
    Timeout,
    /// Ctrl+C.
    Sigint,
    /// SIGTERM, which a service manager or container runtime sends to stop a
    /// process.
    Sigterm,
}

impl From<ShutdownSignal> for StopCause {
    fn from(signal: ShutdownSignal) -> Self {
        match signal {
            ShutdownSignal::Interrupt => Self::Sigint,
            ShutdownSignal::Terminate => Self::Sigterm,
        }
    }
}

impl std::fmt::Display for StopCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Timeout => "--timeout",
            Self::Sigint => "Ctrl+C",
            Self::Sigterm => "SIGTERM",
        })
    }
}

/// Result of `torvyn run`.
#[derive(Debug, Serialize)]
pub struct RunResult {
    /// How long the flow ran, in seconds: as the runtime measured it, from
    /// the flow entering `Running` to its terminal state, or — for a run
    /// stopped early by `--timeout` or a signal — until it was told to stop.
    pub duration_secs: f64,
    /// Elements the flow's sources produced, each counted once however many
    /// stages it passed through.
    pub elements_processed: u64,
    /// Elements the flow's sinks consumed: one per element per sink.
    ///
    /// Fewer than `elements_processed` when a processor filtered elements out,
    /// a full queue dropped some, or the flow stopped with elements in flight;
    /// a multiple of it when a fan-out delivers each element to several sinks.
    pub elements_delivered: u64,
    /// Elements discarded because the queue they were for was full, which only
    /// a queue whose backpressure policy is `drop-oldest` or `drop-newest`
    /// does. Under a fan-out, one element dropped by two branches counts
    /// twice.
    pub elements_dropped: u64,
    /// Average throughput in elements/second: `elements_processed` over the
    /// run's duration.
    pub throughput_elem_per_sec: f64,
    /// Total errors encountered.
    pub error_count: u64,
    /// Flow name that was executed.
    pub flow_name: String,
    /// Number of components in the flow.
    pub component_count: usize,
    /// Number of edges in the flow.
    pub edge_count: usize,
    /// The state the flow ended in.
    pub flow_state: String,
    /// Why it ended, when the runtime recorded a reason.
    ///
    /// Always serialised for machine consumers, which have no error line to
    /// read it from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow_stopped_because: Option<String>,
    /// What stopped it, when it did not finish by itself. Absent for a flow
    /// that had completed by the time it was told to stop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped_by: Option<StopCause>,
    /// Whether the flow ended in a failed state.
    ///
    /// Kept out of the human summary — the error printed after it says so far
    /// more usefully — but present in the JSON so a consumer need not parse
    /// the state string.
    pub failed: bool,
}

impl HumanRenderable for RunResult {
    fn render_human(&self, ctx: &OutputContext) {
        terminal::print_header(ctx, "Summary");
        terminal::print_kv(
            ctx,
            "Duration",
            &terminal::format_duration(self.duration_secs),
        );
        terminal::print_kv(ctx, "Elements", &format!("{}", self.elements_processed));
        terminal::print_kv(ctx, "Delivered", &format!("{}", self.elements_delivered));
        // Only a queue that is configured to drop does, so for most flows the
        // line would only ever say zero.
        if self.elements_dropped > 0 {
            terminal::print_kv(
                ctx,
                "Dropped",
                &dropped_by_full_queues(self.elements_dropped),
            );
        }
        terminal::print_kv(
            ctx,
            "Throughput",
            &format!("{:.0} elem/s", self.throughput_elem_per_sec),
        );
        terminal::print_kv(ctx, "Errors", &format!("{}", self.error_count));
        // The state is what says whether the numbers above describe a
        // completed pipeline or one that stopped partway through.
        terminal::print_kv(ctx, "Flow state", &self.flow_state);

        // The reason is worth a line only when nothing else will say it. A
        // completed flow's reason is "source completed", which the state
        // already conveys; a failed flow's reason is restated below as an
        // error, in terms of the node names the manifest uses rather than the
        // component ids the reason carries.
        if let Some(cause) = self.stopped_by {
            terminal::print_kv(ctx, "Stopped by", &cause.to_string());
        } else if !self.failed && self.flow_state != "Completed" {
            if let Some(reason) = &self.flow_stopped_because {
                terminal::print_kv(ctx, "Stopped because", reason);
            }
        }
    }
}

/// Execute the `torvyn run` command.
///
/// COLD PATH (setup), then delegates to HOT PATH runtime.
///
/// # Preconditions
/// - Manifest file must exist.
/// - Components must be compiled (or builds are triggered implicitly).
///
/// # Postconditions
/// - Pipeline runs to completion, or until `--timeout`, Ctrl+C or SIGTERM and
///   then until it has drained.
/// - Returns summary statistics.
///
/// # Errors
/// - [`CliError::Config`] if manifest is missing or invalid.
/// - [`CliError::Runtime`] if pipeline execution fails.
/// - [`CliError::Interrupted`] if a signal arrives while the flow is
///   stopping, which abandons it.
pub async fn execute(
    args: &RunArgs,
    ctx: &OutputContext,
) -> Result<CommandResult<RunResult>, CliError> {
    let manifest_path = &args.manifest;

    if !manifest_path.exists() {
        return Err(CliError::Config {
            detail: format!("Manifest not found: {}", manifest_path.display()),
            file: Some(manifest_path.display().to_string()),
            suggestion: "Run this command from a Torvyn project directory.".into(),
        });
    }

    // Parse manifest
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

    // Determine which flow to run
    let flow_name = args
        .flow
        .clone()
        .or_else(|| manifest.flow.keys().next().cloned())
        .ok_or_else(|| crate::commands::no_flow_defined(manifest_path, &manifest))?;

    // Reject the options this command cannot honour. Accepting a flag and
    // ignoring it leaves the user believing they got something they did not —
    // a bounded run, a redirected source — and the pipeline behaves as though
    // the flag were never typed.
    if let Some(unsupported) = unsupported_option(args) {
        return Err(unsupported);
    }

    // Parse timeout
    let timeout = args
        .timeout
        .as_ref()
        .map(|s| parse_duration(s))
        .transpose()
        .map_err(|e| CliError::Config {
            detail: format!("Invalid timeout: {e}"),
            file: None,
            suggestion: "Use a duration like '30s', '5m', or '1h'.".into(),
        })?;

    let spinner = ctx.spinner(&format!("Starting flow \"{flow_name}\"..."));

    let config_path = manifest_path.to_path_buf();
    let mut host = torvyn_host::HostBuilder::new()
        .with_config_file(&config_path)
        .build()
        .await
        .map_err(|e| CliError::Runtime {
            detail: format!("Failed to initialize host: {e}"),
            context: None,
        })?;

    if let Some(sp) = &spinner {
        sp.finish_and_clear();
    }

    // Start only the selected flow. `host.run()` is intentionally not used
    // here: it starts *every* configured flow (ignoring `--flow`) and would
    // double-start this one, since it is already running via `start_flow`.
    let flow_id = host
        .start_flow(&flow_name)
        .await
        .map_err(|e| CliError::Runtime {
            detail: format!("Failed to start flow \"{flow_name}\": {e}"),
            context: Some(flow_name.clone()),
        })?;

    if !ctx.quiet && ctx.format == crate::cli::OutputFormat::Human {
        eprintln!("▶ Running flow \"{}\"", flow_name);
        eprintln!();
    }

    let start = Instant::now();

    // From here a signal stops the flow rather than the process. Until here
    // there was no flow to lose anything, and compiling a large component is
    // not something to make Ctrl+C wait for.
    let mut signals = ShutdownSignals::listen().map_err(|e| CliError::Runtime {
        detail: format!("Failed to listen for signals: {e}"),
        context: Some(flow_name.clone()),
    })?;

    // Wait for the flow to reach a terminal state, or for something to stop
    // it. Only this flow is active, so `wait_for_all_flows` waits for it.
    let time_limit = async {
        match timeout {
            Some(limit) => tokio::time::sleep(limit).await,
            None => std::future::pending().await,
        }
    };
    let stopped_by = tokio::select! {
        () = host.wait_for_all_flows() => None,
        () = time_limit => Some(StopCause::Timeout),
        signal = signals.recv() => Some(StopCause::from(signal)),
    };
    let waited = start.elapsed();

    if let Some(cause) = stopped_by {
        if !ctx.quiet && ctx.format == crate::cli::OutputFormat::Human {
            match cause {
                // The terminal echoes Ctrl+C as "^C" without ending the line.
                StopCause::Sigint => eprintln!(
                    "\n■ Stopping flow \"{flow_name}\" (Ctrl+C again to stop without draining)"
                ),
                StopCause::Timeout | StopCause::Sigterm => {
                    eprintln!("■ Stopping flow \"{flow_name}\"");
                }
            }
        }
    }

    // A flow that was stopped drains here: what is in flight is delivered and
    // the sinks flush. For one that already ended there is nothing to do, nor
    // anything for a signal to cut short.
    tokio::select! {
        shut_down = host.shutdown() => match shut_down {
            // A flow that would not stop was aborted, and its outcome says so.
            Ok(_) | Err(HostError::ShutdownTimeout { .. }) => {}
            Err(e) => {
                return Err(CliError::Runtime {
                    detail: format!("Graceful shutdown failed: {e}"),
                    context: Some(flow_name.clone()),
                })
            }
        },
        signal = signals.recv(), if stopped_by.is_some() => {
            return Err(CliError::Interrupted {
                signal,
                unfinished: Some(format!(
                    "flow \"{flow_name}\" was stopped before it had drained: elements in \
                     flight, and anything its sinks had buffered, may be lost"
                )),
            })
        }
    }

    // How the flow ended — asked now that it has. Asked any sooner, a flow
    // that was stopped would still be running, and a sink that then could not
    // flush would go unreported. The reactor keeps this after reaping the
    // driver task, which is why it is answerable here.
    let outcome = host.flow_outcome(flow_id).await.ok();

    // The flow's stages, so a failure can name the node the manifest declares
    // rather than the positional component id the runtime uses internally.
    let stages = flow_stages(&host, flow_id).await;

    // Report the flow's recorded metrics. The collector retains a flow's
    // metrics after it terminates, so the snapshot is available post-shutdown.
    let counts = host
        .observability()
        .snapshot(flow_id)
        .as_ref()
        .map(RunCounts::from_snapshot)
        .unwrap_or_default();
    let result = build_run_result(
        flow_name.clone(),
        waited,
        stopped_by,
        counts,
        outcome.as_ref(),
    );

    let elements = result.elements_processed;
    let command_result = CommandResult {
        success: true,
        failure: None,
        command: "run".into(),
        data: result,
        warnings: vec![],
    };

    // A pipeline that failed must say so and exit non-zero. The summary is
    // rendered either way — how far the flow got before it stopped is the
    // first thing worth knowing.
    Ok(match outcome.filter(FlowOutcome::failed) {
        Some(failed) => command_result.failed(
            describe_failure(&flow_name, &failed, &stages),
            format!(
                "{elements} element(s) had been processed when the flow stopped. \
                 Run `torvyn trace` to see each element's path through the pipeline."
            ),
        ),
        None => command_result,
    })
}

/// The stages of a flow, for turning a component id into the node name the
/// manifest declares.
///
/// COLD PATH.
pub(crate) async fn flow_stages(
    host: &torvyn_host::TorvynHost,
    flow_id: torvyn_types::FlowId,
) -> Vec<FlowStage> {
    host.list_flows()
        .await
        .into_iter()
        .find(|record| record.flow_id == flow_id)
        .map(|record| record.stages)
        .unwrap_or_default()
}

/// State a flow's failure in one line, naming the component where the runtime
/// knows which one, and the error it returned.
///
/// `stages` carries each component's identity alongside the node name the
/// manifest gives it, so the message reads `component "transform"` rather than
/// the positional id the runtime uses internally.
///
/// Shared with `trace` and `bench`: all three watch the same flow reach the
/// same terminal state, and all three used to ignore it.
///
/// COLD PATH — called once, on failure.
pub(crate) fn describe_failure(
    flow_name: &str,
    outcome: &FlowOutcome,
    stages: &[FlowStage],
) -> String {
    let Some(reason) = &outcome.reason else {
        return format!("flow \"{flow_name}\" failed");
    };

    let name_of = |component: ComponentId| {
        stages
            .iter()
            .find(|stage| stage.component_id == component)
            .map_or_else(
                || format!("component {component}"),
                |stage| format!("component \"{}\"", stage.name),
            )
    };

    match reason {
        CancellationReason::DownstreamError { component, error } => {
            let who = name_of(*component);
            format!("flow \"{flow_name}\" failed: {who} returned {error}")
        }
        CancellationReason::QueueOverflow {
            producer,
            consumer,
            capacity,
        } => format!(
            "flow \"{flow_name}\" failed: {} produced an element for {} while the queue \
             between them was full ({capacity} elements), and its backpressure policy is \
             `error`",
            name_of(*producer),
            name_of(*consumer),
        ),
        other => format!("flow \"{flow_name}\" failed: {other}"),
    }
}

/// Say how many elements full queues discarded.
///
/// Shared with `trace` and `bench`, so that all three say it alike.
///
/// COLD PATH.
pub(crate) fn dropped_by_full_queues(elements: u64) -> String {
    format!("{elements} (by full queues)")
}

/// What a flow's recorded metrics say it did. All zero when the flow has no
/// metrics — it never registered with the collector.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct RunCounts {
    /// Elements the sources produced.
    elements_processed: u64,
    /// Elements the sinks consumed.
    elements_delivered: u64,
    /// Elements discarded by full queues.
    elements_dropped: u64,
    /// Failed invocations.
    error_count: u64,
    /// Stages the metrics cover.
    component_count: usize,
    /// Stream connections the metrics cover.
    edge_count: usize,
}

impl RunCounts {
    /// Read the counts from a flow's metrics snapshot. COLD PATH.
    fn from_snapshot(snapshot: &FlowMetricsSnapshot) -> Self {
        Self {
            elements_processed: snapshot.elements_total,
            elements_delivered: snapshot.elements_delivered,
            elements_dropped: snapshot.elements_dropped(),
            error_count: snapshot.errors_total,
            component_count: snapshot.components.len(),
            edge_count: snapshot.streams.len(),
        }
    }
}

/// Assemble the run summary from a flow's recorded metrics.
///
/// `waited` is how long the command waited for the flow, until it ended or
/// until `stopped_by` cut the wait short. The duration reported for a flow
/// that ended by itself is its own, as the runtime measured it: the wait also
/// counts the polling interval in which the end was noticed, which for a short
/// flow is most of it. A flow that was stopped goes on to drain and flush, and
/// its own duration counts that too, so the wait is reported instead: the time
/// it spent streaming.
///
/// COLD PATH — called once when a run finishes.
fn build_run_result(
    flow_name: String,
    waited: Duration,
    stopped_by: Option<StopCause>,
    counts: RunCounts,
    outcome: Option<&FlowOutcome>,
) -> RunResult {
    let own = outcome.and_then(|o| o.duration);
    let duration = match stopped_by {
        None => own.unwrap_or(waited),
        // The shorter of the two, because a flow can end by itself just as it
        // is being stopped, before the command has noticed.
        Some(_) => own.map_or(waited, |own| own.min(waited)),
    };
    // Such a flow was not stopped by anything, if it completed.
    let stopped_by =
        stopped_by.filter(|_| outcome.is_none_or(|outcome| outcome.state != FlowState::Completed));
    let duration_secs = duration.as_secs_f64();
    let throughput_elem_per_sec = if duration_secs > 0.0 {
        counts.elements_processed as f64 / duration_secs
    } else {
        0.0
    };

    RunResult {
        duration_secs,
        elements_processed: counts.elements_processed,
        elements_delivered: counts.elements_delivered,
        elements_dropped: counts.elements_dropped,
        throughput_elem_per_sec,
        error_count: counts.error_count,
        flow_name,
        component_count: counts.component_count,
        edge_count: counts.edge_count,
        // A flow the host has no record of is reported as unknown rather than
        // assumed to have completed.
        flow_state: outcome
            .map_or_else(|| "unknown".to_owned(), |outcome| outcome.state.to_string()),
        flow_stopped_because: outcome
            .and_then(|o| o.reason.as_ref())
            .map(ToString::to_string),
        stopped_by,
        failed: outcome.is_some_and(FlowOutcome::failed),
    }
}

/// Parse a duration string like "30s", "5m", "1h".
///
/// COLD PATH.
///
/// # Postconditions
/// - Returns a [`Duration`] on success.
/// - Returns an error string on invalid format.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration string".into());
    }

    let (num_str, unit) = if let Some(n) = s.strip_suffix("ms") {
        (n, "ms")
    } else if let Some(n) = s.strip_suffix('s') {
        (n, "s")
    } else if let Some(n) = s.strip_suffix('m') {
        (n, "m")
    } else if let Some(n) = s.strip_suffix('h') {
        (n, "h")
    } else {
        return Err(format!(
            "unrecognized duration unit in \"{s}\". Use s, m, h, or ms."
        ));
    };

    let num: f64 = num_str
        .parse()
        .map_err(|_| format!("invalid number in duration: \"{num_str}\""))?;

    if num < 0.0 {
        return Err("duration must be non-negative".into());
    }

    let millis = match unit {
        "ms" => num,
        "s" => num * 1_000.0,
        "m" => num * 60_000.0,
        "h" => num * 3_600_000.0,
        _ => unreachable!(),
    };

    Ok(Duration::from_millis(millis as u64))
}

/// Report the first option that is accepted by the parser but not implemented.
///
/// These are declared in [`RunArgs`] and documented in the CLI reference, so
/// they cannot simply be removed without breaking `--help` and the docs. Until
/// each is wired up, failing loudly is the honest behaviour: the alternative
/// is a run that quietly ignores what the user asked for.
fn unsupported_option(args: &RunArgs) -> Option<CliError> {
    let unsupported = |option: &str, detail: &str, suggestion: &str| {
        Some(CliError::Config {
            detail: format!("{option} is not implemented: {detail}"),
            file: None,
            suggestion: suggestion.to_owned(),
        })
    };

    if args.limit.is_some() {
        return unsupported(
            "--limit",
            "the runtime has no element budget to stop a flow at a count",
            "A source decides how many elements it produces; give it a bounded count through \
             the node's `config` in Torvyn.toml, or use --timeout to bound the run by time.",
        );
    }
    if args.input.is_some() {
        return unsupported(
            "--input",
            "overriding a source's input is not wired up",
            "Set the source node's `config` in Torvyn.toml and re-run without --input.",
        );
    }
    if args.output.is_some() {
        return unsupported(
            "--output",
            "overriding a sink's destination is not wired up",
            "Set the sink node's `config` in Torvyn.toml and re-run without --output.",
        );
    }
    if !args.config.is_empty() {
        return unsupported(
            "--config",
            "per-component configuration overrides are not wired up",
            "Set the node's `config` value in Torvyn.toml and re-run without --config.",
        );
    }
    // The default passes: asking for the level the command already runs at is
    // honest. Asking for any other is not — the CLI installs no subscriber, so
    // no level changes what is printed.
    if args.log_level != DEFAULT_LOG_LEVEL {
        return unsupported(
            "--log-level",
            "the CLI installs no log subscriber, so no level changes what is printed",
            "Run with the default level. The summary, and `torvyn trace` for per-element \
             detail, are what the command reports.",
        );
    }
    None
}

/// The log level the CLI runs at, which is also clap's default for
/// `--log-level`. Asking for this one is honest; asking for another is not.
const DEFAULT_LOG_LEVEL: &str = "info";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_duration_seconds() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
    }

    #[test]
    fn test_parse_duration_minutes() {
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
    }

    #[test]
    fn test_parse_duration_hours() {
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
    }

    #[test]
    fn test_parse_duration_millis() {
        assert_eq!(parse_duration("100ms").unwrap(), Duration::from_millis(100));
    }

    #[test]
    fn test_parse_duration_invalid() {
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("").is_err());
        assert!(parse_duration("-5s").is_err());
    }

    use torvyn_types::{ComponentRole, ProcessError};

    fn completed() -> FlowOutcome {
        FlowOutcome {
            state: FlowState::Completed,
            reason: Some(CancellationReason::SourceComplete),
            duration: None,
        }
    }

    fn failed_with(component: u64, error: ProcessError) -> FlowOutcome {
        FlowOutcome {
            state: FlowState::Failed,
            reason: Some(CancellationReason::DownstreamError {
                component: ComponentId::new(component),
                error,
            }),
            duration: None,
        }
    }

    fn stage(id: u64, name: &str, role: ComponentRole) -> FlowStage {
        FlowStage {
            component_id: ComponentId::new(id),
            name: name.to_owned(),
            role,
        }
    }

    fn counts(elements_processed: u64, elements_delivered: u64, error_count: u64) -> RunCounts {
        RunCounts {
            elements_processed,
            elements_delivered,
            elements_dropped: 0,
            error_count,
            component_count: 4,
            edge_count: 3,
        }
    }

    #[test]
    fn test_build_run_result_maps_metrics_and_throughput() {
        let outcome = completed();
        let result = build_run_result(
            "pipeline".into(),
            Duration::from_secs(2),
            None,
            counts(100, 200, 3),
            Some(&outcome),
        );
        assert_eq!(result.flow_name, "pipeline");
        assert_eq!(result.elements_processed, 100);
        assert_eq!(result.elements_delivered, 200);
        assert_eq!(result.error_count, 3);
        assert_eq!(result.component_count, 4);
        assert_eq!(result.edge_count, 3);
        assert_eq!(result.duration_secs, 2.0);
        // 100 elements over 2 seconds: throughput counts elements in, not
        // deliveries out.
        assert!((result.throughput_elem_per_sec - 50.0).abs() < f64::EPSILON);
    }

    /// The command waits for a flow in 25 ms polling steps, so its own clock
    /// overstates a short flow's duration — a 26 ms flow measured 60 ms, and
    /// its throughput read at less than half the real rate. The runtime's
    /// measurement is the one reported when there is one.
    #[test]
    fn test_build_run_result_prefers_the_flows_own_duration() {
        let outcome = FlowOutcome {
            duration: Some(Duration::from_millis(25)),
            ..completed()
        };
        let result = build_run_result(
            "f".into(),
            Duration::from_millis(60),
            None,
            counts(1_000, 1_000, 0),
            Some(&outcome),
        );
        assert!((result.duration_secs - 0.025).abs() < 1e-9);
        assert!((result.throughput_elem_per_sec - 40_000.0).abs() < 1e-6);
    }

    fn cancelled_after(own: Duration) -> FlowOutcome {
        FlowOutcome {
            state: FlowState::Cancelled,
            reason: Some(CancellationReason::OperatorRequest),
            duration: Some(own),
        }
    }

    /// A flow that was stopped goes on to drain and to flush, and its own
    /// duration counts that. A sink that takes a second to flush is not a
    /// second of throughput: the run lasted until it was told to stop.
    #[test]
    fn test_build_run_result_uses_the_wait_for_a_flow_stopped_early() {
        for cause in [StopCause::Timeout, StopCause::Sigint, StopCause::Sigterm] {
            let result = build_run_result(
                "f".into(),
                Duration::from_secs(4),
                Some(cause),
                counts(800, 790, 0),
                Some(&cancelled_after(Duration::from_secs(5))),
            );
            assert_eq!(result.duration_secs, 4.0);
            assert_eq!(result.throughput_elem_per_sec, 200.0);
            assert_eq!(result.flow_state, "Cancelled");
            assert_eq!(result.stopped_by, Some(cause));
            assert!(!result.failed);
        }
    }

    /// A flow can finish by itself in the moment before it is stopped, after
    /// the command last looked. Nothing stopped it, and its own duration is
    /// how long it ran.
    #[test]
    fn test_build_run_result_for_a_flow_that_finished_as_it_was_being_stopped() {
        let outcome = FlowOutcome {
            duration: Some(Duration::from_millis(1_990)),
            ..completed()
        };
        let result = build_run_result(
            "f".into(),
            Duration::from_secs(2),
            Some(StopCause::Sigint),
            counts(199, 199, 0),
            Some(&outcome),
        );
        assert_eq!(result.duration_secs, 1.99);
        assert_eq!(result.stopped_by, None);
    }

    /// A flow aborted because it would not stop has no duration of its own.
    #[test]
    fn test_build_run_result_for_a_flow_that_would_not_stop() {
        let outcome = FlowOutcome {
            state: FlowState::Failed,
            reason: Some(CancellationReason::ShutdownTimeout {
                timeout: Duration::from_secs(30),
            }),
            duration: None,
        };
        let result = build_run_result(
            "f".into(),
            Duration::from_secs(3),
            Some(StopCause::Sigterm),
            counts(300, 299, 0),
            Some(&outcome),
        );
        assert_eq!(result.duration_secs, 3.0);
        assert!(result.failed);
        assert_eq!(result.stopped_by, Some(StopCause::Sigterm));

        let message = describe_failure("main", &outcome, &[]);
        assert_eq!(
            message,
            "flow \"main\" failed: it had not stopped 30s after shutdown began, and was aborted"
        );
    }

    /// Consumers of the JSON read what stopped the flow by these names, and
    /// see none for a flow that nothing stopped.
    #[test]
    fn test_what_stopped_a_flow_is_named_in_the_json() {
        let report = |stopped_by, outcome: &FlowOutcome| {
            let result = build_run_result(
                "f".into(),
                Duration::from_secs(1),
                stopped_by,
                counts(1, 1, 0),
                Some(outcome),
            );
            serde_json::to_value(&result).unwrap()
        };
        let stopped = cancelled_after(Duration::from_secs(1));
        for (cause, name) in [
            (StopCause::Timeout, "timeout"),
            (StopCause::from(ShutdownSignal::Interrupt), "sigint"),
            (StopCause::from(ShutdownSignal::Terminate), "sigterm"),
        ] {
            assert_eq!(report(Some(cause), &stopped)["stopped_by"], name);
        }
        assert!(report(None, &completed()).get("stopped_by").is_none());
    }

    #[test]
    fn test_build_run_result_zero_duration_has_zero_throughput() {
        // A zero-duration run must not divide by zero.
        let result = build_run_result(
            "empty".into(),
            Duration::ZERO,
            None,
            RunCounts::default(),
            None,
        );
        assert_eq!(result.throughput_elem_per_sec, 0.0);
        assert_eq!(result.elements_processed, 0);
    }

    #[test]
    fn test_run_counts_read_elements_at_entry_and_deliveries_at_sinks() {
        let fm = torvyn_observability::metrics::flow_metrics::FlowMetrics::new(
            torvyn_types::FlowId::new(1),
            &[
                torvyn_types::ComponentId::new(1),
                torvyn_types::ComponentId::new(2),
                torvyn_types::ComponentId::new(3),
            ],
            &[
                torvyn_types::StreamId::new(0),
                torvyn_types::StreamId::new(1),
            ],
            0,
        );
        fm.elements_total.increment(10);
        for _ in 0..7 {
            fm.end_to_end_latency.record(1_000);
        }
        fm.errors_total.increment(2);
        // Counted over every stream.
        for (stream, dropped) in [(0, 2), (1, 1)] {
            fm.stream(torvyn_types::StreamId::new(stream))
                .unwrap()
                .elements_dropped
                .increment(dropped);
        }
        let snapshot = torvyn_observability::metrics::snapshot_flow(&fm);

        assert_eq!(
            RunCounts::from_snapshot(&snapshot),
            RunCounts {
                elements_processed: 10,
                elements_delivered: 7,
                elements_dropped: 3,
                error_count: 2,
                component_count: 3,
                edge_count: 2,
            }
        );
    }

    /// The summary carries only what was measured. Peak memory was printed as
    /// `0 B` for every run; nothing measures it.
    #[test]
    fn test_run_result_reports_no_peak_memory() {
        let result = build_run_result(
            "f".into(),
            Duration::from_secs(1),
            None,
            counts(1, 1, 0),
            Some(&completed()),
        );
        let json = serde_json::to_value(&result).unwrap();
        assert!(json.get("peak_memory_bytes").is_none(), "{json}");
        assert_eq!(json["elements_processed"], 1);
        assert_eq!(json["elements_delivered"], 1);
        // Always there for a machine to read, though the summary printed for
        // a person has no line for it unless there were some.
        assert_eq!(json["elements_dropped"], 0);
    }

    #[test]
    fn test_build_run_result_carries_the_elements_dropped() {
        let result = build_run_result(
            "f".into(),
            Duration::from_secs(1),
            None,
            RunCounts {
                elements_dropped: 384,
                ..counts(1_000, 616, 0)
            },
            Some(&completed()),
        );
        assert_eq!(result.elements_dropped, 384);
        // Dropping what does not fit is what the queue was told to do.
        assert!(!result.failed);
        assert_eq!(result.error_count, 0);
    }

    /// The summary must say which state the flow ended in. Without it the
    /// numbers above are ambiguous: 2 elements and 1 error reads the same for a
    /// pipeline that recovered and one that died on its second element.
    #[test]
    fn the_summary_reports_the_terminal_state() {
        let outcome = completed();
        let result = build_run_result(
            "f".into(),
            Duration::from_secs(1),
            None,
            counts(2, 2, 1),
            Some(&outcome),
        );
        assert_eq!(result.flow_state, "Completed");
        assert_eq!(
            result.flow_stopped_because.as_deref(),
            Some("source completed")
        );
    }

    /// A flow the host has no record of must be reported as unknown rather
    /// than assumed to have completed.
    #[test]
    fn an_unknown_outcome_is_not_reported_as_success() {
        let result = build_run_result(
            "f".into(),
            Duration::from_secs(1),
            None,
            RunCounts::default(),
            None,
        );
        assert_eq!(result.flow_state, "unknown");
        assert!(result.flow_stopped_because.is_none());
    }

    /// The failure must name the node the manifest declares, not the
    /// positional id the runtime uses internally.
    #[test]
    fn a_failure_names_the_component_and_the_error() {
        let stages = [
            stage(1, "source", ComponentRole::Source),
            stage(2, "transform", ComponentRole::Processor),
            stage(3, "sink", ComponentRole::Sink),
        ];
        let outcome = failed_with(2, ProcessError::InvalidInput("bad payload".into()));

        let message = describe_failure("main", &outcome, &stages);
        assert!(message.contains("\"main\""), "{message}");
        assert!(message.contains("component \"transform\""), "{message}");
        assert!(message.contains("bad payload"), "{message}");
    }

    /// Every error variant must survive to the message. They used to be
    /// flattened into `Internal` before the reason was stored, so a malformed
    /// input and a runtime bug produced the same post-mortem.
    #[test]
    fn every_error_variant_reaches_the_message() {
        let stages = [stage(1, "worker", ComponentRole::Processor)];
        for (error, expected) in [
            (ProcessError::InvalidInput("x".into()), "invalid input"),
            (ProcessError::Unavailable("x".into()), "unavailable"),
            (ProcessError::Internal("x".into()), "internal"),
            (ProcessError::DeadlineExceeded, "deadline"),
            (ProcessError::Fatal("x".into()), "fatal"),
        ] {
            let message = describe_failure("main", &failed_with(1, error), &stages);
            assert!(
                message.to_lowercase().contains(expected),
                "expected {expected:?} in: {message}"
            );
        }
    }

    /// A failure the runtime cannot attribute to a component still has to be
    /// stated, not swallowed.
    #[test]
    fn an_unattributed_failure_is_still_reported() {
        let outcome = FlowOutcome {
            state: FlowState::Failed,
            reason: Some(CancellationReason::ResourceExhaustion {
                detail: "buffer pool empty".into(),
            }),
            duration: None,
        };
        let message = describe_failure("main", &outcome, &[]);
        assert!(message.contains("buffer pool empty"), "{message}");

        let no_reason = FlowOutcome {
            state: FlowState::Failed,
            reason: None,
            duration: None,
        };
        assert!(describe_failure("main", &no_reason, &[]).contains("failed"));
    }

    /// A queue has two ends, and the message names both: the one that fell
    /// behind is where to look, and the pair is how the manifest names the
    /// edge to change.
    #[test]
    fn a_queue_overflow_names_the_nodes_at_both_ends_of_the_queue() {
        let stages = [
            stage(1, "sensor", ComponentRole::Source),
            stage(2, "archive", ComponentRole::Sink),
        ];
        let overflow = |producer, consumer| FlowOutcome {
            state: FlowState::Failed,
            reason: Some(CancellationReason::QueueOverflow {
                producer: ComponentId::new(producer),
                consumer: ComponentId::new(consumer),
                capacity: 16,
            }),
            duration: None,
        };
        assert_eq!(
            describe_failure("main", &overflow(1, 2), &stages),
            "flow \"main\" failed: component \"sensor\" produced an element for component \
             \"archive\" while the queue between them was full (16 elements), and its \
             backpressure policy is `error`"
        );
        let unknown = describe_failure("main", &overflow(1, 7), &stages);
        assert!(unknown.contains("\"sensor\""), "{unknown}");
        assert!(unknown.contains('7'), "{unknown}");
    }

    /// A component the flow's stage list does not cover must still be named,
    /// by id rather than not at all.
    #[test]
    fn an_unknown_component_falls_back_to_its_id() {
        let outcome = failed_with(9, ProcessError::Fatal("gone".into()));
        let message = describe_failure("main", &outcome, &[]);
        assert!(message.contains('9'), "{message}");
        assert!(message.contains("gone"), "{message}");
    }
}
