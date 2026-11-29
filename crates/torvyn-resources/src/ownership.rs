//! Ownership state machine enforcement.
//!
//! Validates every resource state transition against the legal transition table.
//! Per Doc 03, Section 3.2-3.3, with leases deferred per Doc 10 MR-09.
//!
//! Phase 0 states: Pooled, Owned, Borrowed, Transit, Freed.
//!
//! # Legal Transitions (Phase 0)
//! - Pooled → Owned (allocate)
//! - Owned → Borrowed (borrow_start)
//! - Owned → Transit (begin_transfer)
//! - Owned → Pooled (release)
//! - Owned → Freed (force reclaim / shutdown)
//! - Borrowed → Owned (borrow_end, when count reaches 0)
//! - Borrowed → Borrowed (additional borrow)
//! - Transit → Owned (complete_transfer)
//! - Any → Freed (force reclaim / shutdown)
//!
//! # Shared buffers
//! Fan-out delivers one buffer to several consumers.
//! [`share`](crate::ownership::share) records how many holders the buffer
//! has, without changing its state: it stays `Owned` by its owner, and every
//! holder releases it through
//! [`release_to_pool`](crate::ownership::release_to_pool). Each release but
//! the last retires one holder and leaves the buffer live; the last one
//! returns it to the pool. While shared, a buffer cannot be transferred here,
//! and the manager refuses to write or relabel it, which is what keeps every
//! holder reading the same bytes.

use std::num::NonZeroU32;

use torvyn_types::{BufferHandle, ResourceError, ResourceState};

use crate::error;
use crate::handle::{OwnerId, ResourceEntry};

/// Validate and perform a borrow_start transition.
///
/// Preconditions:
/// - Entry state must be Owned or Borrowed.
/// - Caller must not be the owner (borrowing from yourself is a no-op).
///
/// Postconditions:
/// - State is Borrowed.
/// - borrow_count is incremented.
///
/// # HOT PATH — called per `borrow<buffer>` invocation.
pub fn borrow_start(
    handle: BufferHandle,
    entry: &mut ResourceEntry,
    _borrower: torvyn_types::ComponentId,
) -> error::Result<()> {
    match entry.state {
        ResourceState::Owned | ResourceState::Borrowed => {
            entry.borrow_count += 1;
            entry.state = ResourceState::Borrowed;
            Ok(())
        }
        ResourceState::Pooled => Err(error::not_allocated(handle)),
        _ => Err(ResourceError::StaleHandle {
            handle: handle.resource_id(),
        }),
    }
}

/// Validate and perform a borrow_end transition.
///
/// Preconditions:
/// - Entry state must be Borrowed.
/// - borrow_count must be > 0.
///
/// Postconditions:
/// - borrow_count is decremented.
/// - If borrow_count reaches 0, state transitions to Owned.
///
/// # HOT PATH — called when component function returns.
pub fn borrow_end(
    handle: BufferHandle,
    entry: &mut ResourceEntry,
    _borrower: torvyn_types::ComponentId,
) -> error::Result<()> {
    match entry.state {
        ResourceState::Borrowed => {
            if entry.borrow_count == 0 {
                // Shouldn't happen — Borrowed state with zero borrows is invalid.
                return Err(ResourceError::StaleHandle {
                    handle: handle.resource_id(),
                });
            }
            entry.borrow_count -= 1;
            if entry.borrow_count == 0 {
                entry.state = ResourceState::Owned;
            }
            Ok(())
        }
        _ => Err(ResourceError::StaleHandle {
            handle: handle.resource_id(),
        }),
    }
}

/// Validate and record that a buffer is held by `holders` holders.
///
/// A buffer delivered to several consumers is not copied per consumer; each
/// one holds the same buffer and releases it when it is done. This records how
/// many releases the buffer must see before it returns to the pool. The state
/// and owner are unchanged: the buffer stays `Owned` by `caller`.
///
/// A buffer is shared once, by its owner, at the point it is handed out —
/// a holder that only borrows it cannot hand it on. Sharing a buffer that is
/// already shared would make the holder count ambiguous, so it is refused.
/// Sharing an unshared buffer with a single holder leaves it as it was.
///
/// Preconditions:
/// - Entry state must be Owned or Borrowed (allocated, and not in transit).
/// - Caller must be the current owner.
/// - The buffer must not already be shared.
///
/// Postconditions:
/// - `entry.holders() == holders`.
///
/// # WARM PATH — called once per element delivered to more than one stream.
pub fn share(
    handle: BufferHandle,
    entry: &mut ResourceEntry,
    caller: OwnerId,
    holders: NonZeroU32,
) -> error::Result<()> {
    match entry.state {
        ResourceState::Owned | ResourceState::Borrowed => {}
        ResourceState::Pooled => return Err(error::not_allocated(handle)),
        _ => return Err(error::stale_handle(handle)),
    }

    if entry.owner != caller {
        return Err(error::not_owner(
            handle,
            &format!("{}", entry.owner),
            &format!("{}", caller),
        ));
    }

    if entry.is_shared() {
        return Err(error::shared_buffer(handle, entry.holders()));
    }

    entry.extra_holders = holders.get() - 1;
    Ok(())
}

/// Validate and perform an ownership transfer start (Owned → Transit).
///
/// Preconditions:
/// - Entry state must be Owned.
/// - Caller must be the current owner.
/// - No outstanding borrows.
/// - The buffer is not shared.
///
/// Postconditions:
/// - State is Transit.
/// - Owner is OwnerId::Transit.
///
/// # HOT PATH — called per cross-component transfer.
pub fn begin_transfer(
    handle: BufferHandle,
    entry: &mut ResourceEntry,
    caller: OwnerId,
) -> error::Result<()> {
    if entry.state != ResourceState::Owned {
        return match entry.state {
            ResourceState::Borrowed => Err(error::borrows_outstanding(handle, entry.borrow_count)),
            ResourceState::Pooled => Err(error::not_allocated(handle)),
            _ => Err(error::stale_handle(handle)),
        };
    }

    if entry.owner != caller {
        return Err(error::not_owner(
            handle,
            &format!("{}", entry.owner),
            &format!("{}", caller),
        ));
    }

    if entry.borrow_count > 0 {
        return Err(error::borrows_outstanding(handle, entry.borrow_count));
    }

    // A new owner could free or rewrite a buffer the other holders have not
    // finished reading.
    if entry.is_shared() {
        return Err(error::shared_buffer(handle, entry.holders()));
    }

    entry.state = ResourceState::Transit;
    entry.owner = OwnerId::Transit;
    Ok(())
}

/// Validate and perform an ownership transfer completion (Transit → Owned).
///
/// Preconditions:
/// - Entry state must be Transit.
///
/// Postconditions:
/// - State is Owned.
/// - Owner is set to the new owner.
///
/// # HOT PATH
pub fn complete_transfer(
    handle: BufferHandle,
    entry: &mut ResourceEntry,
    new_owner: OwnerId,
) -> error::Result<()> {
    if entry.state != ResourceState::Transit {
        return Err(error::stale_handle(handle));
    }

    entry.state = ResourceState::Owned;
    entry.owner = new_owner;
    Ok(())
}

/// What a release did to the buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    /// The last holder released the buffer. It is now `Pooled`, and the
    /// caller must return its allocation to the pool.
    Pooled,
    /// Other holders still share the buffer, so it stays `Owned` and live.
    Retained {
        /// How many holders still have to release it.
        holders: u32,
    },
}

/// Validate and perform a release: retire one holder, and return the buffer
/// to the pool if it was the last (Owned → Pooled).
///
/// Preconditions:
/// - Entry state must be Owned.
/// - Caller must be the owner.
/// - No outstanding borrows.
///
/// Postconditions:
/// - Returns [`Release::Pooled`] and the state is Pooled if no other holder
///   shared the buffer.
/// - Otherwise returns [`Release::Retained`], one fewer holder shares it, and
///   the state is still Owned.
///
/// # WARM PATH
pub fn release_to_pool(
    handle: BufferHandle,
    entry: &mut ResourceEntry,
    caller: OwnerId,
) -> error::Result<Release> {
    if entry.state != ResourceState::Owned {
        return match entry.state {
            ResourceState::Borrowed => Err(error::borrows_outstanding(handle, entry.borrow_count)),
            ResourceState::Pooled => Err(error::not_allocated(handle)),
            _ => Err(error::stale_handle(handle)),
        };
    }

    if entry.owner != caller {
        return Err(error::not_owner(
            handle,
            &format!("{}", entry.owner),
            &format!("{}", caller),
        ));
    }

    if entry.borrow_count > 0 {
        return Err(error::borrows_outstanding(handle, entry.borrow_count));
    }

    if entry.is_shared() {
        entry.extra_holders -= 1;
        return Ok(Release::Retained {
            holders: entry.holders(),
        });
    }

    entry.state = ResourceState::Pooled;
    Ok(Release::Pooled)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handle::{BufferFlags, ContentType, PoolTier};
    use torvyn_types::{ComponentId, FlowId, ResourceId, ResourceState};

    fn test_entry(state: ResourceState, owner: OwnerId) -> ResourceEntry {
        ResourceEntry {
            generation: 1,
            state,
            owner,
            borrow_count: 0,
            extra_holders: 0,
            buffer_ptr: std::ptr::NonNull::dangling(),
            alloc_size: 320,
            payload_capacity: 256,
            payload_len: 0,
            pool_tier: PoolTier::Small,
            flags: BufferFlags::default(),
            content_type: ContentType::empty(),
            flow_id: FlowId::new(1),
            created_at_ns: 0,
        }
    }

    fn test_handle() -> BufferHandle {
        BufferHandle::new(ResourceId::new(0, 1))
    }

    // --- borrow_start ---

    #[test]
    fn test_borrow_start_from_owned() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        borrow_start(handle, &mut entry, ComponentId::new(1)).unwrap();
        assert_eq!(entry.state, ResourceState::Borrowed);
        assert_eq!(entry.borrow_count, 1);
    }

    #[test]
    fn test_borrow_start_additional_borrow() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        borrow_start(handle, &mut entry, ComponentId::new(1)).unwrap();
        borrow_start(handle, &mut entry, ComponentId::new(2)).unwrap();
        assert_eq!(entry.state, ResourceState::Borrowed);
        assert_eq!(entry.borrow_count, 2);
    }

    #[test]
    fn test_borrow_start_from_pooled_fails() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Pooled, OwnerId::Host);
        let result = borrow_start(handle, &mut entry, ComponentId::new(1));
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ResourceError::NotAllocated { .. }
        ));
    }

    // --- borrow_end ---

    #[test]
    fn test_borrow_end_single() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        borrow_start(handle, &mut entry, ComponentId::new(1)).unwrap();
        borrow_end(handle, &mut entry, ComponentId::new(1)).unwrap();
        assert_eq!(entry.state, ResourceState::Owned);
        assert_eq!(entry.borrow_count, 0);
    }

    #[test]
    fn test_borrow_end_multiple() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        borrow_start(handle, &mut entry, ComponentId::new(1)).unwrap();
        borrow_start(handle, &mut entry, ComponentId::new(2)).unwrap();
        borrow_end(handle, &mut entry, ComponentId::new(1)).unwrap();
        assert_eq!(entry.state, ResourceState::Borrowed);
        assert_eq!(entry.borrow_count, 1);
        borrow_end(handle, &mut entry, ComponentId::new(2)).unwrap();
        assert_eq!(entry.state, ResourceState::Owned);
    }

    // --- begin_transfer ---

    #[test]
    fn test_begin_transfer_success() {
        let handle = test_handle();
        let owner = OwnerId::Component(ComponentId::new(1));
        let mut entry = test_entry(ResourceState::Owned, owner);
        begin_transfer(handle, &mut entry, owner).unwrap();
        assert_eq!(entry.state, ResourceState::Transit);
        assert_eq!(entry.owner, OwnerId::Transit);
    }

    #[test]
    fn test_begin_transfer_wrong_owner_fails() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        let result = begin_transfer(handle, &mut entry, OwnerId::Component(ComponentId::new(99)));
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ResourceError::NotOwner { .. }
        ));
    }

    #[test]
    fn test_begin_transfer_with_borrows_fails() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        borrow_start(handle, &mut entry, ComponentId::new(1)).unwrap();
        // State is Borrowed now, which should also fail:
        let result = begin_transfer(handle, &mut entry, OwnerId::Host);
        assert!(result.is_err());
    }

    // --- complete_transfer ---

    #[test]
    fn test_complete_transfer_success() {
        let handle = test_handle();
        let owner = OwnerId::Component(ComponentId::new(1));
        let new_owner = OwnerId::Component(ComponentId::new(2));
        let mut entry = test_entry(ResourceState::Owned, owner);
        begin_transfer(handle, &mut entry, owner).unwrap();
        complete_transfer(handle, &mut entry, new_owner).unwrap();
        assert_eq!(entry.state, ResourceState::Owned);
        assert_eq!(entry.owner, new_owner);
    }

    #[test]
    fn test_complete_transfer_not_in_transit_fails() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        let result = complete_transfer(handle, &mut entry, OwnerId::Component(ComponentId::new(2)));
        assert!(result.is_err());
    }

    // --- release_to_pool ---

    #[test]
    fn test_release_to_pool_success() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        let outcome = release_to_pool(handle, &mut entry, OwnerId::Host).unwrap();
        assert_eq!(outcome, Release::Pooled);
        assert_eq!(entry.state, ResourceState::Pooled);
    }

    #[test]
    fn test_release_to_pool_wrong_owner_fails() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        let result = release_to_pool(handle, &mut entry, OwnerId::Component(ComponentId::new(5)));
        assert!(result.is_err());
    }

    #[test]
    fn test_release_to_pool_with_borrows_fails() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        borrow_start(handle, &mut entry, ComponentId::new(1)).unwrap();
        let result = release_to_pool(handle, &mut entry, OwnerId::Host);
        assert!(result.is_err());
    }

    #[test]
    fn test_release_to_pool_already_pooled_fails() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Pooled, OwnerId::Host);
        let result = release_to_pool(handle, &mut entry, OwnerId::Host);
        assert!(result.is_err());
    }

    // --- full lifecycle ---

    #[test]
    fn test_full_lifecycle_allocate_borrow_release() {
        let handle = test_handle();
        let owner = OwnerId::Component(ComponentId::new(1));
        let mut entry = test_entry(ResourceState::Owned, owner);

        // Borrow
        borrow_start(handle, &mut entry, ComponentId::new(2)).unwrap();
        assert_eq!(entry.state, ResourceState::Borrowed);

        // Return borrow
        borrow_end(handle, &mut entry, ComponentId::new(2)).unwrap();
        assert_eq!(entry.state, ResourceState::Owned);

        // Release to pool
        release_to_pool(handle, &mut entry, owner).unwrap();
        assert_eq!(entry.state, ResourceState::Pooled);
    }

    #[test]
    fn test_full_lifecycle_transfer() {
        let handle = test_handle();
        let owner_a = OwnerId::Component(ComponentId::new(1));
        let owner_b = OwnerId::Component(ComponentId::new(2));
        let mut entry = test_entry(ResourceState::Owned, owner_a);

        // Transfer A → B
        begin_transfer(handle, &mut entry, owner_a).unwrap();
        complete_transfer(handle, &mut entry, owner_b).unwrap();
        assert_eq!(entry.owner, owner_b);
        assert_eq!(entry.state, ResourceState::Owned);

        // B releases
        release_to_pool(handle, &mut entry, owner_b).unwrap();
        assert_eq!(entry.state, ResourceState::Pooled);
    }

    // --- share ---

    fn holders(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).expect("test holder counts are non-zero")
    }

    #[test]
    fn an_unshared_buffer_has_one_holder() {
        let entry = test_entry(ResourceState::Owned, OwnerId::Host);
        assert_eq!(entry.holders(), 1);
        assert!(!entry.is_shared());
    }

    #[test]
    fn a_shared_buffer_survives_every_release_but_the_last() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        share(handle, &mut entry, OwnerId::Host, holders(3)).unwrap();
        assert_eq!(entry.holders(), 3);

        assert_eq!(
            release_to_pool(handle, &mut entry, OwnerId::Host).unwrap(),
            Release::Retained { holders: 2 }
        );
        assert_eq!(entry.state, ResourceState::Owned);
        assert_eq!(
            release_to_pool(handle, &mut entry, OwnerId::Host).unwrap(),
            Release::Retained { holders: 1 }
        );
        assert_eq!(entry.state, ResourceState::Owned);
        assert!(!entry.is_shared());

        assert_eq!(
            release_to_pool(handle, &mut entry, OwnerId::Host).unwrap(),
            Release::Pooled
        );
        assert_eq!(entry.state, ResourceState::Pooled);
    }

    #[test]
    fn sharing_with_one_holder_changes_nothing() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        share(handle, &mut entry, OwnerId::Host, holders(1)).unwrap();
        assert!(!entry.is_shared());
        assert_eq!(
            release_to_pool(handle, &mut entry, OwnerId::Host).unwrap(),
            Release::Pooled
        );
    }

    #[test]
    fn only_the_owner_can_share_a_buffer() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        let result = share(
            handle,
            &mut entry,
            OwnerId::Component(ComponentId::new(4)),
            holders(2),
        );
        assert!(matches!(result, Err(ResourceError::NotOwner { .. })));
        assert!(
            !entry.is_shared(),
            "a refused share must not change the count"
        );
    }

    #[test]
    fn a_buffer_is_shared_at_most_once() {
        // The holder count is set where the buffer is handed out. Sharing it
        // again would leave no way to tell which releases belong to which
        // share, so the second share is refused and the count kept.
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        share(handle, &mut entry, OwnerId::Host, holders(2)).unwrap();

        let result = share(handle, &mut entry, OwnerId::Host, holders(5));
        assert_eq!(
            result.unwrap_err(),
            ResourceError::SharedBuffer {
                handle: handle.resource_id(),
                holders: 2,
            }
        );
        assert_eq!(entry.holders(), 2);
    }

    #[test]
    fn a_pooled_buffer_cannot_be_shared() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Pooled, OwnerId::Host);
        let result = share(handle, &mut entry, OwnerId::Host, holders(2));
        assert!(matches!(result, Err(ResourceError::NotAllocated { .. })));
    }

    #[test]
    fn a_buffer_in_transit_cannot_be_shared() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Transit, OwnerId::Transit);
        let result = share(handle, &mut entry, OwnerId::Transit, holders(2));
        assert!(matches!(result, Err(ResourceError::StaleHandle { .. })));
    }

    #[test]
    fn a_shared_buffer_cannot_be_transferred() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        share(handle, &mut entry, OwnerId::Host, holders(2)).unwrap();

        let result = begin_transfer(handle, &mut entry, OwnerId::Host);
        assert!(matches!(
            result,
            Err(ResourceError::SharedBuffer { holders: 2, .. })
        ));
        assert_eq!(entry.state, ResourceState::Owned);
        assert_eq!(entry.owner, OwnerId::Host);
    }

    #[test]
    fn a_release_by_a_non_owner_does_not_retire_a_holder() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        share(handle, &mut entry, OwnerId::Host, holders(2)).unwrap();

        let result = release_to_pool(handle, &mut entry, OwnerId::Component(ComponentId::new(9)));
        assert!(matches!(result, Err(ResourceError::NotOwner { .. })));
        assert_eq!(entry.holders(), 2, "a refused release must not count");
    }

    #[test]
    fn a_shared_buffer_with_borrows_outstanding_is_not_released() {
        let handle = test_handle();
        let mut entry = test_entry(ResourceState::Owned, OwnerId::Host);
        share(handle, &mut entry, OwnerId::Host, holders(2)).unwrap();
        borrow_start(handle, &mut entry, ComponentId::new(1)).unwrap();

        let result = release_to_pool(handle, &mut entry, OwnerId::Host);
        assert!(matches!(
            result,
            Err(ResourceError::BorrowsOutstanding { .. })
        ));
        assert_eq!(entry.holders(), 2);
    }
}
