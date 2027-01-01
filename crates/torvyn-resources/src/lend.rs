//! Payload bytes lent out of a buffer.
//!
//! [`PayloadRef`] is how a payload is read without first being copied into
//! memory of the reader's own. It is a counted reference to the buffer's
//! memory (see [`crate::buffer`]), not to its entry in the resource table, so
//! the two have separate lives: a buffer can be released, or reclaimed by
//! force from another thread, while some of its bytes are lent, and the bytes
//! stay readable until the [`PayloadRef`] is dropped.

use std::fmt;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::Arc;

use crate::buffer;
use crate::handle::{PoolTier, ResourceEntry};
use crate::manager::DefaultResourceManager;

/// A buffer's memory, with what it takes to give it back.
///
/// The resource table and each [`PayloadRef`] hold one of these for every
/// reference they have to the memory, and give that reference up through
/// [`DefaultResourceManager::drop_memory_ref`].
#[derive(Clone, Copy)]
pub(crate) struct BufferMemory {
    /// Start of the allocation.
    pub(crate) ptr: NonNull<u8>,
    /// Total allocation size.
    pub(crate) alloc_size: usize,
    /// The pool the memory belongs to.
    pub(crate) tier: PoolTier,
    /// Whether it came from the system allocator instead of that pool.
    pub(crate) is_fallback: bool,
    /// How many bytes, from the start of the payload, may hold data, and have
    /// to be scrubbed before the memory is used again.
    ///
    /// Every holder's copy of this agrees with the entry's `payload_len` by
    /// the time it matters, because a buffer cannot be written while any of
    /// its bytes are lent.
    pub(crate) written: u32,
}

impl BufferMemory {
    /// The memory behind a live resource entry.
    #[inline]
    pub(crate) fn of(entry: &ResourceEntry) -> Self {
        Self {
            ptr: entry.buffer_ptr,
            alloc_size: entry.alloc_size,
            tier: entry.pool_tier,
            is_fallback: entry.flags.is_fallback,
            written: entry.payload_len,
        }
    }
}

/// Payload bytes lent from a buffer, readable in place.
///
/// Returned by [`DefaultResourceManager::lend_payload`]. Dereferences to the
/// bytes that were asked for, which do not change and do not move while it
/// lives: the buffer refuses to be written, and its memory is not returned to
/// the pool until every `PayloadRef` to it has been dropped, even if the buffer
/// itself is released first.
///
/// # Examples
/// ```
/// use std::sync::Arc;
/// use torvyn_resources::{DefaultResourceManager, OwnerId};
/// use torvyn_types::FlowId;
///
/// let manager = Arc::new(DefaultResourceManager::new_for_testing());
/// let flow = FlowId::new(1);
/// let buffer = manager.allocate(OwnerId::Host, 64, flow).unwrap();
/// manager
///     .write_payload(buffer, OwnerId::Host, 0, b"hello, torvyn", flow)
///     .unwrap();
///
/// let word = manager.lend_payload(buffer, 7, 6, flow).unwrap();
/// manager.release(buffer, OwnerId::Host).unwrap();
/// assert_eq!(&*word, b"torvyn");
/// ```
pub struct PayloadRef {
    manager: Arc<DefaultResourceManager>,
    /// This value's own reference to the memory.
    memory: BufferMemory,
    offset: u32,
    len: u32,
}

// SAFETY: A `PayloadRef` is a counted reference to memory nobody writes while
// the reference exists, so its bytes can be read from, and the reference given
// up on, any thread. The count is atomic, and the manager is `Send + Sync`.
unsafe impl Send for PayloadRef {}
// SAFETY: As above. A shared `PayloadRef` only allows reading.
unsafe impl Sync for PayloadRef {}

impl PayloadRef {
    /// Wrap a reference to a buffer's memory, already counted, as the bytes
    /// `offset..offset + len` of its payload.
    ///
    /// # Safety
    /// - The caller must hold a reference to `memory`, and hands it over.
    /// - `offset + len` must not exceed `memory.written`, and that many payload
    ///   bytes must have been written.
    /// - Nothing may write the buffer until the reference is given up.
    #[inline]
    pub(crate) unsafe fn new(
        manager: Arc<DefaultResourceManager>,
        memory: BufferMemory,
        offset: u32,
        len: u32,
    ) -> Self {
        debug_assert!(u64::from(offset) + u64::from(len) <= u64::from(memory.written));
        Self {
            manager,
            memory,
            offset,
            len,
        }
    }
}

impl Deref for PayloadRef {
    type Target = [u8];

    /// # HOT PATH — called per payload read.
    #[inline]
    fn deref(&self) -> &[u8] {
        // SAFETY: This value's reference keeps the memory allocated, and the
        // rest was promised to `new`: the range is in bounds and written, and
        // nothing writes it while the reference is held.
        unsafe { buffer::read_payload(self.memory.ptr, self.offset, self.len) }
    }
}

impl Drop for PayloadRef {
    /// Return the buffer's memory if the buffer was released meanwhile and
    /// nothing else has it on loan.
    fn drop(&mut self) {
        // SAFETY: `new` was handed this reference, and it is given up once,
        // here. Nothing reads through `self` afterwards.
        unsafe { self.manager.drop_memory_ref(self.memory) };
    }
}

impl fmt::Debug for PayloadRef {
    /// Describes which bytes are lent, not what they are: a payload is the
    /// user's data and does not belong in a log.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PayloadRef")
            .field("offset", &self.offset)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU32;

    use torvyn_types::{BufferHandle, ComponentId, FlowId, NoopEventSink, ResourceError};

    use crate::handle::OwnerId;
    use crate::manager::ResourceManagerConfig;
    use crate::pool::TierConfig;

    const FLOW: FlowId = FlowId::new(1);

    /// A manager with few buffers, so that a pool's count of free ones says
    /// where a buffer's memory is.
    fn manager() -> Arc<DefaultResourceManager> {
        let tier = |tier, pool_size| TierConfig {
            tier,
            pool_size,
            preallocate: tier != PoolTier::Huge,
        };
        let config = ResourceManagerConfig {
            table_capacity: 64,
            pool_configs: [
                tier(PoolTier::Small, 4),
                tier(PoolTier::Medium, 2),
                tier(PoolTier::Large, 1),
                tier(PoolTier::Huge, 1),
            ],
            ..ResourceManagerConfig::default()
        };
        let manager = Arc::new(DefaultResourceManager::new(config, Arc::new(NoopEventSink)));
        manager.register_flow(FLOW);
        manager
    }

    /// A host-owned buffer holding `payload`.
    fn buffer_of(manager: &DefaultResourceManager, payload: &[u8]) -> BufferHandle {
        let capacity = u32::try_from(payload.len()).expect("a small payload");
        let handle = manager
            .allocate(OwnerId::Host, capacity, FLOW)
            .expect("allocate");
        manager
            .write_payload(handle, OwnerId::Host, 0, payload, FLOW)
            .expect("write");
        handle
    }

    fn free_small_buffers(manager: &DefaultResourceManager) -> u32 {
        manager.pool_metrics(PoolTier::Small).available
    }

    #[test]
    fn lent_bytes_are_the_ones_asked_for_and_count_as_one_copy() {
        let manager = manager();
        let handle = buffer_of(&manager, b"hello, torvyn");
        let before = manager.flow_copy_stats(FLOW);

        let word = manager.lend_payload(handle, 7, 6, FLOW).expect("lend");
        assert_eq!(&*word, b"torvyn");

        let after = manager.flow_copy_stats(FLOW);
        assert_eq!(after.total_copy_ops - before.total_copy_ops, 1);
        assert_eq!(after.total_payload_bytes - before.total_payload_bytes, 6);

        // Looking at the bytes, and giving them back, copy nothing.
        assert_eq!(word.len(), 6);
        drop(word);
        assert_eq!(
            manager.flow_copy_stats(FLOW).total_copy_ops,
            after.total_copy_ops
        );
    }

    #[test]
    fn lent_bytes_are_the_buffers_own() {
        let manager = manager();
        let handle = buffer_of(&manager, &[7; 200]);

        let all = manager.lend_payload(handle, 0, 200, FLOW).expect("lend");
        let tail = manager.lend_payload(handle, 150, 50, FLOW).expect("lend");

        // Not copies of each other or of the buffer: the same memory.
        assert_eq!(all[150..].as_ptr(), tail.as_ptr());
    }

    #[test]
    fn a_range_past_the_payload_is_refused_and_not_counted() {
        let manager = manager();
        let handle = buffer_of(&manager, &[7; 100]);
        let before = manager.flow_copy_stats(FLOW).total_copy_ops;

        for (offset, length) in [(0, 101), (100, 1), (50, 51), (101, 0), (u32::MAX, u32::MAX)] {
            let refused = manager.lend_payload(handle, offset, length, FLOW);
            assert!(
                matches!(refused, Err(ResourceError::OutOfBounds { .. })),
                "{offset}+{length}: {refused:?}"
            );
        }
        assert_eq!(manager.flow_copy_stats(FLOW).total_copy_ops, before);

        // A refusal takes no reference, so the buffer is still writable...
        manager
            .write_payload(handle, OwnerId::Host, 0, &[8; 100], FLOW)
            .expect("nothing is lent");
        // ...and everything up to the end can still be lent, nothing included.
        assert_eq!(
            &*manager.lend_payload(handle, 0, 100, FLOW).expect("lend"),
            &[8; 100]
        );
        assert!(manager
            .lend_payload(handle, 100, 0, FLOW)
            .expect("lend")
            .is_empty());
    }

    #[test]
    fn nothing_can_be_lent_from_a_released_buffer() {
        let manager = manager();
        let handle = buffer_of(&manager, &[7; 100]);
        manager.release(handle, OwnerId::Host).expect("release");

        assert!(manager.lend_payload(handle, 0, 1, FLOW).is_err());
        assert_eq!(free_small_buffers(&manager), 4);
    }

    /// Every way a buffer can be let go of while some of it is lent.
    #[test]
    fn lent_bytes_outlive_their_buffer_however_it_goes() {
        type LetGo = fn(&DefaultResourceManager, BufferHandle, ComponentId);
        let ways: [(&str, LetGo); 3] = [
            ("release", |manager, handle, owner| {
                manager
                    .release(handle, OwnerId::Component(owner))
                    .expect("release");
            }),
            ("force_reclaim", |manager, _, owner| {
                assert_eq!(manager.force_reclaim(owner).len(), 1);
            }),
            ("reclaim_flow_buffers", |manager, _, _| {
                assert_eq!(manager.reclaim_flow_buffers(FLOW).returned_to_pool, 1);
            }),
        ];

        for (way, let_go) in ways {
            let manager = manager();
            let owner = ComponentId::new(3);
            manager.register_component(owner, None);
            let handle = buffer_of(&manager, &[7; 100]);
            manager
                .transfer_ownership(handle, OwnerId::Host, OwnerId::Component(owner))
                .expect("transfer");

            let lent = manager.lend_payload(handle, 0, 100, FLOW).expect("lend");
            let address = lent.as_ptr();
            let_go(&manager, handle, owner);

            // The buffer is gone, and its memory is not free yet.
            assert_eq!(manager.live_resource_count(), 0, "{way}");
            assert!(manager.inspect(handle).is_err(), "{way}");
            assert_eq!(free_small_buffers(&manager), 3, "{way}");

            // So nobody else can be given it, and the bytes stay as they were.
            let others: Vec<_> = (0..4).map(|_| buffer_of(&manager, &[9; 100])).collect();
            for other in &others {
                let theirs = manager.lend_payload(*other, 0, 100, FLOW).expect("lend");
                assert_ne!(theirs.as_ptr(), address, "{way}");
            }
            assert_eq!(&*lent, &[7; 100], "{way}");
            for other in others {
                manager.release(other, OwnerId::Host).expect("release");
            }

            drop(lent);
            assert_eq!(free_small_buffers(&manager), 4, "{way}");
        }
    }

    #[test]
    fn memory_returns_with_the_last_of_several_loans() {
        let manager = manager();
        let handle = buffer_of(&manager, &[7; 100]);
        let first = manager.lend_payload(handle, 0, 10, FLOW).expect("lend");
        let second = manager.lend_payload(handle, 10, 90, FLOW).expect("lend");

        drop(first);
        manager.release(handle, OwnerId::Host).expect("release");
        assert_eq!(free_small_buffers(&manager), 3);
        assert_eq!(&*second, &[7; 90]);

        drop(second);
        assert_eq!(free_small_buffers(&manager), 4);
    }

    #[test]
    fn giving_bytes_back_leaves_a_live_buffer_alone() {
        let manager = manager();
        let handle = buffer_of(&manager, &[7; 100]);

        drop(manager.lend_payload(handle, 0, 100, FLOW).expect("lend"));

        assert_eq!(manager.live_resource_count(), 1);
        assert_eq!(free_small_buffers(&manager), 3);
        assert_eq!(
            &*manager.lend_payload(handle, 0, 100, FLOW).expect("lend"),
            &[7; 100]
        );
    }

    #[test]
    fn a_buffer_cannot_be_written_while_any_of_it_is_lent() {
        let manager = manager();
        let handle = buffer_of(&manager, &[7; 100]);
        let first = manager.lend_payload(handle, 0, 10, FLOW).expect("lend");
        let second = manager.lend_payload(handle, 0, 10, FLOW).expect("lend");
        let write = |offset| manager.write_payload(handle, OwnerId::Host, offset, &[9; 4], FLOW);

        // Not even bytes that are not themselves lent: `written` is what the
        // last holder scrubs, and every holder has to agree on it.
        for offset in [0, 50, 100] {
            match write(offset) {
                Err(ResourceError::BorrowsOutstanding { borrow_count, .. }) => {
                    assert_eq!(borrow_count, 2);
                }
                other => panic!("a write at {offset} while lent: {other:?}"),
            }
        }
        assert_eq!(manager.payload_len(handle).expect("length"), 100);

        drop(first);
        assert!(write(0).is_err(), "one loan is still out");
        drop(second);
        write(100).expect("nothing is lent");
        assert_eq!(manager.payload_len(handle).expect("length"), 104);
    }

    /// Lending is reading. It gets in the way of nothing but a write.
    #[test]
    fn a_lent_buffer_can_still_be_read_shared_and_handed_on() {
        let manager = manager();
        let (producer, consumer) = (ComponentId::new(1), ComponentId::new(2));
        manager.register_component(producer, None);
        let handle = buffer_of(&manager, &[7; 100]);
        let lent = manager.lend_payload(handle, 0, 100, FLOW).expect("lend");

        manager
            .transfer_ownership(handle, OwnerId::Host, OwnerId::Component(producer))
            .expect("transfer");
        manager
            .set_content_type(handle, OwnerId::Component(producer), "text/plain")
            .expect("relabel");
        manager
            .transfer_ownership(handle, OwnerId::Component(producer), OwnerId::Host)
            .expect("transfer back");
        manager.borrow_start(handle, consumer).expect("borrow");
        assert_eq!(
            manager
                .read_payload(handle, OwnerId::Host, 0, 100, FLOW)
                .expect("read"),
            [7; 100]
        );
        manager.borrow_end(handle, consumer).expect("return");
        manager
            .share(handle, OwnerId::Host, NonZeroU32::new(2).expect("two"))
            .expect("share");
        manager.release(handle, OwnerId::Host).expect("first");
        manager.release(handle, OwnerId::Host).expect("last");

        assert_eq!(&*lent, &[7; 100]);
        drop(lent);
        assert_eq!(free_small_buffers(&manager), 4);
    }

    /// A buffer that came from the system allocator goes back to it, and there
    /// is no pool to keep its memory mapped if that happens too soon.
    #[test]
    fn bytes_lent_from_a_fallback_buffer_outlive_it() {
        let manager = manager();
        let payload = vec![7u8; 70_000];
        let handle = buffer_of(&manager, &payload);
        assert!(manager.inspect(handle).expect("inspect").is_fallback);

        let lent = manager.lend_payload(handle, 0, 70_000, FLOW).expect("lend");
        manager.release(handle, OwnerId::Host).expect("release");
        assert_eq!(&*lent, &payload[..]);
    }

    #[test]
    fn lent_bytes_keep_the_manager_and_its_pools_alive() {
        let manager = manager();
        let handle = buffer_of(&manager, &[7; 100]);
        let lent = manager.lend_payload(handle, 0, 100, FLOW).expect("lend");

        drop(manager);
        assert_eq!(&*lent, &[7; 100]);
    }

    #[test]
    fn debug_output_does_not_show_the_payload() {
        let manager = manager();
        let handle = buffer_of(&manager, b"a secret");
        let lent = manager.lend_payload(handle, 2, 6, FLOW).expect("lend");

        assert_eq!(format!("{lent:?}"), "PayloadRef { offset: 2, len: 6, .. }");
    }

    #[test]
    fn lent_bytes_can_cross_threads() {
        fn assert_send_sync<T: Send + Sync + 'static>() {}
        assert_send_sync::<PayloadRef>();

        let manager = manager();
        let handle = buffer_of(&manager, &[7; 100]);
        let lent = manager.lend_payload(handle, 0, 100, FLOW).expect("lend");
        manager.release(handle, OwnerId::Host).expect("release");

        std::thread::spawn(move || {
            assert_eq!(&*lent, &[7; 100]);
        })
        .join()
        .expect("the reader found its bytes intact");
        assert_eq!(free_small_buffers(&manager), 4);
    }

    /// A writer that waits for a loan to end, with nothing but the buffer's own
    /// count to tell it that it has. Under Miri, a count that did not order the
    /// reader's last read before the write would be a data race.
    #[test]
    fn a_write_after_a_loan_ends_follows_every_read_of_it() {
        let rounds = if cfg!(miri) { 20 } else { 2_000 };
        let manager = manager();
        let handle = buffer_of(&manager, &[0; 64]);

        for round in 1..=rounds {
            let byte = u8::try_from(round % 251).expect("below 251");
            let was = manager
                .read_payload(handle, OwnerId::Host, 0, 1, FLOW)
                .expect("read")[0];
            let lent = manager.lend_payload(handle, 0, 64, FLOW).expect("lend");
            std::thread::scope(|scope| {
                scope.spawn(move || assert_eq!(&*lent, &[was; 64]));
                while let Err(refused) =
                    manager.write_payload(handle, OwnerId::Host, 0, &[byte; 64], FLOW)
                {
                    assert!(
                        matches!(refused, ResourceError::BorrowsOutstanding { .. }),
                        "{refused}"
                    );
                    std::thread::yield_now();
                }
            });
        }
    }

    /// Readers hold loans while the buffers they came from are released and
    /// their memory reused for other payloads as fast as the pool allows.
    ///
    /// Each payload is one repeated byte, different from its neighbours', so a
    /// reader whose memory was scrubbed or handed on under it sees a byte that
    /// is not its own. There are fewer buffers than threads want, so memory is
    /// reused at once. Run under Miri as well, this also checks the count's
    /// memory ordering: a missing one is a data race between a reader and the
    /// scrub.
    #[test]
    fn readers_never_see_another_payload() {
        const WRITERS: u8 = 3;
        let rounds: u32 = if cfg!(miri) { 40 } else { 20_000 };
        let manager = manager();

        std::thread::scope(|scope| {
            for writer in 0..WRITERS {
                let (send, receive) = std::sync::mpsc::sync_channel::<(PayloadRef, u8)>(2);
                scope.spawn(move || {
                    for (lent, byte) in receive {
                        assert!(
                            lent.iter().all(|&b| b == byte),
                            "a payload of {byte} changed while it was lent"
                        );
                    }
                });

                let manager = &manager;
                scope.spawn(move || {
                    for round in 0..rounds {
                        // Never zero, which is what scrubbed memory holds.
                        let byte = 1 + writer * 80 + u8::try_from(round % 80).expect("below 80");
                        let handle = buffer_of(manager, &[byte; 200]);
                        let lent = manager.lend_payload(handle, 0, 200, FLOW).expect("lend");
                        send.send((lent, byte)).expect("the reader is listening");
                        manager.release(handle, OwnerId::Host).expect("release");
                    }
                });
            }
        });

        assert_eq!(manager.live_resource_count(), 0);
        assert_eq!(free_small_buffers(&manager), 4, "every buffer came back");
    }
}
