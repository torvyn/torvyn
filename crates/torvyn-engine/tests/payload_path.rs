//! What happens to a payload on its way into and out of a component.
//!
//! The host lends Wasmtime a buffer's own bytes to copy into the guest, and
//! reads the guest's where they lie. These tests hold both to it: a guest gets
//! exactly the bytes it asked for, the ledger counts exactly the copies made,
//! and lent bytes stay good for as long as Wasmtime can be reading them —
//! including when it is stopped half way, and the buffer is reclaimed or the
//! call abandoned in the meantime.

#![cfg(feature = "wasmtime-backend")]

mod support;

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Waker};

use torvyn_engine::{ComponentInvoker, ProcessResult, WasmtimeInvoker};
use torvyn_resources::{OwnerId, PoolTier};
use torvyn_types::{BackpressureSignal, ComponentId, FlowId, ProcessError};

use support::{component, free, instantiate, pattern, resources, Echo, Op, POOL_SIZE};

/// One byte to several pages of guest memory, in every pool tier and the one
/// that has no pool, around the sizes where the tier changes.
const SIZES: [usize; 12] = [
    1, 63, 64, 255, 256, 257, 4_096, 4_097, 65_536, 65_537, 70_000, 1_048_576,
];

#[tokio::test]
async fn a_guest_reads_and_writes_exactly_the_payload() {
    let mut echo = Echo::new().await;
    for (seed, len) in SIZES.into_iter().enumerate() {
        let payload = pattern(len, seed);
        for op in [Op::ReadAll, Op::AppendHalves, Op::ThroughOwnBuffer] {
            let output = echo.process(op, &payload).await.expect("process");
            assert!(
                output.as_deref() == Some(&payload[..]),
                "{op:?} changed a payload of {len} bytes"
            );
        }
        let twice = echo
            .process(Op::ReadAllTwice, &payload)
            .await
            .expect("process");
        assert!(
            twice.as_deref() == Some(&[&payload[..], &payload[..]].concat()[..]),
            "a second read of {len} bytes differed from the first"
        );
        assert_eq!(echo.resources.live_resource_count(), 0);
    }
}

/// `read(offset, len)` returns what there is of the range it is asked for.
#[tokio::test]
async fn a_partial_read_returns_that_part() {
    let mut echo = Echo::new().await;
    let payload = pattern(1_000, 3);
    let (all, max) = (1_000, u32::MAX);
    for (offset, len) in [
        (0, 1),
        (0, all),
        (1, 998),
        (500, 250),
        (999, 1),
        // Past the end: as much as there is, and nothing if there is none.
        (900, 200),
        (0, max),
        (999, max),
        (1_000, 1),
        (max, max),
        (10, 0),
    ] {
        let output = echo
            .process(Op::Read { offset, len }, &payload)
            .await
            .expect("process");
        let start = (offset as usize).min(payload.len());
        let end = start.saturating_add(len as usize).min(payload.len());
        assert_eq!(
            output.as_deref(),
            Some(&payload[start..end]),
            "read({offset}, {len})"
        );
    }
}

/// A write that leaves a gap is given one of zeros, in a buffer whose memory
/// an earlier payload has been through as in one that is new.
#[tokio::test]
async fn a_gap_a_guest_leaves_reads_as_zero() {
    let mut echo = Echo::new().await;
    let payload = pattern(100, 1);
    for gap in [1, 150, 3_000, 69_000] {
        for _ in 0..2 * POOL_SIZE {
            let output = echo
                .process(Op::WriteAt(gap), &payload)
                .await
                .expect("process")
                .expect("an output");
            let (zeros, written) = output.split_at(gap as usize);
            assert!(zeros.iter().all(|&b| b == 0), "a gap of {gap} bytes");
            assert_eq!(written, payload);
        }
    }
}

/// The count README.md gives: a payload read is one copy and a payload write
/// is another, whatever its size. An empty one is none.
#[tokio::test]
async fn the_ledger_counts_one_copy_per_read_and_per_write() {
    let mut echo = Echo::new().await;
    for len in SIZES {
        let payload = pattern(len, 0);
        let bytes = len as u64;
        for (op, copies, copied) in [
            (Op::ReadAll, 2, 2 * bytes),
            (Op::AppendHalves, 3, 2 * bytes),
            (Op::ReadAllTwice, 4, 4 * bytes),
            (Op::ThroughOwnBuffer, 4, 4 * bytes),
            (Op::Filter, 1, bytes),
        ] {
            let element = echo.element(op, &payload);
            let before = echo.ledger();
            let result = echo
                .invoker
                .invoke_process(&mut echo.instance, Echo::COMPONENT, element)
                .await
                .expect("process");
            let after = echo.ledger();
            assert_eq!(
                (after.0 - before.0, after.1 - before.1),
                (copies, copied),
                "{op:?} of {len} bytes"
            );
            if let ProcessResult::Output(output) = result {
                echo.take(output.payload);
            }
        }
    }
}

/// An empty payload crosses as one, in both directions. Writing nothing is
/// still a write, and is recorded as one of no bytes; reading nothing is not
/// recorded at all.
#[tokio::test]
async fn an_empty_payload_stays_empty() {
    let mut echo = Echo::new().await;
    for (op, writes) in [
        (Op::ReadAll, 1),
        (Op::AppendHalves, 2),
        (Op::Read { offset: 0, len: 9 }, 1),
    ] {
        let element = echo.element(op, &[]);
        let before = echo.ledger();
        let result = echo
            .invoker
            .invoke_process(&mut echo.instance, Echo::COMPONENT, element)
            .await;
        let after = echo.ledger();
        assert_eq!(
            (after.0 - before.0, after.1 - before.1),
            (writes, 0),
            "{op:?} of nothing"
        );
        let Ok(ProcessResult::Output(output)) = result else {
            panic!("{op:?} of nothing: {result:?}");
        };
        assert!(echo.take(output.payload).is_empty(), "{op:?}");
    }
}

/// A write that does not fit fails in the guest's hands, as the contract has
/// it, and changes nothing.
#[tokio::test]
async fn a_write_that_does_not_fit_is_the_guests_error_to_handle() {
    let mut echo = Echo::new().await;
    for (op, len) in [
        (Op::Overflow(0), 257),
        (Op::Overflow(0), 100_000),
        (Op::Overflow(200), 57),
        (Op::Overflow(u32::MAX), 1),
    ] {
        let before = echo.ledger();
        match echo.process(op, &pattern(len, 0)).await {
            Err(ProcessError::Internal(error)) => assert_eq!(error, "capacity-exceeded"),
            other => panic!("{op:?} of {len} bytes: {other:?}"),
        }
        // The test's write of the input and the guest's read of it, and no more.
        let after = echo.ledger();
        assert_eq!(after.0 - before.0, 2, "{op:?} of {len} bytes");
    }

    // The component is none the worse for it.
    let payload = pattern(256, 1);
    let output = echo.process(Op::Overflow(0), &payload).await.expect("fits");
    assert_eq!(output, Some(payload));
}

/// When a call ends, so do its loans: the input's memory is back in its pool
/// by the time the host hears the result, whatever the result.
#[tokio::test]
async fn memory_is_back_in_its_pool_when_the_call_returns() {
    for op in [Op::ReadAll, Op::Filter, Op::ThroughOwnBuffer, Op::Trap] {
        let mut echo = Echo::new().await;
        let result = echo.process(op, &pattern(200, 0)).await;
        assert_eq!(
            result.is_err(),
            matches!(op, Op::Trap),
            "{op:?}: {result:?}"
        );
        assert_eq!(echo.resources.live_resource_count(), 0, "{op:?}");
        assert_eq!(free(&echo.resources, PoolTier::Small), POOL_SIZE, "{op:?}");
    }
}

/// A component with every export of a source or a sink, each of which reads a
/// buffer of its own and then lets go of the buffer, so that nothing but the
/// end of the call can end the loan.
fn self_reader(imports_and_exports: &str) -> String {
    format!(
        r#"
(module
  (import "torvyn:streaming/types@0.1.0" "[method]buffer.read-all"
    (func $read_all (param i32 i32)))
  (import "torvyn:streaming/types@0.1.0" "[resource-drop]buffer"
    (func $drop_buffer (param i32)))
  (import "torvyn:streaming/types@0.1.0" "[resource-drop]flow-context"
    (func $drop_context (param i32)))
  {imports_and_exports}
  (memory (export "memory") 2)
  (global $next (mut i32) (i32.const 1024))
  (func (export "cabi_realloc") (param i32 i32 i32 i32) (result i32)
    (global.get $next)
    (global.set $next (i32.add (global.get $next) (local.get 3))))
  (func (export "torvyn:streaming/lifecycle@0.1.0#init") (param i32 i32) (result i32)
    (call $read_something)
    (i32.store8 (i32.const 0) (i32.const 0))
    (i32.const 0))
  (func (export "torvyn:streaming/lifecycle@0.1.0#teardown")
    (call $read_something)))
"#
    )
}

/// The same holds of every entry point, not only the ones given an element.
#[tokio::test]
async fn every_guest_call_ends_its_loans() {
    let (source_id, sink_id) = (ComponentId::new(1), ComponentId::new(2));
    let flow = FlowId::new(1);
    let invoker = WasmtimeInvoker::new();

    // A source has an allocator, so it can read a buffer it made itself.
    let source = component(
        &self_reader(
            r#"
  (import "torvyn:streaming/types@0.1.0" "[method]mutable-buffer.write"
    (func $write (param i32 i64 i32 i32 i32)))
  (import "torvyn:streaming/types@0.1.0" "[method]mutable-buffer.freeze"
    (func $freeze (param i32) (result i32)))
  (import "torvyn:streaming/types@0.1.0" "[resource-drop]mutable-buffer"
    (func $drop_mutable (param i32)))
  (import "torvyn:streaming/buffer-allocator@0.1.0" "allocate"
    (func $allocate (param i64 i32)))
  (func $read_something
    (local $buffer i32) (local $frozen i32)
    (call $allocate (i64.const 100) (i32.const 80))
    (local.set $buffer (i32.load (i32.const 84)))
    (call $write (local.get $buffer) (i64.const 0)
      (i32.const 512) (i32.const 100) (i32.const 80))
    (local.set $frozen (call $freeze (local.get $buffer)))
    (call $drop_mutable (local.get $buffer))
    (call $read_all (local.get $frozen) (i32.const 64))
    (call $drop_buffer (local.get $frozen)))
  (func (export "torvyn:streaming/source@0.1.0#pull") (result i32)
    (call $read_something)
    ;; Ok(None)
    (i32.store8 (i32.const 0) (i32.const 0))
    (i32.store8 (i32.const 8) (i32.const 0))
    (i32.const 0))
  (func (export "torvyn:streaming/source@0.1.0#notify-backpressure") (param i32)
    (call $read_something))"#,
        ),
        "data-source",
    );
    let manager = resources();
    manager.register_flow(flow);
    let mut instance = instantiate(&source, source_id, flow, &manager).await;
    let mut reads = 0;
    let mut returned = |entry_point: &str| {
        reads += 1;
        // A write and a read, each of 100 bytes: the call did what it is here
        // to do, and nothing of it is left.
        let stats = manager.flow_copy_stats(flow);
        assert_eq!(stats.total_payload_bytes, 200 * reads, "{entry_point}");
        assert_eq!(free(&manager, PoolTier::Small), POOL_SIZE, "{entry_point}");
    };
    invoker
        .invoke_init(&mut instance, source_id, "")
        .await
        .expect("init");
    returned("init");
    let pulled = invoker.invoke_pull(&mut instance, source_id).await;
    assert!(matches!(pulled, Ok(None)), "{pulled:?}");
    returned("pull");
    invoker
        .invoke_notify_backpressure(&mut instance, source_id, BackpressureSignal::Pause)
        .await
        .expect("notify-backpressure");
    returned("notify-backpressure");
    invoker.invoke_teardown(&mut instance, source_id).await;
    returned("teardown");

    // A sink has only what it is given.
    let sink = component(
        &self_reader(
            r#"
  (func $read_something)
  (func (export "torvyn:streaming/sink@0.1.0#push")
    (param i64 i64 i32 i32) (param $buffer i32) (param $context i32) (result i32)
    (call $read_all (local.get $buffer) (i32.const 64))
    (call $drop_buffer (local.get $buffer))
    (call $drop_context (local.get $context))
    ;; Ok(ready)
    (i32.store8 (i32.const 0) (i32.const 0))
    (i32.store8 (i32.const 4) (i32.const 0))
    (i32.const 0))
  (func (export "torvyn:streaming/sink@0.1.0#complete") (result i32)
    (i32.store8 (i32.const 0) (i32.const 0))
    (i32.const 0))"#,
        ),
        "data-sink",
    );
    let echo = Echo::new().await;
    let mut instance = instantiate(&sink, sink_id, Echo::FLOW, &echo.resources).await;
    let element = echo.element(Op::ReadAll, &pattern(100, 0));
    let before = echo.ledger().1;
    let pushed = invoker.invoke_push(&mut instance, sink_id, element).await;
    assert!(
        matches!(pushed, Ok(BackpressureSignal::Ready)),
        "{pushed:?}"
    );
    assert_eq!(echo.ledger().1 - before, 100);
    assert_eq!(free(&echo.resources, PoolTier::Small), POOL_SIZE);
}

/// A component must not be able to call the host while its result is being
/// copied in: another read would end the loan being copied from. The Component
/// Model forbids it, and the trap says so.
#[tokio::test]
async fn a_guest_cannot_call_the_host_while_it_is_being_given_bytes() {
    let mut echo = Echo::new().await;
    match echo.process(Op::CallOutFromRealloc, &pattern(200, 0)).await {
        Err(ProcessError::Fatal(trap)) => {
            assert!(trap.contains("cannot leave component instance"), "{trap}");
        }
        other => panic!("the guest called out of its allocator: {other:?}"),
    }
}

/// Poll a call until the guest's allocator has been running for a while, in
/// the middle of a `read-all`.
///
/// The guest is preempted after every 1,000 units of fuel. It spends far fewer
/// than that to get as far as the read, and far more in the allocator, so from
/// the second suspension until it is done it is the allocator that is waiting.
macro_rules! suspend_in_a_read {
    ($call:expr) => {{
        let mut context = Context::from_waker(Waker::noop());
        for turn in 0..5 {
            assert!(
                $call.as_mut().poll(&mut context).is_pending(),
                "the call finished after {turn} turns"
            );
        }
    }};
}

/// The case the loan exists for. The reactor reclaims a flow's buffers when it
/// gives up on the flow, and the copy into the guest may be half done: Wasmtime
/// is waiting for the guest's allocator, with the bytes' address in hand.
#[tokio::test]
async fn bytes_being_copied_survive_their_buffer_being_reclaimed() {
    for len in [200, 70_000] {
        let mut echo = Echo::new().await;
        let payload = pattern(len, 1);
        let element = echo.element(Op::StallInRealloc, &payload);
        let resources = Arc::clone(&echo.resources);
        let before = echo.ledger().0;
        {
            let mut call =
                pin!(echo
                    .invoker
                    .invoke_process(&mut echo.instance, Echo::COMPONENT, element));
            suspend_in_a_read!(call);
            let copies = resources.flow_copy_stats(Echo::FLOW).total_copy_ops;
            assert_eq!(copies - before, 1, "the read has begun, and no write has");

            // Take the buffer away, and put other payloads wherever they fit.
            let reclaimed = resources.reclaim_flow_buffers(Echo::FLOW);
            assert_eq!(reclaimed.returned_to_pool + reclaimed.deallocated, 1);
            let others: Vec<_> = (0..2 * POOL_SIZE)
                .map(|_| {
                    let other = resources
                        .allocate(OwnerId::Host, len as u32, FlowId::new(77))
                        .expect("allocate");
                    resources
                        .write_payload(other, OwnerId::Host, 0, &vec![0xFF; len], FlowId::new(77))
                        .expect("write");
                    other
                })
                .collect();

            // The call finds its input gone when it comes to release it. That
            // is the reactor's doing, and the flow is over anyway.
            let result = call.await;
            assert!(
                matches!(&result, Err(ProcessError::Internal(e)) if e.contains("release failed")),
                "{result:?}"
            );
            for other in others {
                resources.release(other, OwnerId::Host).expect("release");
            }
        }

        // What the guest read, it wrote to its output, which it still holds.
        let held = echo.held();
        assert_eq!(held.len(), 1);
        assert!(
            echo.bytes(held[0]) == payload,
            "the guest was given bytes that were not its payload's"
        );
        echo.resources.reclaim_flow_buffers(Echo::FLOW);
        assert_eq!(free(&echo.resources, PoolTier::Small), POOL_SIZE);
    }
}

/// A reactor that stops waiting for a component drops the call where it stands.
/// What the component had on loan is not lost with it.
#[tokio::test]
async fn an_abandoned_call_gives_back_what_it_was_lent() {
    let mut echo = Echo::new().await;
    let element = echo.element(Op::StallInRealloc, &pattern(200, 0));
    let resources = Arc::clone(&echo.resources);
    {
        let mut call =
            pin!(echo
                .invoker
                .invoke_process(&mut echo.instance, Echo::COMPONENT, element));
        suspend_in_a_read!(call);
        assert_eq!(free(&resources, PoolTier::Small), POOL_SIZE - 1);
    }
    assert_eq!(
        resources.reclaim_flow_buffers(Echo::FLOW).returned_to_pool,
        1
    );

    // The component is still there, holding nothing.
    assert_eq!(free(&resources, PoolTier::Small), POOL_SIZE);
    drop(echo);
    assert_eq!(free(&resources, PoolTier::Small), POOL_SIZE);
}

/// Suspending a call in the middle of a read changes nothing about the result.
#[tokio::test]
async fn a_read_that_is_suspended_half_way_completes() {
    let mut echo = Echo::new().await;
    let payload = pattern(5_000, 2);
    let output = echo
        .process(Op::StallInRealloc, &payload)
        .await
        .expect("process");
    assert_eq!(output, Some(payload));

    // And the suspensions are there to be had: the same call, polled by hand.
    let element = echo.element(Op::StallInRealloc, &pattern(5_000, 3));
    let mut call = pin!(echo
        .invoker
        .invoke_process(&mut echo.instance, Echo::COMPONENT, element));
    let mut context = Context::from_waker(Waker::noop());
    let mut suspensions = 0;
    while call.as_mut().poll(&mut context).is_pending() {
        suspensions += 1;
    }
    assert!(suspensions > 50, "suspended {suspensions} times");
}
