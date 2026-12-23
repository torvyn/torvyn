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
