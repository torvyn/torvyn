//! Echo sink: receives stream elements and reads each one's payload.
//! The `read_all()` call is what produces the per-element
//! `HostToComponent` copy event the runtime's invariant test counts —
//! a sink that ignored the payload would skip that copy and break the
//! "exactly 4 copies per element" assertion in the end-to-end test.
//!
//! Configuration (JSON string via `lifecycle.init`):
//! ```json
//! { "expect": 100, "pause_every": 5 }
//! ```
//!
//! - `expect` — how many elements the stream should deliver. When it is
//!   set, `complete` fails unless exactly that many arrived, so a flow that
//!   completes proves the runtime called `complete` once, after the last
//!   element. Absent, `complete` always succeeds.
//! - `pause_every` — answer every `pause_every`-th push with `pause`
//!   instead of `ready`, asking the runtime to hold back delivery for a
//!   while. Absent or 0, every push is answered `ready`.

#[allow(warnings)]
mod bindings;

use std::cell::Cell;

use bindings::exports::torvyn::streaming::{lifecycle, sink};
use bindings::torvyn::streaming::types::{BackpressureSignal, ProcessError, StreamElement};

struct EchoSink;

thread_local! {
    /// Elements received since `init`.
    static RECEIVED: Cell<u64> = const { Cell::new(0) };
    /// The `expect` setting, if any.
    static EXPECTED: Cell<Option<u64>> = const { Cell::new(None) };
    /// The `pause_every` setting; 0 never pauses.
    static PAUSE_EVERY: Cell<u64> = const { Cell::new(0) };
}

/// Extract an unsigned integer field from a flat JSON object.
///
/// The same deliberately minimal reader as the echo source's: this fixture's
/// configs are written by the tests, are always flat, and are always
/// integer-valued. Returns `None` when the key is absent or its value is not
/// a run of ASCII digits.
fn json_u64_field(config: &str, key: &str) -> Option<u64> {
    let mut needle = String::with_capacity(key.len() + 2);
    needle.push('"');
    needle.push_str(key);
    needle.push('"');

    let key_at = config.find(&needle)?;
    let after_key = &config[key_at + needle.len()..];
    let after_colon = after_key.trim_start().strip_prefix(':')?.trim_start();

    let digits: String = after_colon
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

impl lifecycle::Guest for EchoSink {
    fn init(config: String) -> Result<(), ProcessError> {
        RECEIVED.set(0);
        EXPECTED.set(json_u64_field(&config, "expect"));
        PAUSE_EVERY.set(json_u64_field(&config, "pause_every").unwrap_or(0));
        Ok(())
    }

    fn teardown() {}
}

impl sink::Guest for EchoSink {
    fn push(element: StreamElement) -> Result<BackpressureSignal, ProcessError> {
        // Read the whole payload so the host records the
        // `HostToComponent` copy event. We don't care about the bytes —
        // the test asserts on the meta-level sequence and on the copy
        // ledger.
        let _ = element.payload.read_all();
        let received = RECEIVED.get() + 1;
        RECEIVED.set(received);
        let pause_every = PAUSE_EVERY.get();
        Ok(if pause_every != 0 && received.is_multiple_of(pause_every) {
            BackpressureSignal::Pause
        } else {
            BackpressureSignal::Ready
        })
    }

    fn complete() -> Result<(), ProcessError> {
        let received = RECEIVED.get();
        match EXPECTED.get() {
            Some(expected) if expected != received => Err(ProcessError::Internal(format!(
                "expected {expected} elements, received {received}"
            ))),
            _ => Ok(()),
        }
    }
}

bindings::export!(EchoSink with_types_in bindings);
