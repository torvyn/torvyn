# Quickstart

This tutorial walks you through the complete Torvyn developer workflow in about ten minutes. You will scaffold a project, explore its structure, build it, run it, trace its execution, benchmark it, and package it.

**Prerequisites:** A working Torvyn installation. If you have not installed Torvyn yet, follow the [Installation Guide](installation.md) first.

**Time required:** 10 minutes.

```mermaid
graph LR
    S1["1. Init<br/><small>torvyn init</small>"]
    S2["2. Check<br/><small>torvyn check</small>"]
    S3["3. Build<br/><small>cargo component<br/>build</small>"]
    S4["4. Run<br/><small>torvyn run</small>"]
    S5["5. Trace<br/><small>torvyn trace</small>"]
    S6["6. Bench<br/><small>torvyn bench</small>"]
    S7["7. Pack<br/><small>torvyn pack</small>"]

    S1 --> S2 --> S3 --> S4 --> S5 --> S6 --> S7

    style S1 fill:#2563EB,stroke:#1D4ED8,color:#fff
    style S2 fill:#7C3AED,stroke:#6D28D9,color:#fff
    style S3 fill:#7C3AED,stroke:#6D28D9,color:#fff
    style S4 fill:#059669,stroke:#047857,color:#fff
    style S5 fill:#D97706,stroke:#B45309,color:#fff
    style S6 fill:#D97706,stroke:#B45309,color:#fff
    style S7 fill:#059669,stroke:#047857,color:#fff
```

## Step 1: Create a New Project

Use `torvyn init` to scaffold a new project. The `--template transform` flag creates a stateless transform — the simplest useful Torvyn component — along with an example source and sink, so the pipeline runs the moment it is built.

```bash
torvyn init my-transform --template transform
```

Expected output:

```
  [ok] Created project "my-transform" with template "transform"

  my-transform
  ├── Torvyn.toml
  ├── Cargo.toml
  ├── src/lib.rs
  ├── wit/torvyn-streaming/…
  ├── .gitignore
  ├── README.md
  ├── components/source/…
  └── components/sink/…

  Next steps:
    cd my-transform
    torvyn check              # Validate contracts and manifest
    torvyn build              # Compile every component to WebAssembly
    torvyn run                # Run the pipeline and see its output
```

A flow needs a source and a sink, and a transform is neither: on its own it has nothing to read from and nowhere to write to. The two example components under `components/` supply both ends. Your component is the one at the project root — `src/lib.rs` — and it is the only file you need to edit. When you have real components for the ends, point `[flow.main]` in `Torvyn.toml` at them and delete the examples.

Move into the project directory:

```bash
cd my-transform
```

## Step 2: Explore the Project Structure

The files at the project root are your component. Each serves a specific role:

**`Torvyn.toml`** — The project manifest. This is the central configuration file that identifies the project, declares its components, and defines pipeline topology.

```toml
[torvyn]
name = "my-transform"
version = "0.1.0"
contract_version = "0.1.0"

[[component]]
name = "my-transform"
path = "."
language = "rust"
```

The `[torvyn]` table declares the project name and version. The `contract_version` field indicates which version of the Torvyn streaming contracts this component targets. The `[[component]]` array declares one component, rooted at the current directory, written in Rust.

**`Cargo.toml`** — Standard Rust project manifest. The key detail is `crate-type = ["cdylib"]`, which tells the compiler to produce a WebAssembly module rather than a native binary.

**`wit/world.wit`** — The WIT (WebAssembly Interface Type) contract for this component. This file is explored in the next step.

**`src/lib.rs`** — The component implementation. This is where your logic lives.

**`.gitignore`** — Ignores build artifacts (`target/`, `.torvyn/`, `*.wasm`).

## Step 3: Read the WIT Contract

Open `wit/world.wit`:

```wit
package my-transform:component;

world my-transform {
    import torvyn:streaming/types@0.1.0;
    import torvyn:resources/buffer-ops@0.1.0;
    export torvyn:streaming/processor@0.1.0;
}
```

This contract says three things:

1. **This component imports `torvyn:streaming/types`** — it uses the core Torvyn types: buffers, stream elements, element metadata, and error types. These are host-managed resources, meaning the Torvyn runtime provides them and the component interacts through opaque handles.

2. **This component imports `torvyn:resources/buffer-ops`** — it can allocate new buffers through the host's buffer allocator. The host manages buffer pooling and tracks every allocation for observability.

3. **This component exports `torvyn:streaming/processor`** — it implements the `process` function, which receives a stream element and produces either a new output element or a drop signal.

In Torvyn, the WIT contract is the center of the design. It defines what a component can do, what it requires, and how it interacts with the runtime. Contracts are checked statically before any code runs.

## Step 4: Look at the Implementation

Open `src/lib.rs`:

```rust
wit_bindgen::generate!({
    world: "my-transform",
    path: "wit",
});

use exports::torvyn::streaming::processor::{Guest, ProcessResult};
use torvyn::streaming::types::{StreamElement, ProcessError};

struct MyTransform;

impl Guest for MyTransform {
    fn process(input: StreamElement) -> Result<ProcessResult, ProcessError> {
        // Pass-through: emit the input unchanged
        Ok(ProcessResult::Emit(input))
    }
}

export!(MyTransform);
```

The `wit_bindgen::generate!` macro reads the WIT contract and generates Rust types and traits that correspond to the imported and exported interfaces. Your component implements the `Guest` trait, which requires a `process` function.

The generated template is a pass-through: it reads each element's payload, copies it into a freshly allocated buffer, and emits that. The copy is not ceremony — the incoming payload is *borrowed* for the duration of the call and the host reclaims it afterwards, so an emitted element must own its buffer. In a real component you would transform the data on the way through rather than copying it verbatim.

The `StreamElement` that arrives in `process` contains:

- `input.meta` — element metadata: a monotonic sequence number, a wall-clock timestamp, and a content type string.
- `input.payload` — a borrowed handle to an immutable buffer in host memory. You can read its contents with `input.payload.read(offset, len)` or `input.payload.read_all()`.
- `input.context` — a borrowed handle to the flow context, providing trace IDs and deadline information.

## Step 5: Validate the Project

Before compiling, run `torvyn check` to validate the project structure, manifest, and contracts:

```bash
torvyn check
```

Expected output:

```
  ✓ Manifest valid (Torvyn.toml)
  ✓ Contracts valid (1 interface file)
  ✓ Component "my-transform" declared correctly

  All checks passed.
```

`torvyn check` performs static analysis only — it does not compile or execute anything. It catches manifest errors, malformed WIT files, undeclared dependencies, and version mismatches before you spend time building.

If there are problems, `torvyn check` provides precise diagnostic messages with file paths, line numbers, and suggested fixes, following the same ergonomic principles as the Rust compiler's error output.

## Step 6: Build the Component

Compile the component to a WebAssembly module:

```bash
cargo component build --target wasm32-wasip2
```

Expected output:

```
   Compiling my-transform v0.1.0 (/path/to/my-transform)
    Finished `dev` profile [unoptimized + debuginfo] target(s) in X.XXs
```

The compiled component is at `target/wasm32-wasip2/debug/my_transform.wasm`.

> **Note:** `cargo component build` wraps the standard `cargo build` with additional steps to produce a WebAssembly component (not just a core module). The component embeds its WIT interface metadata, which the Torvyn runtime uses for contract validation at load time.

## Step 7: Run the Component

To run a component, you need a pipeline definition. For a single transform component, create a minimal pipeline by adding flow configuration to your `Torvyn.toml`. Append the following:

```toml
[flow.main]
description = "Pass-through transform with built-in test source"

[flow.main.nodes.transform]
component = "file://./target/wasm32-wasip2/debug/my_transform.wasm"
interface = "torvyn:streaming/processor"
```

Now run the pipeline:

```bash
torvyn run
```

Expected output:

```
▶ Running flow "main"

Hello, Torvyn! (1)
Hello, Torvyn! (2)
Hello, Torvyn! (3)
...
Hello, Torvyn! (998)
Hello, Torvyn! (999)
Hello, Torvyn! (1000)

  ── Summary ──────────────
  Duration:  8.7ms
  Elements:  1000
  Delivered:  1000
  Throughput:  114841 elem/s
  Errors:  0
  Flow state:  Completed
```

`torvyn run` loads the compiled components into the Torvyn host runtime, instantiates each inside a WebAssembly sandbox, and drives data from the example source (which generates numbered greeting messages) through your transform to the sink. The source produces 1,000 elements and then completes, and the flow completes with it.

`Elements` counts what the source produced — each element once, however many stages it passes through — and `Delivered` counts what the sink consumed. They differ when a processor filters elements out, when a flow stops with elements still in flight, and when a fan-out delivers each element to several sinks. `Throughput` is elements over the run's duration.

## Step 8: Trace the Execution

`torvyn trace` runs the same pipeline with full diagnostic tracing enabled. It shows you exactly what happens to each element as it flows through the pipeline:

```bash
torvyn trace --limit 3
```

Expected output:

```
▶ Tracing flow "main" (limit: 3 elements)

  elem-0  ┬─ source         pull     4.2µs
          ├─ transform      process  1.8µs  B001 (19B, borrowed)
          └─ sink           push     0.9µs
          total: 6.9µs

  elem-1  ┬─ source         pull     2.1µs
          ├─ transform      process  1.5µs  B002 (19B, borrowed)
          └─ sink           push     0.8µs
          total: 4.4µs

  elem-2  ┬─ source         pull     2.0µs
          ├─ transform      process  1.4µs  B003 (19B, borrowed)
          └─ sink           push     0.7µs
          total: 4.1µs

  ── Trace Summary ────────
  Elements traced:  3
  Avg latency:      5.1µs (p50: 4.4µs, p99: 6.9µs)
  Copies:           0
  Buffer reuse:     0%
  Backpressure:     0 events
```

Each trace entry shows the component name, the operation it performed, the wall-clock duration, and (when relevant) which buffer was accessed and how. This is one of Torvyn's design priorities: making performance and data flow visible rather than opaque.

The "Copies: 0" line confirms that this pass-through transform did not trigger any buffer copies — the element's buffer handle was borrowed, not copied. The resource manager tracks every copy, and `torvyn trace` reports the total.

## Step 9: Benchmark the Pipeline

`torvyn bench` runs the pipeline under sustained load and produces a performance report:

```bash
torvyn bench --duration 5s
```

Expected output:

```
▶ Benchmarking flow "main" (warmup: 2s, duration: 5s)

  ── Throughput ───────────
  Measured over:  7.0ms
  Elements/s:  143678
  Delivered/s:  143678
  Copied/s:  10.9 MiB

  ── Latency (µs) ─────────
  p50:  4.0
  p90:  7.4
  p95:  8.8
  p99:  9.9
  p999:  88.0
  max:  88.0

  ── Per-Component Latency (µs, p50) ──
  sink:  3.6
  source:  1.8
  transform:  1.8

  ── Resources ────────────
  Buffer allocs:  2000
  Pool reuse rate:  100.0%
  Total copies:  4000

  ── Scheduling ───────────
  Backpressure events:  0

  ── Queue Peaks (whole run) ──
  source → transform:  1 / 64
  transform → sink:  1 / 64

  Result saved to: ./.torvyn/bench/2026-12-15T12-54-14.json
warning: Flow "main" completed during warmup, after 7.0ms. It has a finite source, so there was no sustained load to measure; the report covers the whole run. Use `--warmup 0s` to drop the warmup, or benchmark a flow whose source does not terminate.
```

The benchmark report includes latency percentiles (not just averages — tail latency matters), per-component processing time, buffer allocations and copy counts, and each queue's peak depth against its capacity. Every figure covers the measurement window, after the warmup: counters and latency percentiles alike. The one exception is a queue's peak, a high-water mark that cannot be split at the end of the warmup, so it covers the whole run.

The pipeline built here has a finite source: it emits its elements and completes, in well under the warmup period. `torvyn bench` detects that, ends both phases at the point the flow finishes, and reports the run that actually happened rather than the empty window that would otherwise follow it — which is what the warning says. Benchmarking under sustained load needs a source that does not terminate.

> **Note:** The numbers shown above come from a single run on one development machine. Yours depend on your hardware, the complexity of your component logic, and the data being processed — run the same benchmark several times and compare.

## Step 10: Package the Component

`torvyn pack` packages your compiled component as an OCI-compatible artifact for distribution:

```bash
torvyn pack
```

Expected output:

```
▶ Packing my-transform
[ok] Packed my-transform:0.1.0
    Artifact:  ./.torvyn/artifacts/my-transform-0.1.0.torvyn
    Size:  35.2 KiB
    Digest:  sha256:8d33b8bb5f1ce734d9264d2ddd1ce657d88fd8b66da1b1082d4a0fe38fe5d44c
    Torvyn.toml:  sha256:4238150f68bb602e433c057165b2d48764279f6d37958837d158aabc15be1e1a
    component.wasm:  sha256:c31f43967dd5be13de02cd6b3b914464a982fbe6634af1a611fb044656a194e3
    provenance.json:  sha256:adc3580d4edf816724b6c21b0cfc70232351476b65117942ce372dc440c7ec83
    wit/torvyn-streaming/lifecycle.wit:  sha256:63813802b981fbeb401b87d1a4e71f348947b39f113bd4fb1084050820ef3b89
    ...

  Packed 1 artifact(s) into ./.torvyn/artifacts.
```

The artifact is a gzip-compressed tar containing the compiled WebAssembly component, an artifact manifest derived from `Torvyn.toml`, the WIT contract definitions, and an in-toto provenance record naming the tool that built the binary. Every file it carries has a recorded SHA-256 digest, so any of them can be verified independently.

Components must be built before they can be packed — `pack` reads `.torvyn/build/<name>.wasm`, which is where `torvyn build` writes.

You can read an artifact back with `torvyn inspect`:

```bash
torvyn inspect .torvyn/artifacts/my-transform-0.1.0.torvyn
```

```
  Component:  my-transform
  Version:  0.1.0
  Size:  81.7 KiB (Wasm), 35.2 KiB (packaged)

  Exports:
    torvyn:streaming/processor@0.1.0
    torvyn:streaming/lifecycle@0.1.0

  Imports:
    torvyn:streaming/types@0.1.0
    ...
```

The interfaces come from the component binary's own type section, not from the manifest — so this is what the component genuinely declares.

This artifact can be pushed to a Torvyn-compatible OCI registry with `torvyn publish`, shared with other teams, or deployed to production environments. Registry support is currently limited to a local directory (`--registry local:<dir>`); the digest `publish` reports is the artifact's SHA-256 and can be checked with `sha256sum`.

## What You Have Built

In ten minutes you have:

1. **Scaffolded** a Torvyn project with a typed WIT contract and a working implementation.
2. **Validated** the project structure and contracts statically.
3. **Compiled** Rust to a WebAssembly component.
4. **Executed** the component inside the sandboxed Torvyn runtime.
5. **Traced** element-level flow to see exactly where time was spent and how buffers were used.
6. **Benchmarked** the pipeline with latency percentiles, throughput, and resource accounting.
7. **Packaged** the component as a distributable artifact.

This is the full Torvyn workflow: **contract → build → validate → run → trace → benchmark → package**.

## Next Steps

- [Your First Pipeline](your-first-pipeline.md) — build a multi-component pipeline with a source, processor, and sink from scratch.
- [Token Streaming Pipeline](../tutorials/token-streaming-pipeline.md) — build an AI token streaming pipeline with filtering and backpressure.
- [Architecture Guide](../concepts/architecture.md) — understand how the Torvyn host runtime, reactor, and resource manager work together.
- [WIT Contract Reference](../reference/wit-contracts.md) — full reference for all Torvyn WIT interfaces.
