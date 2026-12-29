# Backpressure

## What Is Backpressure and Why It Matters

Backpressure is the mechanism by which a slow consumer tells a fast producer to slow down. In any streaming system where stages process data at different speeds, backpressure prevents unbounded queue growth, memory exhaustion, and cascading failures.

Without backpressure, a producer that outpaces its consumer fills an ever-growing queue until the system runs out of memory. With backpressure, the queue has a bounded capacity, and when that capacity is reached, the producer is suspended until the consumer catches up. Memory usage becomes deterministic and bounded.

In Torvyn, backpressure is not optional. It is built into the stream semantics and the reactor's scheduling model. Every stream connection between components has a bounded queue, and the runtime enforces it automatically — components do not need to implement backpressure logic themselves. A sink can also ask for it explicitly, by answering a push with `pause` (see [When a Sink Asks to Pause](#when-a-sink-asks-to-pause)).

## How Torvyn Implements Backpressure

Torvyn uses a credit-based demand model, inspired by the Reactive Streams specification's `request(n)` pattern and TCP's sliding window. Each stream maintains a demand counter: the number of elements the consumer is willing to accept.

When a consumer processes an element, it replenishes one demand credit. When a producer enqueues an element, it consumes one demand credit. A producer with zero demand credits must not produce — this is the backpressure trigger.

When a flow starts, the reactor grants each stream an initial demand equal to the stream's queue capacity. This allows the pipeline to fill up without waiting for explicit demand signals, avoiding a cold-start latency penalty.

Demand propagation follows the pipeline graph from consumer to producer. In a multi-stage pipeline (A → B → C → D), if D (the sink) cannot take more, the backpressure cascades through the entire pipeline: queue C→D fills, C is suspended, queue B→C fills, B is suspended, queue A→B fills, A (the source) is suspended. The entire pipeline is now backpressured, with bounded queue depths at every stage.

A stage that is merely slow does not fill its queue. A flow's driver runs one stage at a time and runs a consumer whenever it has input, so the stages upstream of a slow sink simply run at its pace, one element at a time. Queues fill when a consumer cannot be run — when a sink has [asked to pause](#when-a-sink-asks-to-pause), or when the queue after it is itself full.

### Backpressure State Machine

The following diagram shows the backpressure state transitions for a single stream:

```mermaid
stateDiagram-v2
    [*] --> Normal: Flow starts — initial demand granted
    Normal --> HighWatermark: Queue reaches capacity
    HighWatermark --> Paused: Producer suspended

    Paused --> LowWatermark: Consumer drains below low watermark
    LowWatermark --> Normal: Producer resumed — demand replenished

    Normal --> Normal: Elements flowing — demand available

    note right of Normal
        Producer has demand credits.
        Elements flow freely.
    end note

    note right of HighWatermark
        Queue at capacity.
        BackpressureEvent::Triggered emitted.
    end note

    note left of Paused
        Producer not scheduled.
        Consumer draining queue.
    end note

    note left of LowWatermark
        Queue below low watermark.
        BackpressureEvent::Relieved emitted.
    end note
```

### Demand Propagation in Multi-Stage Pipelines

In a multi-stage pipeline, backpressure cascades upstream through the entire graph:

```mermaid
graph LR
    A["Source"] -->|"Queue A→B"| B["Processor 1"]
    B -->|"Queue B→C"| C["Processor 2"]
    C -->|"Queue C→D"| D["Sink"]

    style D fill:#E04E2D,stroke:#c0412a,color:#fff
    style C fill:#CA8A04,stroke:#a87003,color:#fff
    style B fill:#CA8A04,stroke:#a87003,color:#fff
    style A fill:#CA8A04,stroke:#a87003,color:#fff
```

When the Sink (D) asks to pause: Queue C→D fills → C is suspended → Queue B→C fills → B is suspended → Queue A→B fills → Source (A) is suspended. The entire pipeline is backpressured with bounded queue depths at every stage.

### The High/Low Watermark Mechanism

Backpressure uses hysteresis to prevent rapid oscillation between pressured and unpressured states:

- **Backpressure activates** when the queue reaches capacity (the high watermark, effectively 100%).
- **Backpressure deactivates** when the queue drops below the low watermark (half its capacity).

Without this hysteresis, a system where the consumer is only slightly slower than the producer would oscillate between backpressured and normal on every single element. The watermark gap provides a stability band.

```mermaid
graph LR
    subgraph WatermarkBand["Queue Depth Over Time"]
        direction TB
        HW["High Watermark (100%) ── Backpressure activates"]
        Band["Hysteresis Band<br/><small>Producer remains paused<br/>while queue drains</small>"]
        LW["Low Watermark (50%) ── Backpressure deactivates"]
        Normal["Normal operation zone<br/><small>Producer has demand credits</small>"]
    end

    HW --- Band
    Band --- LW
    LW --- Normal

    style HW fill:#DC2626,stroke:#B91C1C,color:#fff
    style Band fill:#D97706,stroke:#B45309,color:#fff
    style LW fill:#2563EB,stroke:#1D4ED8,color:#fff
    style Normal fill:#16A34A,stroke:#15803D,color:#fff
```

The sequence of events during a backpressure episode:

1. The producer component returns a new element.
2. The flow driver attempts to enqueue the element into the downstream stream's queue.
3. The queue is at capacity. Backpressure is triggered.
4. An observability event is emitted: `BackpressureEvent::Triggered`.
5. The producer is no longer eligible for scheduling. The flow driver focuses on executing downstream stages to drain the queue.
6. When the consumer processes enough elements for the queue to drop below the low watermark, the stream exits backpressure.
7. An observability event is emitted: `BackpressureEvent::Relieved`.
8. The producer is eligible for scheduling again.

```mermaid
sequenceDiagram
    participant Prod as Producer
    participant Q as Stream Queue
    participant FD as Flow Driver
    participant Obs as Observability
    participant Cons as Consumer

    Prod->>Q: enqueue element
    Note over Q: Queue at capacity (high watermark)
    Q->>Obs: BackpressureEvent::Triggered
    Q-->>FD: backpressure active

    FD->>FD: Suspend producer scheduling

    loop Consumer drains queue
        FD->>Cons: invoke process/push
        Cons-->>FD: result
        FD->>Q: dequeue element
    end

    Note over Q: Queue below low watermark
    Q->>Obs: BackpressureEvent::Relieved
    Q-->>FD: backpressure relieved

    FD->>FD: Resume producer scheduling
    Prod->>Q: enqueue element
    Note over Q: Normal flow resumes
```

### Fan-Out and Fan-In Behavior

```mermaid
graph TD
    subgraph FanOut["Fan-Out: One Producer → Multiple Consumers"]
        direction LR
        P1["Producer<br/><small>effective demand =<br/>min(demand A, demand B)</small>"]
        P1 -->|"Stream A"| C1["Consumer A<br/><small>fast</small>"]
        P1 -->|"Stream B"| C2["Consumer B<br/><small>slow</small>"]
    end

    subgraph FanIn["Fan-In: Multiple Producers → One Consumer"]
        direction LR
        PA["Producer A"] -->|"Stream A<br/><small>independent demand</small>"| Merge["Consumer<br/><small>takes its inputs<br/>in rotation</small>"]
        PB["Producer B"] -->|"Stream B<br/><small>independent demand</small>"| Merge
    end

    style P1 fill:#2563EB,stroke:#1D4ED8,color:#fff
    style C1 fill:#16A34A,stroke:#15803D,color:#fff
    style C2 fill:#DC2626,stroke:#B91C1C,color:#fff
    style PA fill:#2563EB,stroke:#1D4ED8,color:#fff
    style PB fill:#2563EB,stroke:#1D4ED8,color:#fff
    style Merge fill:#7C3AED,stroke:#6D28D9,color:#fff
```

For fan-out topologies (one producer, multiple consumers), every element the producer emits is delivered to every downstream stream, so the producer runs only when all of them can accept an element: its effective demand is the minimum across its branches. The slowest branch sets the pace, and no branch's queue is ever overrun. A branch cannot pull ahead of the others by more than its queue depth. (A mode in which faster branches pull ahead independently is not implemented.)

A source feeding several streams is congested while any of them is. It receives one `pause` when the first of its streams becomes congested and one `ready` when the last drains, rather than a signal per stream.

For fan-in topologies (multiple producers, one consumer), each upstream stream maintains independent demand. A consumer with several inputs takes them in rotation, and when more than one source is ready to be pulled they are pulled in rotation too, so no branch waits on another for more than one element per competitor. Priority-based merging is not implemented.

## When a Sink Asks to Pause

A sink answers every `push` with `ready` or `pause`. Both mean the element was accepted; `pause` adds that the sink wants no more for now — because, say, the system it writes to is pushing back on it, or it is busy flushing a batch.

The flow driver honours `pause` by delivering nothing more to that sink for a while:

- The first `pause` holds the sink back for 1 ms.
- Each further `pause` in a row doubles the wait, up to 1 s.
- A `ready` answer resets the next wait to 1 ms.

These are minimums: the runtime's timers tick in milliseconds, so a wait can run a little long.

While the sink is held back, elements bound for it wait in its input queue. Once that queue is full, the backpressure described above takes over: the stage feeding the sink is no longer scheduled, and if the pause lasts long enough the queues upstream fill in turn and the source is told `pause` through `notify-backpressure`. A paused sink slows its pipeline exactly as a slow sink would, and nothing is dropped. In a fan-out, the producer waits for a paused branch as it waits for a slow one.

The contract gives a sink no way to announce that it is ready again other than answering a later `push` with `ready`. That is why the wait is timed: the driver offers the sink another element when the wait ends, soon enough to recover quickly from a brief pause, and less and less often while the sink stays paused.

A pause does not hold up the end of a flow. If nothing is left in a paused sink's stream, the flow finishes and the sink is completed at once. If the flow is stopped — `torvyn run --timeout`, Ctrl+C, SIGTERM — while a sink is paused, what is already queued for the sink is delivered once the pause ends, provided that is within the drain timeout (5 s). Anything still queued then is discarded, and the flow ends `Failed`, saying how many elements were lost.

The waits cannot be set in `Torvyn.toml`. A flow built directly through the reactor API sets them with `FlowConfig::sink_pause`.

## Configuring Queues

Every queue holds 64 elements unless its edge sets `queue_depth`:

```toml
[[flow.main.edges]]
from = { node = "transform", port = "output" }
to = { node = "sink", port = "input" }
queue_depth = 256
```

A full queue blocks the stage feeding it, and backpressure is released once the queue has drained to half its capacity.

> **Parsed, not yet applied.** The configuration schema also accepts a queue-full policy, `backpressure_policy` — `block-producer`, `drop-oldest`, `drop-newest` or `error` — under `[runtime.backpressure]` and on an edge (`backpressure = { backpressure_policy = "drop-oldest" }`), and a default queue depth, `default_queue_depth`, under `[runtime.backpressure]` and `[flow.<name>]`. The runtime does not act on these yet: every full queue blocks its producer whatever its policy, and a queue's depth is its edge's `queue_depth` or 64. The low watermark is fixed at half the capacity.

## Observing Backpressure in Production

Torvyn exposes several metrics and diagnostic tools for understanding backpressure behavior:

**Per-stream metrics:**
- `stream.backpressure.events` — Total number of backpressure episodes on this stream.
- `stream.backpressure.duration_ns` — Total time spent in backpressure.
- `stream.queue.current_depth` — Current queue depth (a gauge).
- `stream.queue.peak_depth` — Maximum queue depth observed.

**In `torvyn bench` reports:** The scheduling section shows the backpressure events in the measurement window, and each stream's peak queue depth against its capacity over the whole run. A pipeline with zero backpressure events under sustained load typically means the source is slower than the pipeline's processing capacity. Frequent backpressure events indicate a consumer bottleneck.

**In `torvyn trace` output:** With `--show-backpressure`, trace output highlights backpressure events inline with element processing, showing which stream triggered, how long the producer was suspended, and how many elements were drained before the pressure was relieved.

## Common Backpressure Patterns and Anti-Patterns

**Pattern: End-to-end bounded memory.** Because a full queue blocks its producer, total pipeline memory is bounded: `Σ(queue_capacity × max_element_size)` over all streams.

**Pattern: A sink that knows it is falling behind.** A sink writing to a system that signals overload — a rate-limited API, a database applying its own backpressure — can answer `pause` while that lasts, instead of blocking inside `push`. Blocking ties up the flow's task for as long as the sink waits, and a `push` that outlasts the component invocation timeout fails the flow; a `pause` returns at once, and the backpressure that follows holds the pipeline back.

**Pattern: Backpressure-driven autoscaling.** Monitor `stream.backpressure.duration_ns` over time. Sustained backpressure on a specific stream indicates that the downstream component is the bottleneck. This metric can drive operational decisions about resource allocation.

**Anti-pattern: Unbounded queues.** Setting `queue_depth` to an extremely large value (e.g., 1,000,000) effectively disables backpressure and returns to the failure mode of unbounded queue growth. If you find yourself setting very large queue depths, reconsider whether the pipeline topology or component performance should be addressed instead.

**Anti-pattern: Ignoring backpressure metrics.** Backpressure events are not errors — they are a healthy signal that the system is self-regulating. However, persistent backpressure indicates a capacity imbalance. Monitor and investigate pipelines where backpressure events are sustained.
