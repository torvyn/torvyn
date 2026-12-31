# CLI Reference

The `torvyn` CLI is a single statically-linked binary with a subcommand dispatch model. All commands support `--format json` for machine-readable output.

## Global Options

```
torvyn [OPTIONS] <COMMAND>

Options:
  --format <FORMAT>    Output format for all commands: human (default), json
  --color <WHEN>       Color output: auto (default), always, never
  --quiet              Suppress non-essential output
  --verbose            Increase output verbosity
  --help               Print help information
  --version            Print version information
```

**Environment variables:**
- `NO_COLOR` — If set (to any value), disables color output. Follows the no-color.org convention.
- `TORVYN_LOG` — Controls log verbosity (overridden by `--verbose` / `--quiet`).

## Commands

### `torvyn init`

Create a new Torvyn project with correct structure, valid manifest, WIT contracts, and a working starting point.

```
torvyn init [PROJECT_NAME] [OPTIONS]

Arguments:
  [PROJECT_NAME]         Directory name and project name
                         (default: current directory name)

Options:
  --template <TEMPLATE>  Project template
                         Values: source, sink, transform, full-pipeline, empty
                         Default: transform
  --language <LANG>      rust (default) only; go, python, zig refused
  --no-git               Skip git repository initialization
  --no-example           NOT IMPLEMENTED — refused
  --contract-version <V> Torvyn contract version to target (default: 0.1.0)
  --force                Overwrite existing directory contents
```

Every template except `empty` scaffolds a project that runs as generated: `torvyn check`, `torvyn build`, and `torvyn run` all succeed on it without an edit.

A pipeline needs a source and a sink, so a template for a single component ships example components at the ends it lacks — `--template transform` generates your transform plus a source and a sink, `--template source` generates your source plus a sink, and `--template sink` generates your sink plus a source. The examples live under `components/`; your own component stays at the project root, in `src/lib.rs`. Replace them by pointing `[flow.main]` at components of your own.

Because your component is named after the project, a project name that matches an example component is refused: `torvyn init sink --template transform` would declare two components called `sink`.

`empty` generates a manifest and nothing else, so `build` and `run` have nothing to act on until you add a `[[component]]` entry and a `[flow.*]` section. `init` prints that instead of steps you cannot take.

`filter`, `router`, and `aggregator` are no longer offered. They scaffolded components implementing `torvyn:streaming/filter`, `/router`, and `/aggregator` — interfaces that exist in no contract the engine binds, so the component compiled and was then refused at instantiation. Those roles are [Phase 1](https://github.com/torvyn/torvyn/blob/main/documents/ROADMAP.md) work, and the templates return with the interfaces that make them runnable.

**Example:**
```
$ torvyn init my-transform --template transform --language rust
[ok] Created project "my-transform" with template "transform"

  Next steps:
    cd my-transform
    torvyn check              # Validate contracts and manifest
    torvyn build              # Compile every component to WebAssembly
    torvyn run                # Run the pipeline and see its output
```

**Exit codes:** 0 (success), 1 (error — directory exists, name collides with an example component, etc.)

### `torvyn check`

Validate WIT contracts, manifest, and project structure. Does not compile or execute anything.

```
torvyn check [OPTIONS]

Options:
  --manifest <PATH>    Path to Torvyn.toml (default: ./Torvyn.toml)
  --strict             Treat warnings as errors
```

Runs a seven-step validation pipeline: manifest parse, manifest schema validation, WIT syntax validation, WIT resolution, world consistency, capability cross-check, and deprecation warnings.

**Mistyped keys are errors.** Every table the manifest schema defines rejects keys it does not know, and the error names the nearest real key:

```
error: 1 error(s) found during validation

  Unknown configuration key `fuel_budgett`
      help: Did you mean `fuel_budget`? A key Torvyn does not recognise is not
            applied, so whatever it configures keeps its default.
```

This matters most for the keys that change behaviour quietly. `fuel_budgett` leaves a component unbounded; `[secuirty.grants.sink]` leaves a sink unable to print, so the pipeline runs to completion and produces nothing.

An unrecognised *top-level table* with no near match is a warning rather than an error — the manifest is designed to tolerate tables from a newer Torvyn — but it is reported, not ignored.

The `[flow.*]` section is validated here too, using the same parse `torvyn run` performs, so the two commands agree on what a valid manifest is.

**Exit codes:** 0 (all checks passed), 1 (errors found), 2 (warnings found, only with `--strict`)

### `torvyn build`

Compile the project's declared components to WebAssembly.

```
torvyn build [OPTIONS]

Options:
  --manifest <PATH>       Path to Torvyn.toml
  --component <NAME>      Build only this component (default: all)
  --debug                 Build without optimisations, overriding `[build] release`
```

Builds every component in the manifest's `[[component]]` list with the toolchain for its `language`, and copies each artifact to `.torvyn/build/<name>.wasm`.

That destination is the contract with `torvyn run`: a flow node naming a component resolves to exactly this path. It is why the artifact is copied rather than read from the component's own `target/` directory — a compiler names its output after the component's package, which need not match the name the manifest gives it.

Rust components build with `cargo component` out of the box. For another language, set `build_command` on the `[[component]]` entry to the command that produces a WebAssembly Component:

```toml
[[component]]
name = "tokenizer"
path = "components/tokenizer"
language = "go"
build_command = "tinygo build -target=wasip2 -o tokenizer.wasm ."
```

The `[build]` table sets the target triple, profile, and any extra arguments passed to the toolchain.

**Exit codes:** 0 (built), 1 (manifest or configuration error), 2 (a component's build failed)

### `torvyn link`

Verify that a pipeline's components are compatible and can be composed.

```
torvyn link [OPTIONS]

Options:
  --manifest <PATH>       Path to Torvyn.toml with flow definition
  --flow <NAME>           Specific flow to check (default: all flows)
  --components <DIR>      NOT IMPLEMENTED — refused
  --detail                NOT IMPLEMENTED — refused
```

Validates interface compatibility for every edge in the flow graph, DAG structure, role consistency, capability satisfaction, and contract version range intersection.

This is a static check over the manifest: it reads the flow's nodes, edges, and `[security.grants]` entries and needs no compiled Wasm, so it can run before `torvyn build`. Each node's role comes from the interface it declares (`torvyn:streaming/source` is a source, `.../sink` a sink, and so on); a node that declares no interface is treated as a processor.

**Exit codes:** 0 (links successfully), 1 (incompatible), 2 (missing components)

### `torvyn build`

Compile source code into a WebAssembly component.

```
torvyn build [OPTIONS]

Options:
  --manifest <PATH>       Path to Torvyn.toml
  --release               Build with optimizations
  --target <COMPONENT>    Specific component to build (multi-component projects)
  --all                   Build all components
```

Runs `torvyn check` before compilation. For Rust, invokes `cargo component build` (if available) or falls back to `cargo build --target wasm32-wasip2` + `wasm-tools component new`.

**Exit codes:** 0 (build succeeded), 1 (check failed), 2 (compilation failed)

### `torvyn run`

Execute a pipeline locally for development and testing.

```
torvyn run [OPTIONS]

Options:
  --manifest <PATH>       Path to Torvyn.toml
  --flow <NAME>           Flow to execute (default: first defined flow)
  --input <SOURCE>        NOT IMPLEMENTED — refused
  --output <SINK>         NOT IMPLEMENTED — refused
  --limit <N>             NOT IMPLEMENTED — refused
  --timeout <DURATION>    Stop the flow after this long (e.g., 30s, 5m)
  --config <KEY=VALUE>    NOT IMPLEMENTED — refused
  --log-level <LEVEL>     info (default) only; any other level refused
```

Runs `torvyn check` and `torvyn link` implicitly before execution. Prints a summary when the flow ends — on completion, or once it has been stopped.

`Elements` counts what the flow's sources produced — each element once, however many stages it passes through — and `Delivered` counts what its sinks consumed, one per element per sink. They differ when a processor filters elements out, when a flow stops with elements still in flight, and when a fan-out delivers each element to several sinks. They differ too when a full queue discards elements, which only one with a [policy that drops](../concepts/backpressure.md#when-a-queue-is-full) does; the summary then has a `Dropped` line (`elements_dropped` in JSON). `Duration` is the flow's own, as the runtime measured it from start to end — or, for a run stopped early, the time until it was told to stop, not counting how long it then took to drain — and `Throughput` is elements over that duration.

The summary ends with the state the flow terminated in. A flow that failed is reported as a failure: the command names the node that failed and the error it returned, and exits non-zero.

```
  -- Summary ------------------------------------------------------------
  Duration:  102µs
  Elements:  1
  Delivered:  0
  Throughput:  9844 elem/s
  Errors:  1
  Flow state:  Failed

error: flow "main" failed: component "transform" returned process error: invalid
       input — payload rejected at sequence 0. Check that upstream components
       produce elements matching this component's expected schema.

  context: 1 element(s) had been processed when the flow stopped. Run `torvyn
           trace` to see each element's path through the pipeline.
```

The summary is printed either way — how far the pipeline got before it stopped is worth knowing — and the failure follows it.

Under JSON output the same verdict arrives as a single document: `success` is `false`, a `failure` object carries the detail, and `data.flow_state`, `data.failed`, and `data.flow_stopped_because` carry it structurally.

#### Stopping a flow

A flow whose source never finishes ends when something stops it: `--timeout`, Ctrl+C (SIGINT), or SIGTERM, which is what a service manager or container runtime sends. All three stop it the same way. Its sources are pulled no more, what is in flight is delivered, every sink's `complete` is called so that it flushes what it has buffered, and every component is torn down. The summary follows, with the state the flow ended in and what stopped it:

```
■ Stopping flow "main"

  -- Summary ------------------------------------------------------------
  Duration:  1.00s
  Elements:  34150
  Delivered:  34150
  Throughput:  34143 elem/s
  Errors:  0
  Flow state:  Cancelled
  Stopped by:  --timeout
```

`Cancelled` is a flow that stopped as it was asked to. If a component fails on the last elements, or they cannot be delivered in time, or a sink cannot flush, the flow ends `Failed` instead, and the command reports the failure and exits 1 as it would for a flow that failed while running: what the flow had accepted may not have reached its destination. In JSON, `data.stopped_by` is `"timeout"`, `"sigint"`, or `"sigterm"`; it is absent for a flow that finished by itself. `success` is `true` for a flow that stopped in good order, including one that Ctrl+C stopped: the exit code is what says that the run was interrupted.

Stopping is bounded. Elements in flight have 5 seconds to be delivered, after which any still queued — behind a sink that keeps answering `pause`, for example — are discarded and the flow fails, saying how many; each `complete` and `teardown` call has 5 seconds to return; and a flow that has not stopped after 30 seconds is aborted and reported as failed. A signal that arrives while the flow is stopping — a second one, if it was a signal that stopped it — gives up on it at once, and the command says that elements may have been lost.

Every component error terminates the flow. The reactor's only selectable error policy is `FailFast`, which is what its name says; per-element policies that skip or retry are [Phase 1](https://github.com/torvyn/torvyn/blob/main/documents/ROADMAP.md) work. What the error's category changes today is how it is reported and recorded, not whether the flow survives it.

**Exit codes:** 0 (the flow completed, or stopped in good order on `--timeout` or SIGTERM), 1 (the flow failed, including while it was being stopped, or the pipeline could not be started), 2 (validation failed), 130 (interrupted by Ctrl+C), 143 (SIGTERM arrived while the flow was already stopping, and cut that short)

### `torvyn trace`

Execute a pipeline with per-element tracing enabled, producing diagnostic output for each element's path through the pipeline.

```
torvyn trace [OPTIONS]

Options:
  --manifest <PATH>       Path to Torvyn.toml
  --flow <NAME>           Flow to trace
  --input <SOURCE>        Override source input
  --limit <N>             Report at most N elements
  --output-trace <PATH>   Write trace data to file (default: stdout)
  --trace-format <FMT>    Trace output: pretty (default), json, otlp
  --show-buffers          Include buffer content snapshots (not implemented)
  --show-backpressure     Include per-stream detail: backpressure and drops
```

Runs the flow at Diagnostic-level observability, which is the level at which the runtime retains a span per component invocation instead of folding invocations into aggregate histograms. Head sampling is set to 1.0 so the flow being traced is always traced.

Output looks like:

```
  elem-0  ┬─ greeter        pull     461.7µs
          └─ printer        push     346.1µs
          in-component total: 807.8µs

  -- Trace Summary ---------------------------------------------------
  Elements traced:  5
  End-to-end latency:  mean 98.2µs (p50: 37.5µs, p99: 500.0µs)
  Copies:  10 (250 bytes)
  Backpressure:  0 events
  Trace ID:  42394cb3729956c5b0b16c619c3a5e6b
```

**The two latency figures measure different things.** A span's duration is one guest invocation, timed by the reactor around the call; `in-component total` sums an element's spans, so it is the time that element spent *inside* components. The summary's end-to-end percentiles come from the flow's latency histogram, measured from an element's pipeline-entry timestamp to its consumption at the sink — so they *do* include time queued between stages, and are larger.

**`--limit` bounds the report, not the run.** A source decides how many elements it produces; the limit selects the first N for display. The summary always covers the whole run, and the report says so when the two differ.

**Trace identity.** Every span carries a W3C span id under the flow's trace id, and components can read the same identifiers through `flow-context.trace-id()` and `flow-context.span-id()` — so a component's own telemetry can be correlated with the host's trace.

**`--trace-format otlp`** emits an OTLP/HTTP `ExportTraceServiceRequest` body with absolute epoch timestamps, ready to POST to a collector's `/v1/traces` endpoint. Torvyn does not open the connection itself; pair it with `--output-trace` and your own transport.

**`--show-buffers` is not implemented** and exits with an error rather than being silently ignored. Buffer content snapshots would require the runtime to retain payload bytes after an element is consumed, which it deliberately does not do — buffers return to the pool as soon as a stage releases them. Per-element copy counts and byte totals are in the summary.

A trace of a pipeline that failed still shows the spans up to the point it stopped — that is where the failure is — but the command names the failure and exits non-zero.

**Exit codes:** Same as `torvyn run`.

### `torvyn bench`

Run a pipeline under sustained load and produce a performance report.

```
torvyn bench [OPTIONS]

Options:
  --manifest <PATH>       Path to Torvyn.toml
  --flow <NAME>           Flow to benchmark
  --duration <DURATION>   Benchmark duration (default: 10s)
  --warmup <DURATION>     Warmup period excluded from results (default: 2s)
  --input <SOURCE>        Override source input for reproducible benchmarks
  --report <PATH>         NOT IMPLEMENTED — refused
  --report-format <FMT>   pretty (default) only; json, csv, markdown refused
  --compare <PATH>        NOT IMPLEMENTED — refused
  --baseline <NAME>       NOT IMPLEMENTED — refused
```

Reports, over the measurement window that follows the warmup:

- **Throughput** — elements the sources produced per second, deliveries to sinks per second (one per element per sink), and bytes copied across component boundaries per second.
- **Latency** — end-to-end percentiles, from an element's entry at its source to its consumption at a sink. They are estimates from a fixed-bucket histogram, bounded by the latencies actually observed, and computed from the window's samples alone, so the warmup does not reach them.
- **Per-component latency** — each component's processing time per invocation.
- **Resources** — buffers allocated, the share of them a buffer pool served rather than the system allocator (`n/a` when nothing was allocated), and buffer copies.
- **Scheduling** — backpressure activations, elements discarded by full queues, and each stream connection's peak queue depth against the capacity it was configured with. A peak is a high-water mark, which cannot be split at the end of the warmup, so it covers the whole run.

Nothing is reported that the runtime does not measure: there is no peak-memory or scheduler-wakeup figure.

A benchmark assumes a source that keeps producing. If the flow finishes on its own during the warmup — which every example and the scaffolded project does, in milliseconds — the report covers the whole run rather than the empty window that would otherwise follow it. If it finishes during the measurement window, the window ends there. Either way a warning says so, and the saved report carries the same text as `completion_note`. To benchmark under sustained load, use a source that does not terminate.

Reports are written to `.torvyn/bench/<timestamp>.json`.

A benchmark of a flow that failed is not a benchmark. The figures are still reported — they say how far it got — but the command names the failure and exits non-zero rather than presenting them as a measurement. That includes a flow that ran for the whole window and failed as the benchmark stopped it, because a sink could not flush: its figures stand, and the report says so.

**Exit codes:** 0 (benchmark completed), 1 (the flow failed, or the pipeline could not be started), 3 (regression detected when comparing)

### `torvyn pack`

Package a compiled component as an OCI-compatible artifact.

```
torvyn pack [OPTIONS]

Options:
  --manifest <PATH>       Path to Torvyn.toml
  --component <NAME>      Specific component to pack (default: all)
  --output <PATH>         Output artifact path (default: .torvyn/artifacts/)
  --tag <TAG>             OCI tag (default: derived from manifest version)
  --include-source        No effect: WIT contracts are always included
  --sign                  Sign artifact (requires signing key configuration)
```

Collects each component's compiled `.wasm` binary from `.torvyn/build/`, its WIT contracts, and an artifact manifest derived from `Torvyn.toml`, and writes a gzip-compressed tar to `.torvyn/artifacts/<name>-<version>.torvyn`. Every layer carries its SHA-256 digest, and an in-toto provenance record names the build tool that produced the binary.

The capabilities recorded in the artifact manifest are the union of the `[security.grants]` entries for the flow nodes that run the component, so an artifact declares what it will need wherever it is deployed.

Every selected component must be built first. If any is not, `pack` names all of them and writes nothing.

`--sign` is accepted but not yet implemented: the artifact is packed unsigned and the command warns. `--include-source` is likewise a no-op — an artifact always carries the component's WIT contracts, since a contract-first runtime cannot verify a component without them.

**Exit codes:** 0 (packed), 1 (a component is unbuilt, or packaging failed), 2 (manifest or contract error)

### `torvyn publish`

Publish a packaged artifact to an OCI registry.

```
torvyn publish [OPTIONS]

Options:
  --artifact <PATH>       Path to packed artifact
  --registry <URL>        Target registry URL
  --tag <TAG>             NOT IMPLEMENTED — refused; pack with the tag instead
  --dry-run               Validate without pushing
  --force                 NOT IMPLEMENTED — refused
```

With no `--artifact`, publishes the most recently modified artifact in `.torvyn/artifacts/`.

Only a local directory registry is implemented — `--registry local:<dir>`, defaulting to `local:.torvyn/registry`. The artifact is copied there and read back to confirm it arrived intact. A remote registry URL fails with an explanation rather than reporting a push that did not happen.

The reported digest is the SHA-256 of the artifact's bytes, so it can be checked against `sha256sum`. `--dry-run` reports the same digest a real publish would.

**Exit codes:** 0 (published), 1 (remote registry unsupported, or the artifact could not be published), 2 (artifact not found)

### `torvyn inspect`

Display metadata about a compiled component or packaged artifact.

```
torvyn inspect <TARGET> [OPTIONS]

Arguments:
  <TARGET>                Path to .wasm file, OCI artifact, or registry reference

Options:
  --show <SECTION>        all (default) only; every other section refused
```

Imports and exports are read from the binary's Component Model type section, so they are what the component declares rather than what a manifest claims about it. Interfaces appear under their fully-qualified WIT name, for example `torvyn:streaming/source@0.1.0`. A bare `.wasm` has no manifest, so its version reads `unknown` and only what the binary itself carries is reported.

**Exit codes:** 0 (success), 1 (target not found or invalid)

### `torvyn doctor`

Check the developer's environment for required tools and common misconfigurations.

```
torvyn doctor [OPTIONS]

Options:
  --fix                   Attempt to fix common issues automatically
```

Checks: Torvyn CLI version, Rust toolchain and `wasm32-wasip2` target, `cargo-component`, `wasm-tools`, `wasmtime` (optional), project structure, WIT dependencies, registry connectivity.

A tool counts as present only if it runs *and* exits zero; a binary on `PATH` that fails to execute is reported as a failure, not as found.

**Exit codes:** 0 (all checks passed), 1 (issues found)

## Environment Variables

| Variable | Description | Default |
|----------|-------------|---------|
| `TORVYN_LOG` | Log filter (e.g., `info`, `torvyn_reactor=debug`) | `info` |
| `TORVYN_HOME` | Torvyn global config and cache directory | `~/.config/torvyn/` |
| `TORVYN_RUNTIME_WORKER_THREADS` | Number of Tokio worker threads | CPU count |
| `TORVYN_RUNTIME_MAX_MEMORY_PER_COMPONENT` | Memory limit per component | `64MiB` |
| `TORVYN_OBSERVABILITY_LEVEL` | Observability level: off, production, diagnostic | `production` |
| `TORVYN_STATE_DIR` | Runtime state directory (inspection socket) | `$XDG_RUNTIME_DIR/torvyn/` |
| `NO_COLOR` | Disable terminal color output | unset |

Environment variables follow the pattern `TORVYN_` + uppercase section + `_` + uppercase key. Example: `runtime.worker_threads` → `TORVYN_RUNTIME_WORKER_THREADS`.

## Exit Codes

| Code | Meaning |
|------|---------|
| 0 | Success |
| 1 | General error (validation, compilation, runtime failure) |
| 2 | Missing input or prerequisite |
| 3 | Regression detected (bench comparison) or publish conflict |
| 130 | Interrupted (Ctrl+C / SIGINT) |
| 143 | SIGTERM arrived while `torvyn run` was already stopping its flow, and cut that short |

All commands produce structured JSON output with `--format json`, including an `exit_code` field, an `errors` array, and command-specific result fields.
