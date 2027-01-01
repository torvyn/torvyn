//! No payload passes through memory of the host's own.
//!
//! The copy ledger can only count the copies the host knows it makes. A
//! binding that takes or returns a `Vec<u8>` makes one more, inside Wasmtime,
//! and no counter in this workspace would show it: a payload crossed the
//! boundary with eight copies per element while the ledger said four. It does
//! show in what the process allocates, because that copy needs somewhere to
//! go. So this test, alone in its process, counts every allocation big enough
//! to hold a payload.

#![cfg(feature = "wasmtime-backend")]

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use torvyn_engine::{ComponentInvoker, ProcessResult};
use torvyn_resources::PoolTier;

use support::{pattern, Echo, Op};

/// The system allocator, keeping count of allocations of at least
/// [`THRESHOLD`] bytes, and of those asked for zeroed.
struct Counting;

static THRESHOLD: AtomicUsize = AtomicUsize::new(usize::MAX);
static LARGE: AtomicUsize = AtomicUsize::new(0);
static LARGE_ZEROED: AtomicUsize = AtomicUsize::new(0);

fn count(size: usize, zeroed: bool) {
    if size >= THRESHOLD.load(Ordering::Relaxed) {
        LARGE.fetch_add(1, Ordering::Relaxed);
        if zeroed {
            LARGE_ZEROED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// SAFETY: Every method passes its arguments on to the system allocator, and
// counting does not allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), false);
        // SAFETY: The caller's promises are the ones `System` asks for.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), true);
        // SAFETY: As above.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count(size, false);
        // SAFETY: As above.
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: As above.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Allocations of at least `threshold` bytes made during `work`, and how many
/// of them were asked for zeroed.
async fn large_allocations<T>(
    threshold: usize,
    work: impl std::future::Future<Output = T>,
) -> (T, usize, usize) {
    LARGE.store(0, Ordering::Relaxed);
    LARGE_ZEROED.store(0, Ordering::Relaxed);
    THRESHOLD.store(threshold, Ordering::Relaxed);
    let result = work.await;
    THRESHOLD.store(usize::MAX, Ordering::Relaxed);
    (
        result,
        LARGE.load(Ordering::Relaxed),
        LARGE_ZEROED.load(Ordering::Relaxed),
    )
}

// One test, because what it measures belongs to the whole process.
#[tokio::test]
async fn a_payload_is_never_staged_in_host_memory() {
    // The measure works: it sees the allocations a staging copy would make.
    let payload = pattern(16_000, 0);
    let (_, staged, _) = large_allocations(8_000, async { payload.clone() }).await;
    assert_eq!(staged, 1, "a `Vec` the size of a payload was not noticed");
    let (_, staged, zeroed) = large_allocations(8_000, async { vec![0u8; 16_000] }).await;
    assert_eq!((staged, zeroed), (1, 1));

    let mut echo = Echo::new().await;
    for (len, tier) in [
        (16_000, PoolTier::Large),
        (65_536, PoolTier::Large),
        (70_000, PoolTier::Huge),
        (1_000_000, PoolTier::Huge),
    ] {
        let payload = pattern(len, 1);
        for op in [
            Op::ReadAll,
            Op::Read {
                offset: 0,
                len: u32::MAX,
            },
            Op::AppendHalves,
        ] {
            // The first call grows the guest's memory to hold the payload.
            echo.process(op, &payload).await.expect("warm up");

            for _ in 0..8 {
                let element = echo.element(op, &payload);
                let call =
                    echo.invoker
                        .invoke_process(&mut echo.instance, Echo::COMPONENT, element);
                let (result, large, zeroed) = large_allocations(len / 4, call).await;

                // What is left is the output buffer itself, and only when no
                // pool has one to offer. It is not cleared first: the guest is
                // about to fill what will be read of it.
                let expected = usize::from(tier == PoolTier::Huge);
                assert_eq!(
                    large, expected,
                    "{op:?} of {len} bytes: allocations large enough to hold half a payload"
                );
                assert_eq!(zeroed, 0, "{op:?} of {len} bytes: cleared memory first");

                let ProcessResult::Output(output) = result.expect("process") else {
                    panic!("{op:?} of {len} bytes put nothing out");
                };
                assert!(echo.take(output.payload) == payload);
            }
        }
    }
}
