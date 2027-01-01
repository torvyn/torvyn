//! Host-side byte buffer: header + aligned payload.
//!
//! Buffers are allocated as a single contiguous memory region:
//! `[reference count, padding][payload of capacity bytes]`.
//! The payload is aligned to `PAYLOAD_ALIGNMENT` bytes.
//!
//! The reference count is what lets payload bytes be read without copying them
//! out first. The resource table holds one reference to the memory of every
//! live buffer, and each [`PayloadRef`](crate::PayloadRef) lent from that
//! buffer holds another, so memory goes back to its pool only when nothing can
//! read it any more, whatever order the two let go in.
//!
//! # Safety
//! This module contains `unsafe` code for allocation, deallocation, and
//! raw pointer access. Every `unsafe` block has a `// SAFETY:` comment.

use std::alloc::{self, Layout};
use std::ptr::NonNull;
use std::sync::atomic::{fence, AtomicU32, Ordering};

/// Payload alignment in bytes.
///
/// Per Doc 03, Section 4.2: 64 bytes (cache-line aligned, AVX-512 friendly).
pub const PAYLOAD_ALIGNMENT: usize = 64;

/// Maximum global buffer size in bytes.
///
/// Per Doc 03, Section 4.3 and `torvyn-types` constants: 16 MiB.
pub const MAX_BUFFER_SIZE: u32 = 16 * 1024 * 1024;

/// Header size before payload, rounded up to alignment.
///
/// The header holds the buffer's reference count, an [`AtomicU32`] at its
/// start. The rest is padding, so that the payload starts aligned.
const HEADER_SIZE: usize = PAYLOAD_ALIGNMENT;

// The count has to fit in the header and be aligned wherever the buffer is.
const _: () = assert!(
    std::mem::size_of::<AtomicU32>() <= HEADER_SIZE
        && std::mem::align_of::<AtomicU32>() <= PAYLOAD_ALIGNMENT
);

/// Compute the allocation Layout for a buffer with the given payload capacity.
///
/// # WARM PATH — called per allocation.
///
/// # Errors
/// Returns `None` if the layout cannot be constructed (e.g., overflow).
#[inline]
fn buffer_layout(payload_capacity: u32) -> Option<Layout> {
    let total_size = HEADER_SIZE.checked_add(payload_capacity as usize)?;
    Layout::from_size_align(total_size, PAYLOAD_ALIGNMENT).ok()
}

/// Allocate a new buffer with the given payload capacity, all of it zero.
///
/// Returns `(ptr, alloc_size)` where `ptr` points to the start of the
/// allocation and `alloc_size` is the total allocated bytes.
///
/// # COLD PATH — called per buffer when a pool is filled.
///
/// # Safety
/// The caller must eventually call [`dealloc_buffer`] with the same pointer
/// and alloc_size to free the memory. Failure to do so leaks memory.
///
/// # Errors
/// Returns `None` if allocation fails (OOM) or the capacity exceeds the global max.
pub fn alloc_buffer(payload_capacity: u32) -> Option<(NonNull<u8>, usize)> {
    if payload_capacity > MAX_BUFFER_SIZE {
        return None;
    }

    let layout = buffer_layout(payload_capacity)?;

    // SAFETY: layout is non-zero-sized (HEADER_SIZE >= 64, so total >= 64).
    // The returned pointer is non-null or the allocation failed (returns null).
    let ptr = unsafe { alloc::alloc_zeroed(layout) };

    NonNull::new(ptr).map(|nn| (nn, layout.size()))
}

/// Allocate a new buffer without initializing its payload.
///
/// As [`alloc_buffer`], for a buffer allocated to hold one element. Clearing
/// its whole capacity first would cost more than the element when the payload
/// fills little of it: a buffer of the largest tier is 1 MiB, and takes every
/// payload over 64 KiB. Payload bytes must be written before they are read.
///
/// # WARM PATH — called per buffer allocation that no pool can serve.
///
/// # Safety
/// The caller must eventually call [`dealloc_buffer`] with the same pointer
/// and alloc_size to free the memory. Failure to do so leaks memory.
///
/// # Errors
/// Returns `None` if allocation fails (OOM) or the capacity exceeds the global max.
pub fn alloc_buffer_uninit(payload_capacity: u32) -> Option<(NonNull<u8>, usize)> {
    if payload_capacity > MAX_BUFFER_SIZE {
        return None;
    }

    let layout = buffer_layout(payload_capacity)?;

    // SAFETY: layout is non-zero-sized (HEADER_SIZE >= 64, so total >= 64).
    // The returned pointer is non-null or the allocation failed (returns null).
    let ptr = unsafe { alloc::alloc(layout) };

    NonNull::new(ptr).map(|nn| (nn, layout.size()))
}

/// Deallocate a buffer previously allocated by [`alloc_buffer`] or
/// [`alloc_buffer_uninit`].
///
/// # WARM PATH — called per buffer deallocation.
///
/// # Safety
/// - `ptr` must have been returned by one of them with the same `alloc_size`.
/// - `ptr` must not have been previously deallocated.
/// - No references to the buffer memory may exist after this call.
pub unsafe fn dealloc_buffer(ptr: NonNull<u8>, alloc_size: usize) {
    // SAFETY: The caller guarantees `ptr` was allocated with this layout.
    let layout = Layout::from_size_align_unchecked(alloc_size, PAYLOAD_ALIGNMENT);
    alloc::dealloc(ptr.as_ptr(), layout);
}

/// The reference count at the start of a buffer's header.
///
/// # Safety
/// `buffer_ptr` must point to a live buffer allocation whose count
/// [`init_refs`] has set, and the allocation must outlive `'a`.
#[inline]
unsafe fn refs<'a>(buffer_ptr: NonNull<u8>) -> &'a AtomicU32 {
    // SAFETY: The header is large and aligned enough for the count (asserted
    // at compile time above), and the caller guarantees the rest.
    buffer_ptr.cast::<AtomicU32>().as_ref()
}

/// Set a buffer's reference count to one, held by the caller.
///
/// # WARM PATH — called once each time a buffer is taken for use.
///
/// # Safety
/// `buffer_ptr` must point to a live buffer allocation that nothing else is
/// using.
#[inline]
pub(crate) unsafe fn init_refs(buffer_ptr: NonNull<u8>) {
    // SAFETY: As in `refs`. A write rather than a store, because the header of
    // a buffer from `alloc_buffer_uninit` holds no value yet.
    buffer_ptr.cast::<AtomicU32>().write(AtomicU32::new(1));
}

/// Take another reference to a buffer, unless the count is at its limit.
///
/// Returns whether the reference was taken.
///
/// # HOT PATH — called per payload lent.
///
/// # Safety
/// The caller must hold a reference to the buffer, and no other thread may be
/// taking one: the count is checked and then raised, in two steps. Other
/// threads may give theirs up meanwhile, which only lowers it.
#[inline]
pub(crate) unsafe fn try_add_ref(buffer_ptr: NonNull<u8>) -> bool {
    // SAFETY: The caller's own reference keeps the allocation alive.
    let refs = refs(buffer_ptr);
    if refs.load(Ordering::Relaxed) == u32::MAX {
        return false;
    }
    // Relaxed, as in `Arc::clone`: the new reference comes from one the caller
    // already holds, so there is nothing for it to synchronize with.
    refs.fetch_add(1, Ordering::Relaxed);
    true
}

/// Give up a reference to a buffer. Returns whether it was the last one, in
/// which case the caller has the buffer to itself.
///
/// # HOT PATH — called per buffer released and per payload given back.
///
/// # Safety
/// The caller must hold a reference to the buffer, and unless this returns
/// `true` must not use the buffer afterwards.
#[inline]
pub(crate) unsafe fn drop_ref(buffer_ptr: NonNull<u8>) -> bool {
    // Release on the way down and acquire at the end, as in `Arc`: whatever
    // any holder did with the buffer happens before the last of them reuses
    // or frees it.
    //
    // SAFETY: The caller's own reference keeps the allocation alive.
    if refs(buffer_ptr).fetch_sub(1, Ordering::Release) != 1 {
        return false;
    }
    fence(Ordering::Acquire);
    true
}

/// How many references to a buffer there are besides the caller's.
///
/// # HOT PATH — called per buffer write.
///
/// # Safety
/// The caller must hold a reference to the buffer.
#[inline]
pub(crate) unsafe fn other_refs(buffer_ptr: NonNull<u8>) -> u32 {
    // Acquire, to pair with the release in `drop_ref`: a caller that finds
    // itself alone and writes does so after every read by those now gone.
    //
    // SAFETY: The caller's own reference keeps the allocation alive.
    refs(buffer_ptr).load(Ordering::Acquire) - 1
}

/// Returns a slice of the payload region of a buffer.
///
/// # HOT PATH — called per buffer read.
///
/// # Safety
/// - `buffer_ptr` must point to a valid buffer allocation of at least
///   `HEADER_SIZE + offset + len` bytes.
/// - The payload region must contain valid data in `[offset..offset+len]`.
/// - No mutable references to the same payload region may exist.
#[inline]
pub unsafe fn read_payload(buffer_ptr: NonNull<u8>, offset: u32, len: u32) -> &'static [u8] {
    // SAFETY: The caller guarantees bounds and validity.
    let payload_start = buffer_ptr.as_ptr().add(HEADER_SIZE);
    let read_start = payload_start.add(offset as usize);
    std::slice::from_raw_parts(read_start, len as usize)
}

/// Write bytes into the payload region of a buffer.
///
/// # HOT PATH — called per buffer write.
///
/// # Safety
/// - `buffer_ptr` must point to a valid buffer allocation of at least
///   `HEADER_SIZE + offset + data.len()` bytes.
/// - The caller must have exclusive access to the buffer (owner, not borrowed).
/// - `offset + data.len()` must not exceed the buffer's payload capacity.
#[inline]
pub unsafe fn write_payload(buffer_ptr: NonNull<u8>, offset: u32, data: &[u8]) {
    // SAFETY: The caller guarantees bounds, ownership, and exclusive access.
    let payload_start = buffer_ptr.as_ptr().add(HEADER_SIZE);
    let write_start = payload_start.add(offset as usize);
    std::ptr::copy_nonoverlapping(data.as_ptr(), write_start, data.len());
}

/// Zero the first `len` bytes of a buffer's payload region.
///
/// # WARM PATH — called when returning a buffer to the pool, for the bytes
/// that were written to it.
///
/// # Safety
/// - `buffer_ptr` must point to a valid buffer allocation.
/// - `len` must not exceed the actual allocation size minus header.
/// - The caller must have exclusive access to the buffer.
#[inline]
pub unsafe fn zero_payload(buffer_ptr: NonNull<u8>, len: u32) {
    // SAFETY: The caller guarantees the bounds and the exclusive access.
    zero_payload_range(buffer_ptr, 0, len);
}

/// Zero the payload bytes from `start` up to `end`.
///
/// # WARM PATH — called when a write starts past the end of the payload.
///
/// # Safety
/// - `buffer_ptr` must point to a valid buffer allocation.
/// - `start` must not exceed `end`, nor `end` the actual allocation size minus
///   header.
/// - The caller must have exclusive access to the buffer.
#[inline]
pub(crate) unsafe fn zero_payload_range(buffer_ptr: NonNull<u8>, start: u32, end: u32) {
    let payload_start = buffer_ptr.as_ptr().add(HEADER_SIZE);
    // SAFETY: The caller guarantees the bounds and the exclusive access.
    std::ptr::write_bytes(payload_start.add(start as usize), 0, (end - start) as usize);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_alloc_and_dealloc_small() {
        let (ptr, alloc_size) = alloc_buffer(256).expect("allocation failed");
        assert!(alloc_size >= HEADER_SIZE + 256);
        // SAFETY: ptr was just allocated and we own it.
        unsafe { dealloc_buffer(ptr, alloc_size) };
    }

    #[test]
    fn test_alloc_and_dealloc_medium() {
        let (ptr, alloc_size) = alloc_buffer(4096).expect("allocation failed");
        assert!(alloc_size >= HEADER_SIZE + 4096);
        unsafe { dealloc_buffer(ptr, alloc_size) };
    }

    #[test]
    fn test_alloc_and_dealloc_large() {
        let (ptr, alloc_size) = alloc_buffer(65536).expect("allocation failed");
        assert!(alloc_size >= HEADER_SIZE + 65536);
        unsafe { dealloc_buffer(ptr, alloc_size) };
    }

    #[test]
    fn test_alloc_exceeds_max_returns_none() {
        let result = alloc_buffer(MAX_BUFFER_SIZE + 1);
        assert!(result.is_none());
    }

    #[test]
    fn test_alloc_at_max_succeeds() {
        let result = alloc_buffer(MAX_BUFFER_SIZE);
        assert!(result.is_some());
        let (ptr, alloc_size) = result.unwrap();
        unsafe { dealloc_buffer(ptr, alloc_size) };
    }

    #[test]
    fn test_write_and_read_payload() {
        let (ptr, alloc_size) = alloc_buffer(256).expect("allocation failed");
        let data = b"hello, torvyn!";

        unsafe {
            write_payload(ptr, 0, data);
            let read_back = read_payload(ptr, 0, data.len() as u32);
            assert_eq!(read_back, data);
        }

        unsafe { dealloc_buffer(ptr, alloc_size) };
    }

    #[test]
    fn test_write_at_offset_and_read() {
        let (ptr, alloc_size) = alloc_buffer(256).expect("allocation failed");
        let data = b"world";

        unsafe {
            write_payload(ptr, 10, data);
            let read_back = read_payload(ptr, 10, data.len() as u32);
            assert_eq!(read_back, data);

            // First 10 bytes should still be zero (from alloc_zeroed)
            let zeroes = read_payload(ptr, 0, 10);
            assert_eq!(zeroes, &[0u8; 10]);
        }

        unsafe { dealloc_buffer(ptr, alloc_size) };
    }

    #[test]
    fn test_zero_payload() {
        let (ptr, alloc_size) = alloc_buffer(256).expect("allocation failed");

        unsafe {
            write_payload(ptr, 0, b"non-zero data here");
            zero_payload(ptr, 256);
            let read_back = read_payload(ptr, 0, 256);
            assert!(read_back.iter().all(|&b| b == 0));
        }

        unsafe { dealloc_buffer(ptr, alloc_size) };
    }

    #[test]
    fn test_zero_payload_leaves_what_follows_alone() {
        let (ptr, alloc_size) = alloc_buffer(256).expect("allocation failed");

        // SAFETY: ptr was just allocated with this capacity, and we own it.
        unsafe {
            write_payload(ptr, 0, &[0xAB; 256]);
            zero_payload(ptr, 100);
            assert!(read_payload(ptr, 0, 100).iter().all(|&b| b == 0));
            assert!(read_payload(ptr, 100, 156).iter().all(|&b| b == 0xAB));

            zero_payload_range(ptr, 120, 130);
            assert!(read_payload(ptr, 100, 20).iter().all(|&b| b == 0xAB));
            assert!(read_payload(ptr, 120, 10).iter().all(|&b| b == 0));
            assert!(read_payload(ptr, 130, 126).iter().all(|&b| b == 0xAB));
            dealloc_buffer(ptr, alloc_size);
        }
    }

    #[test]
    fn test_alloc_buffer_uninit_holds_what_is_written() {
        let (ptr, alloc_size) = alloc_buffer_uninit(4096).expect("allocation failed");
        assert_eq!(alloc_size, HEADER_SIZE + 4096);

        // SAFETY: ptr was just allocated with this capacity, we own it, and
        // only the bytes written are read.
        unsafe {
            write_payload(ptr, 0, b"written");
            assert_eq!(read_payload(ptr, 0, 7), b"written");
            dealloc_buffer(ptr, alloc_size);
        }

        assert!(alloc_buffer_uninit(MAX_BUFFER_SIZE + 1).is_none());
    }

    #[test]
    fn test_reference_count_reports_the_last_reference() {
        // Uninitialized, so that `init_refs` is what gives the count a value.
        let (ptr, alloc_size) = alloc_buffer_uninit(256).expect("allocation failed");

        // SAFETY: ptr was just allocated and this thread is its only user.
        unsafe {
            init_refs(ptr);
            assert_eq!(other_refs(ptr), 0);

            assert!(try_add_ref(ptr));
            assert!(try_add_ref(ptr));
            assert_eq!(other_refs(ptr), 2);

            assert!(!drop_ref(ptr), "two references remain");
            assert!(!drop_ref(ptr), "one reference remains");
            assert_eq!(other_refs(ptr), 0);
            assert!(drop_ref(ptr), "this was the last reference");

            dealloc_buffer(ptr, alloc_size);
        }
    }

    #[test]
    fn test_reference_count_refuses_to_overflow() {
        let (ptr, alloc_size) = alloc_buffer(256).expect("allocation failed");

        // SAFETY: ptr was just allocated and this thread is its only user.
        unsafe {
            init_refs(ptr);
            refs(ptr).store(u32::MAX, Ordering::Relaxed);
            assert!(!try_add_ref(ptr), "the count must not wrap to zero");
            assert_eq!(refs(ptr).load(Ordering::Relaxed), u32::MAX);
            dealloc_buffer(ptr, alloc_size);
        }
    }

    #[test]
    fn test_reference_count_and_payload_do_not_overlap() {
        let (ptr, alloc_size) = alloc_buffer(256).expect("allocation failed");

        // SAFETY: ptr was just allocated with this capacity, and we own it.
        unsafe {
            init_refs(ptr);
            write_payload(ptr, 0, &[0xFF; 256]);
            assert_eq!(other_refs(ptr), 0);
            zero_payload(ptr, 256);
            assert_eq!(other_refs(ptr), 0);
            assert!(try_add_ref(ptr));
            assert!(read_payload(ptr, 0, 256).iter().all(|&b| b == 0));
            dealloc_buffer(ptr, alloc_size);
        }
    }

    #[test]
    fn test_payload_alignment() {
        let (ptr, alloc_size) = alloc_buffer(256).expect("allocation failed");
        // SAFETY: ptr is valid.
        let payload_addr = unsafe { ptr.as_ptr().add(HEADER_SIZE) } as usize;
        assert_eq!(
            payload_addr % PAYLOAD_ALIGNMENT,
            0,
            "payload is not aligned to {PAYLOAD_ALIGNMENT} bytes"
        );
        unsafe { dealloc_buffer(ptr, alloc_size) };
    }

    #[test]
    fn test_alloc_buffer_zero_capacity() {
        // Zero-capacity buffer is valid (header-only)
        let result = alloc_buffer(0);
        assert!(result.is_some());
        let (ptr, alloc_size) = result.unwrap();
        assert!(alloc_size >= HEADER_SIZE);
        unsafe { dealloc_buffer(ptr, alloc_size) };
    }
}
