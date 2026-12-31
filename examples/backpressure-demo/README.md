# Backpressure Demo

A fast source producing 1,000 elements, connected to a sink that writes in batches and asks the runtime to pause while each batch is flushed. Demonstrates Torvyn's built-in backpressure: a sink's `pause` signal, bounded queues with high and low watermarks, and the signals a source receives.

## What It Demonstrates

- A sink answering `push` with `BackpressureSignal::Pause`
- The queue in front of a paused sink filling to its capacity
- Backpressure activating at the high watermark and releasing at the low watermark
- A source receiving `BackpressureSignal::Pause` and `BackpressureSignal::Ready` through `notify-backpressure`
- Observing backpressure with `torvyn bench` and `torvyn trace`

## Pipeline Topology

```
fast-source --> [queue of 16] --> slow-sink
```

## How It Works

The sink accepts elements into a batch of 100. When a batch is full it flushes it and answers that `push` with `pause` rather than `ready`. The element is accepted either way; `pause` asks the runtime to hold back the next one.

1. **The sink pauses.** The runtime delivers nothing to it for a short backoff (1 ms after a `ready`, doubling with each consecutive `pause`).
2. **The queue fills.** The source keeps being pulled, and its elements wait in the queue in front of the sink: 16 of them, the queue's capacity.
3. **Backpressure activates.** With the queue full, the runtime stops pulling the source and tells it `pause` through `notify-backpressure`. The source has produced 116 elements by then: 100 delivered and 16 queued.
4. **The sink resumes.** When the backoff ends, the sink is offered the queued elements again.
5. **Backpressure releases.** Once the queue drains to its low watermark (half its capacity, 8 elements), the runtime tells the source `ready` and pulls it again.

The cycle repeats for every batch. Nothing is dropped, and the queue never holds more than 16 elements.

A source that generates its data inside `pull`, like this one, needs to do nothing with the signal: the runtime does not call `pull` while the source is paused. The signal exists for a source holding an external subscription — a socket, a broker consumer — which should stop reading from it on `pause` and start again on `ready`. This source only prints what it receives.

## Prerequisites

- Rust toolchain (1.91+)
- `wasm32-wasip2` target: `rustup target add wasm32-wasip2`
- `cargo-component`: `cargo install cargo-component`
- Torvyn CLI: `cargo install torvyn-cli`

## Build

```bash
make build
```

## Run

```bash
make run
```

Each batch prints one line from the sink and two from the source:

```
[slow-sink] batch 1 flushed, up to element-99: pausing
[fast-source] paused after 116 elements
[fast-source] resumed
[slow-sink] batch 2 flushed, up to element-199: pausing
[fast-source] paused after 216 elements
[fast-source] resumed
...
[slow-sink] batch 10 flushed, up to element-999: pausing
[slow-sink] Stream complete.
[slow-sink] Processed 1000 elements in 10 batches.
```

The last batch's pause causes no backpressure: the source has nothing left to send. The full output of a run, including the summary, is in [`expected-output.txt`](expected-output.txt); durations and throughput depend on the machine.

## Observe Backpressure

`make bench` reports the backpressure events and how full each queue got:

```
  -- Scheduling ------------------------------------------------------------
  Backpressure events:  9

  -- Queue Peaks (whole run) ---------------------------------------------------
  source → sink:  16 / 16
```

`make trace` runs the flow with tracing; with `--show-backpressure` its summary includes each stream's backpressure:

```
  Backpressure:  9 events
  Stream 0:  9 backpressure event(s), peak queue depth 16, 21811.0µs stalled
```

For comparison, change the sink's `pause` to `ready` and rebuild: the queue then never holds more than one element, and there are no backpressure events. The runtime runs a sink as soon as it has input, so a sink slows its source down by taking time over each element, but its queue fills only when it asks to pause.

## Configuration

The queue between the two components holds 16 elements, set on the edge:

```toml
[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "sink", port = "input" }
queue_depth = 16
```

What happens when it fills is up to the manifest too. Add `backpressure = { backpressure_policy = "drop-oldest" }` to the edge, and the source is never paused: it runs to the end while the sink flushes, the queue keeps the newest 16 elements, and the summary says how many were dropped. No rebuild is needed.

The source's configuration is the number of elements to produce (`config = "1000"`), and the sink's is the batch size (`config = "100"`). Both nodes are granted `stdio:stdout` so that they can print.

## Learn More

- [Backpressure](../../docs/src/concepts/backpressure.md), including [what happens when a sink asks to pause](../../docs/src/concepts/backpressure.md#when-a-sink-asks-to-pause) and [when a queue is full](../../docs/src/concepts/backpressure.md#when-a-queue-is-full)
- [CLI Reference: `torvyn trace`](../../documents/cli-reference.md#torvyn-trace)
- [CLI Reference: `torvyn bench`](../../documents/cli-reference.md#torvyn-bench)
