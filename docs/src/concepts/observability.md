# Observability

Torvyn treats observability as a design primitive, not an afterthought. Every stream, resource handoff, queueing point, backpressure event, and failure is measurable. The goal is to make Torvyn the most introspectable streaming runtime available — not by volume of data emitted, but by the precision and actionability of the insights it provides.

## Torvyn's Three-Level Observability Model

The observability system supports three operational levels, configurable at startup and adjustable at runtime without restarting flows:

```mermaid
graph LR
    L0["Level 0: Off<br/><small>No collection<br/>Bare-metal benchmarks only</small>"]
    L1["Level 1: Production<br/><small>Counters, histograms, sampled traces<br/>&lt; 1% overhead</small>"]
    L2["Level 2: Diagnostic<br/><small>Per-element spans, copy records<br/>&lt; 5% overhead</small>"]

    L0 -->|"enable"| L1
    L1 -->|"escalate"| L2
    L2 -->|"de-escalate"| L1
    L1 -->|"disable"| L0

    style L0 fill:#6B7280,stroke:#4B5563,color:#fff
    style L1 fill:#2563EB,stroke:#1D4ED8,color:#fff
    style L2 fill:#D97706,stroke:#B45309,color:#fff
```

Level transitions are atomic and do not require restarting flows or pipelines.

### Level 0: Off

Nothing is collected. This level exists for bare-metal benchmarks that measure raw runtime overhead without any observability instrumentation. It is not recommended for any deployment other than performance characterization.

### Level 1: Production (default)

Flow-level counters, latency histograms, error counts, resource pool summaries, and trace context propagation with sampled span export. This level is designed to be always-on in every production deployment with negligible overhead.

**Target overhead:** < 1% throughput reduction, < 500 nanoseconds per element.

Sampling strategy at Production level:
- **Head-based sampling:** A configurable fraction of flows are fully traced (default: 1%). All invocations within a sampled flow produce spans.
- **Error-triggered sampling:** If any component returns an error, the entire flow's trace is promoted to full sampling, including retroactive span export from a ring buffer.
- **Tail-latency sampling:** If a flow's end-to-end latency exceeds a configurable threshold, it is promoted to full sampling.

This adaptive approach ensures that interesting traces (errors, slow flows) are always captured without incurring full tracing overhead on every element.

```mermaid
flowchart TD
    Elem["Incoming Element"] --> Sampled{"Head-based<br/>sample?<br/><small>(default 1%)</small>"}
    Sampled -->|"Yes"| Full["Full Trace"]
    Sampled -->|"No"| Ring["Record to Ring Buffer<br/><small>(lightweight)</small>"]
    Ring --> ErrCheck{"Error<br/>returned?"}
    ErrCheck -->|"Yes"| Promote1["Promote to Full Trace<br/><small>Retroactive span export</small>"]
    ErrCheck -->|"No"| LatCheck{"Tail latency<br/>exceeded?"}
    LatCheck -->|"Yes"| Promote2["Promote to Full Trace<br/><small>Retroactive span export</small>"]
    LatCheck -->|"No"| Discard["Discard Ring Buffer"]

    style Full fill:#16A34A,stroke:#15803D,color:#fff
    style Promote1 fill:#D97706,stroke:#B45309,color:#fff
    style Promote2 fill:#D97706,stroke:#B45309,color:#fff
    style Discard fill:#6B7280,stroke:#4B5563,color:#fff
    style Elem fill:#2563EB,stroke:#1D4ED8,color:#fff
```

### Level 2: Diagnostic

All of Production level, plus per-element span events, per-copy accounting records, per-backpressure event records, and queue depth snapshots. This level provides complete visibility into every data movement in the pipeline.

**Target overhead:** < 5% throughput reduction, < 2 microseconds per element.

Level transitions are atomic. Switching from Production to Diagnostic does not require restarting flows or pipelines. This means operators can escalate observability on a running system when investigating a problem.

## Tracing: How Trace Context Propagates Through Pipelines

Every flow in Torvyn carries a `TraceContext` containing a W3C Trace ID (128-bit), a current span ID (64-bit), a parent span ID, and trace flags. The host runtime creates a new span for each component invocation and updates the trace context automatically. Components do not need to implement trace propagation — it is invisible to them unless they choose to read the current trace ID for their own purposes.

The span hierarchy Torvyn generates:

```
flow:{flow_id}                              [Flow-level root span]
├── component:{component_id}:invoke:{seq}   [Per-invocation span]
│   ├── resource:transfer:{id}              [Diagnostic only]
│   └── resource:copy:{id}                  [Diagnostic only]
├── component:{component_id}:invoke:{seq+1}
│   └── ...
├── backpressure:{stream_id}                [Diagnostic only]
└── ...
```

When a pipeline ingests data from an external source (HTTP request, Kafka message), the source component can extract an incoming W3C `traceparent` header and pass it to the host. The flow's root span will then be parented to the external trace, enabling end-to-end distributed tracing across Torvyn and non-Torvyn services. Similarly, sink components can inject the current trace ID into outgoing messages.

```mermaid
sequenceDiagram
    participant Ext as External Service
    participant Src as Source Component
    participant Host as Torvyn Host
    participant Proc as Processor
    participant Sink as Sink Component
    participant Col as Observability Collector
    participant OTLP as OTLP Exporter

    Ext->>Src: Request with traceparent header
    Src->>Host: Pass incoming trace context
    Host->>Host: Create flow root span<br/>(parented to external trace)

    Host->>Src: invoke pull()
    Host->>Col: Span: component:source:invoke:0

    Host->>Proc: invoke process(borrow)
    Host->>Col: Span: component:processor:invoke:0
    Note over Col: Diagnostic: resource:transfer, resource:copy

    Host->>Sink: invoke push(borrow)
    Host->>Col: Span: component:sink:invoke:0
    Sink->>Ext: Outgoing message with traceparent

    Col->>OTLP: Export spans (batched, non-blocking)
```

Traces are exported via OTLP (OpenTelemetry Protocol), supporting gRPC, HTTP, stdout (JSON), file output, and in-process channels for CLI tool integration. Export runs in a dedicated background task and never blocks the hot path.

## Metrics: What Is Available and How to Access Them

Torvyn's metrics are pre-allocated at flow creation time and use direct struct field access on the hot path (no hash-map lookups, no dynamic registration). The export layer translates internal metric structures into Prometheus exposition format and OTLP metrics for external consumption.

**Per-flow metrics:** `flow.elements.total` (elements processed), `flow.elements.errors` (errors), `flow.latency` (end-to-end latency histogram), `flow.copies.total` (copy operations), `flow.copies.bytes` (bytes copied).

**Per-component metrics:** `component.invocations` (call count), `component.errors` (error count), `component.processing_time` (latency histogram per invocation), `component.fuel_consumed` (Wasm fuel if metering is enabled), `component.memory_current` (linear memory gauge).

**Per-stream metrics:** `stream.elements.transferred`, `stream.backpressure.events`, `stream.backpressure.duration_ns`, `stream.queue.current_depth`, `stream.queue.wait_time` (histogram).

**Resource pool metrics:** `pool.capacity`, `pool.available`, `pool.allocated`, `pool.returned`, `pool.fallback_count`, `pool.exhaustion_events`.

**System-level metrics:** `system.flows.active`, `system.components.active`, `system.memory.total`, `system.scheduler.wakeups`, `system.scheduler.idle_ns`.

Metrics are accessible through two mechanisms. **Pull (Prometheus):** The runtime inspection API serves a `/metrics` endpoint in Prometheus exposition format, scrapable by any Prometheus-compatible monitoring system. **Push (OTLP):** Metrics are batched and exported via OTLP at configurable intervals (default: 15 seconds).

```mermaid
graph TD
    subgraph HotPath["Hot Path (per-element)"]
        direction LR
        FD["Flow Driver"] -->|"direct struct<br/>field access"| PM["Pre-allocated<br/>Metric Structs"]
    end

    subgraph Export["Export Layer"]
        direction TB
        PM -->|"read"| Prom["/metrics endpoint<br/><small>Prometheus exposition format</small>"]
        PM -->|"batch &amp; serialize"| OTLP["OTLP Exporter<br/><small>gRPC / HTTP / stdout / file</small>"]
    end

    subgraph Consumers["External Systems"]
        direction TB
        Prom --> Grafana["Grafana"]
        OTLP --> Jaeger["Jaeger / Tempo"]
        OTLP --> CI["CI/CD Pipeline"]
    end

    style FD fill:#2563EB,stroke:#1D4ED8,color:#fff
    style PM fill:#7C3AED,stroke:#6D28D9,color:#fff
    style Prom fill:#059669,stroke:#047857,color:#fff
    style OTLP fill:#059669,stroke:#047857,color:#fff
    style Grafana fill:#475569,stroke:#334155,color:#fff
    style Jaeger fill:#475569,stroke:#334155,color:#fff
    style CI fill:#475569,stroke:#334155,color:#fff
```

## Benchmarking: How to Use `torvyn bench`

`torvyn bench` is a first-class tool for performance analysis. It runs a pipeline under sustained load and produces a structured report covering throughput, latency distribution, per-component breakdown, resource utilization, and scheduling behavior.

A benchmark report includes:
- Throughput: elements the sources produced per second, deliveries to sinks per second, and bytes copied per second.
- End-to-end latency percentiles (p50, p90, p95, p99, p999, max), from an element's entry at its source to its consumption at a sink.
- Per-component processing time (p50 and p99), showing which stage is slowest.
- Buffer allocations, the share of them a pool served, and copy counts.
- Backpressure events, and each stream's peak queue depth against its capacity.

Every figure covers the measurement window that follows the warmup, except the queue peaks: a high-water mark cannot be split at the end of the warmup, so they cover the whole run. The report contains only what the runtime measures — there is no memory or scheduler-wakeup figure.

Benchmark reports are written to `.torvyn/bench/<timestamp>.json`. Comparing two runs is left to you: `--compare` and `--baseline` are **not implemented** and the command refuses them rather than reporting a comparison it did not make.

## Integration with External Tools

**Grafana:** Import Torvyn's Prometheus metrics and build dashboards showing flow throughput, latency percentiles, queue depths, pool utilization, and backpressure activity over time.

**Jaeger / Tempo:** Point Torvyn's OTLP trace export to a Jaeger or Grafana Tempo endpoint. View per-element traces showing the path through each component, timing at each stage, and resource events. Error-promoted and tail-latency-promoted traces provide insight into the worst-performing flows.

**CI/CD integration:** `torvyn bench --format json` emits the whole report as one JSON document, and every run also writes `.torvyn/bench/<timestamp>.json`. Comparing against a baseline is not implemented — do not gate a pipeline on `--compare`, which is refused.

This repository gates its own benchmarks with `cargo run -p torvyn-benchmarks --bin check-thresholds`, which compares criterion's medians against the ceilings in `benches/thresholds.json` and fails on a regression. That is a working example of the shape a gate needs.

## Interpreting Benchmark Reports

A benchmark report is most useful when you know what to look for:

- **If p99 latency is much higher than p50:** Look for occasional backpressure events or garbage collection in component code. The per-component breakdown will show which stage introduces the tail.
- **If throughput is lower than expected:** Check each queue's peak depth against its capacity. A queue that filled up has its bottleneck downstream. If the queues stayed shallow but throughput is low, the bottleneck is the source or the scheduler yield frequency.
- **If copy count is high:** Compare it with the copies the components' payload reads and writes account for, and investigate whether any component is reading payload unnecessarily (a filter that reads the full payload when metadata-only filtering would suffice).
- **If the pool reuse rate is low:** Allocations are falling back to the system allocator because the pool for their size was empty. The buffer pool is undersized for the workload; increase its sizes.
