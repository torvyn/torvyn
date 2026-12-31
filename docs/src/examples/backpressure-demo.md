# Backpressure Demo

## What It Demonstrates

A fast source producing 1,000 elements, connected to a sink that writes in batches and asks the runtime to pause while each batch is flushed. Demonstrates Torvyn's built-in backpressure: a sink's `pause` signal, bounded queues with high and low watermarks, and the signals a source receives.

## Concepts Covered

- A sink answering `push` with `BackpressureSignal::Pause` ([When a Sink Asks to Pause](../concepts/backpressure.md#when-a-sink-asks-to-pause))
- The queue in front of a paused sink filling to its capacity, set with the edge's `queue_depth`
- Backpressure activating when a queue is full, and releasing at the low watermark — half the capacity
- A source receiving `BackpressureSignal::Pause` and `BackpressureSignal::Ready` through `notify-backpressure`
- Observing backpressure with `torvyn bench` and `torvyn trace`

## How It Works

The sink accepts elements into a batch of 100. When a batch is full it flushes it and answers that `push` with `pause` rather than `ready`. The element is accepted either way; `pause` asks the runtime to hold back the next one.

1. **The sink pauses.** The runtime delivers nothing to it for a short backoff: 1 ms after a `ready`, doubling with each consecutive `pause`.
2. **The queue fills.** The source keeps being pulled, and its elements wait in the queue in front of the sink: 16 of them, the queue's capacity.
3. **Backpressure activates.** With the queue full, the runtime stops pulling the source and tells it `pause`. The source has produced 116 elements by then: 100 delivered and 16 queued.
4. **The sink resumes.** When the backoff ends, the sink is offered the queued elements again.
5. **Backpressure releases.** Once the queue drains to 8 elements, the runtime tells the source `ready` and pulls it again.

The cycle repeats for every batch. Nothing is dropped, and the queue never holds more than 16 elements.

## Source Component: `fast-source`

A source that generates its data inside `pull` needs to do nothing with the signal: the runtime does not call `pull` while the source is paused. The signal exists for a source holding an external subscription, which should stop reading from it on `pause` and start again on `ready`. This source only prints what it receives.

**`components/fast-source/src/lib.rs`**

```rust
//! Fast source -- produces elements as quickly as possible.
//! Emits 1,000 numbered elements, and reports the backpressure signals the
//! runtime sends it.

wit_bindgen::generate!({
    world: "data-source",
    path: "../../wit/torvyn-streaming",
});

use exports::torvyn::streaming::lifecycle::Guest as LifecycleGuest;
use exports::torvyn::streaming::source::Guest as SourceGuest;
use torvyn::streaming::buffer_allocator;
use torvyn::streaming::types::*;

struct FastSource {
    total: u64,
    produced: u64,
}

static mut STATE: Option<FastSource> = None;
fn state() -> &'static mut FastSource {
    // SAFETY: Single-threaded Wasm component, no reentrancy.
    unsafe { STATE.as_mut().expect("not initialized") }
}

impl LifecycleGuest for FastSource {
    fn init(config: String) -> Result<(), ProcessError> {
        let total = config.trim().parse::<u64>().unwrap_or(1000);
        // SAFETY: Single-threaded Wasm component, no reentrancy.
        unsafe { STATE = Some(FastSource { total, produced: 0 }); }
        Ok(())
    }
    fn teardown() {
        // SAFETY: Single-threaded Wasm component, no reentrancy.
        unsafe { STATE = None; }
    }
}

impl SourceGuest for FastSource {
    fn pull() -> Result<Option<OutputElement>, ProcessError> {
        let s = state();

        // The runtime does not call `pull` while this source is paused, so
        // there is nothing to check here. Returning `None` would not mean
        // "nothing yet": it ends the stream.
        if s.produced >= s.total {
            return Ok(None);
        }

        let msg = format!("element-{}", s.produced);
        let bytes = msg.as_bytes();
        let buf = buffer_allocator::allocate(bytes.len() as u64)
            .map_err(|e| ProcessError::Internal(format!("{e:?}")))?;
        buf.append(bytes).map_err(|e| ProcessError::Internal(format!("{e:?}")))?;
        buf.set_content_type("text/plain");
        let frozen = buf.freeze();
        s.produced += 1;

        Ok(Some(OutputElement {
            meta: ElementMeta {
                sequence: s.produced - 1,
                timestamp_ns: 0,
                content_type: "text/plain".to_string(),
            },
            payload: frozen,
        }))
    }

    fn notify_backpressure(signal: BackpressureSignal) {
        let s = state();
        match signal {
            BackpressureSignal::Pause => {
                // A real source holding an external subscription (a socket,
                // a broker consumer) would stop reading from it here.
                println!("[fast-source] paused after {} elements", s.produced);
            }
            BackpressureSignal::Ready => {
                // ...and start reading again here.
                println!("[fast-source] resumed");
            }
        }
    }
}

export!(FastSource);
```

## Sink Component: `slow-sink`

**`components/slow-sink/src/lib.rs`**

```rust
//! Slow sink -- a sink that writes in batches and cannot take elements while
//! a batch is being flushed.
//!
//! After each full batch it answers `push` with `pause` instead of `ready`.
//! The runtime then holds back delivery to it for a while: the queue in front
//! of the sink fills, backpressure engages, and the source is told to pause.

wit_bindgen::generate!({
    world: "data-sink",
    path: "../../wit/torvyn-streaming",
});

use exports::torvyn::streaming::lifecycle::Guest as LifecycleGuest;
use exports::torvyn::streaming::sink::Guest as SinkGuest;
use torvyn::streaming::types::*;

struct SlowSink {
    received: u64,
    batch_size: u64,
    batches: u64,
}

static mut STATE: Option<SlowSink> = None;
fn state() -> &'static mut SlowSink {
    // SAFETY: Single-threaded Wasm component, no reentrancy.
    unsafe { STATE.as_mut().expect("not initialized") }
}

impl LifecycleGuest for SlowSink {
    fn init(config: String) -> Result<(), ProcessError> {
        // The configuration is the number of elements in a batch.
        let batch_size = config.trim().parse::<u64>().unwrap_or(100).max(1);
        // SAFETY: Single-threaded Wasm component, no reentrancy.
        unsafe {
            STATE = Some(SlowSink {
                received: 0,
                batch_size,
                batches: 0,
            });
        }
        Ok(())
    }
    fn teardown() {
        let s = state();
        println!(
            "[slow-sink] Processed {} elements in {} batches.",
            s.received, s.batches
        );
        // SAFETY: Single-threaded Wasm component, no reentrancy.
        unsafe { STATE = None; }
    }
}

impl SinkGuest for SlowSink {
    fn push(element: StreamElement) -> Result<BackpressureSignal, ProcessError> {
        let s = state();
        let bytes = element.payload.read_all();
        s.received += 1;

        if !s.received.is_multiple_of(s.batch_size) {
            return Ok(BackpressureSignal::Ready);
        }

        // The batch is full. A real sink would start writing it to its
        // destination here (a database, a file, a network peer) and answer
        // `pause` while the write is in flight. The element is accepted
        // either way: `pause` only asks the runtime to hold back the next.
        s.batches += 1;
        println!(
            "[slow-sink] batch {} flushed, up to {}: pausing",
            s.batches,
            String::from_utf8_lossy(&bytes)
        );
        Ok(BackpressureSignal::Pause)
    }

    fn complete() -> Result<(), ProcessError> {
        let s = state();
        let pending = s.received % s.batch_size;
        if pending > 0 {
            s.batches += 1;
            println!(
                "[slow-sink] batch {} flushed: the last {} elements",
                s.batches, pending
            );
        }
        println!("[slow-sink] Stream complete.");
        Ok(())
    }
}

export!(SlowSink);
```

## Pipeline Configuration

**`Torvyn.toml`**

```toml
[torvyn]
name = "backpressure-demo"
version = "0.1.0"
contract_version = "0.1.0"
description = "Demonstrates backpressure between a fast source and slow sink"

[[component]]
name = "fast-source"
path = "components/fast-source"

[[component]]
name = "slow-sink"
path = "components/slow-sink"

[flow.main]
description = "Fast source -> Slow sink (backpressure active)"

[flow.main.nodes.source]
component = "fast-source"
interface = "torvyn:streaming/source"
config = "1000"

# The sink flushes every 100 elements, and asks to pause after each flush.
[flow.main.nodes.sink]
component = "slow-sink"
interface = "torvyn:streaming/sink"
config = "100"

# A small queue, so a pausing sink fills it quickly.
[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "sink", port = "input" }
queue_depth = 16

# Components run fully sandboxed by default: no filesystem, no network, no
# stdio. The nodes below print what they do, so each is granted stdout — and
# nothing else. Grant keys are flow-node names.
[security.grants.source]
capabilities = ["stdio:stdout"]

[security.grants.sink]
capabilities = ["stdio:stdout"]
```

## Expected Output

Durations and throughput depend on the machine.

```
$ torvyn run
▶ Running flow "main"

[slow-sink] batch 1 flushed, up to element-99: pausing
[fast-source] paused after 116 elements
[fast-source] resumed
[slow-sink] batch 2 flushed, up to element-199: pausing
[fast-source] paused after 216 elements
[fast-source] resumed
[slow-sink] batch 3 flushed, up to element-299: pausing
[fast-source] paused after 316 elements
[fast-source] resumed
[slow-sink] batch 4 flushed, up to element-399: pausing
[fast-source] paused after 416 elements
[fast-source] resumed
[slow-sink] batch 5 flushed, up to element-499: pausing
[fast-source] paused after 516 elements
[fast-source] resumed
[slow-sink] batch 6 flushed, up to element-599: pausing
[fast-source] paused after 616 elements
[fast-source] resumed
[slow-sink] batch 7 flushed, up to element-699: pausing
[fast-source] paused after 716 elements
[fast-source] resumed
[slow-sink] batch 8 flushed, up to element-799: pausing
[fast-source] paused after 816 elements
[fast-source] resumed
[slow-sink] batch 9 flushed, up to element-899: pausing
[fast-source] paused after 916 elements
[fast-source] resumed
[slow-sink] batch 10 flushed, up to element-999: pausing
[slow-sink] Stream complete.
[slow-sink] Processed 1000 elements in 10 batches.

  -- Summary ------------------------------------------------------------
  Duration:  25.7ms
  Elements:  1000
  Delivered:  1000
  Throughput:  38841 elem/s
  Errors:  0
  Flow state:  Completed
```

The last batch's pause causes no backpressure: the source has nothing left to send.

## How to Observe Backpressure

`torvyn bench` reports the backpressure events and how full each queue got:

```
  -- Scheduling ------------------------------------------------------------
  Backpressure events:  9

  -- Queue Peaks (whole run) ---------------------------------------------------
  source → sink:  16 / 16
```

`torvyn trace --show-backpressure` adds each stream's backpressure to the trace summary:

```
  Backpressure:  9 events
  Stream 0:  9 backpressure event(s), peak queue depth 16, 21811.0µs stalled
```

For comparison, change the sink's `pause` to `ready` and rebuild: the queue then never holds more than one element, and there are no backpressure events. The runtime runs a sink as soon as it has input, so a sink slows its source down by taking time over each element, but its queue fills only when it asks to pause.

## Commentary

Backpressure is Torvyn's default. Every queue between two stages is bounded, and the runtime stops scheduling a stage whose output queue is full, so a fast producer cannot grow memory without limit. A sink takes part through the answer it gives each `push`: `pause` tells the runtime it needs a moment, and the queues absorb the difference until the backpressure reaches the source.

What a full queue does is up to the manifest. Add `backpressure = { backpressure_policy = "drop-oldest" }` to the edge, and the source is never paused: it runs to the end while the sink flushes, the queue keeps the newest 16 elements, and the summary says how many were dropped. No rebuild is needed; see [When a Queue Is Full](../concepts/backpressure.md#when-a-queue-is-full).

The `notify-backpressure` callback on the source interface gives a source the opportunity to respond to flow control. The runtime handles the mechanics; the component decides the policy.

## Learn More

- [Backpressure](../concepts/backpressure.md) — Queues, watermarks, and a sink's `pause`
- [CLI Reference: `torvyn trace`](../reference/cli.md#torvyn-trace) — Tracing a flow
- [CLI Reference: `torvyn bench`](../reference/cli.md#torvyn-bench) — Benchmarking a flow
