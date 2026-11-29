//! DefaultResourceManager: the unified resource lifecycle API.
//!
//! Per Doc 03 §12.2 with changes from Doc 10 (C03-4: `&self`, C03-5: flow cleanup,
//! C03-6: EventSink instead of MetricsSink).
//!
//! All public methods take `&self` and use interior mutability via a Mutex
//! on the resource table. The buffer pool and copy ledger are also internally
//! synchronized.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroU32;
use std::sync::Arc;

use parking_lot::Mutex;

use torvyn_types::{
    BufferHandle, ComponentId, CopyReason, EventSink, FlowId, NoopEventSink, ResourceId,
    ResourceState,
};

use crate::accounting::{CopyLedger, FlowCopyStatsSnapshot};
use crate::budget::BudgetRegistry;
use crate::handle::{
    BufferFlags, ContentType, FlowResourceStats, OwnerId, PoolTier, ResourceEntry,
    ResourceReclaimed,
};
use crate::pool::{BufferPoolSet, TierConfig};
use crate::table::ResourceTable;
use crate::{buffer, error, ownership};

/// Configuration for the resource manager.
#[derive(Clone, Debug)]
pub struct ResourceManagerConfig {
    /// Initial capacity of the resource table.
    pub table_capacity: u32,
    /// Pool tier configurations.
    pub pool_configs: [TierConfig; 4],
    /// Default per-component memory budget in bytes.
    pub default_budget_bytes: u64,
}

impl Default for ResourceManagerConfig {
    fn default() -> Self {
        Self {
            table_capacity: crate::table::DEFAULT_INITIAL_CAPACITY,
            pool_configs: TierConfig::defaults(),
            default_budget_bytes: crate::budget::DEFAULT_MAX_OWNED_BYTES,
        }
    }
}

/// Internal mutable state protected by a Mutex.
struct Inner {
    table: ResourceTable,
    /// Reverse index: component → set of owned resource IDs.
    component_resources: HashMap<ComponentId, HashSet<ResourceId>>,
    /// Reverse index: flow → set of resource IDs allocated for that flow.
    flow_resources: HashMap<FlowId, HashSet<ResourceId>>,
}

/// The default resource manager implementation.
///
/// All methods take `&self` (per C03-4). Interior mutability is via `Mutex<Inner>`
/// for the resource table and reverse indices. The pool and budget registry
/// have their own internal synchronization.
///
/// # Thread Safety
/// Safe to share via `Arc<DefaultResourceManager>` across the reactor and
/// host runtime.
pub struct DefaultResourceManager {
    inner: Mutex<Inner>,
    pools: BufferPoolSet,
    budgets: BudgetRegistry,
    ledger: CopyLedger,
    event_sink: Arc<dyn EventSink>,
}

impl DefaultResourceManager {
    /// Create a new resource manager with the given configuration and event sink.
    ///
    /// # COLD PATH — called once during host startup.
    pub fn new(config: ResourceManagerConfig, event_sink: Arc<dyn EventSink>) -> Self {
        Self {
            inner: Mutex::new(Inner {
                table: ResourceTable::new(config.table_capacity),
                component_resources: HashMap::new(),
                flow_resources: HashMap::new(),
            }),
            pools: BufferPoolSet::new(&config.pool_configs),
            budgets: BudgetRegistry::new(config.default_budget_bytes),
            ledger: CopyLedger::new(),
            event_sink,
        }
    }

    /// Create a resource manager with default configuration and no observability.
    ///
    /// Useful for testing.
    pub fn new_for_testing() -> Self {
        Self::new(ResourceManagerConfig::default(), Arc::new(NoopEventSink))
    }

    // -----------------------------------------------------------------------
    // Allocation
    // -----------------------------------------------------------------------

    /// Allocate a new buffer of at least `min_capacity` bytes.
    ///
    /// The buffer is owned by `owner`. Budget checks are applied if
    /// the owner is a component.
    ///
    /// # WARM PATH — called per buffer allocation.
    pub fn allocate(
        &self,
        owner: OwnerId,
        min_capacity: u32,
        flow_id: FlowId,
    ) -> error::Result<BufferHandle> {
        // Validate capacity
        if min_capacity > buffer::MAX_BUFFER_SIZE {
            return Err(error::capacity_exceeded(
                BufferHandle::new(ResourceId::new(0, 0)),
                buffer::MAX_BUFFER_SIZE,
                min_capacity as u64,
            ));
        }

        // Budget check
        if let OwnerId::Component(cid) = owner {
            let tier = PoolTier::for_capacity(min_capacity);
            let actual_capacity = tier.capacity().max(min_capacity);
            self.budgets.try_reserve(cid, actual_capacity as u64)?;
        }

        // Allocate from pool (or fallback)
        let (ptr, alloc_size, tier, is_fallback) = self
            .pools
            .allocate(min_capacity)
            .ok_or_else(|| error::allocation_failed(min_capacity, "system allocator OOM"))?;

        let actual_capacity = tier.capacity().max(min_capacity);

        // Create the resource entry
        let entry = ResourceEntry {
            generation: 0, // overwritten by table.insert
            state: ResourceState::Owned,
            owner,
            borrow_count: 0,
            extra_holders: 0,
            buffer_ptr: ptr,
            alloc_size,
            payload_capacity: actual_capacity,
            payload_len: 0,
            pool_tier: tier,
            flags: BufferFlags {
                is_fallback,
                read_only: false,
            },
            content_type: ContentType::empty(),
            flow_id,
            created_at_ns: torvyn_types::current_timestamp_ns(),
        };

        // Insert into the resource table
        let mut inner = self.inner.lock();
        let resource_id = match inner.table.insert(entry) {
            Ok(id) => id,
            Err(e) => {
                // Rollback: return buffer to pool and budget
                unsafe { self.pools.release(ptr, alloc_size, tier, is_fallback) };
                if let OwnerId::Component(cid) = owner {
                    self.budgets.release_bytes(cid, actual_capacity as u64);
                }
                return Err(e);
            }
        };

        // Update reverse indices
        if let OwnerId::Component(cid) = owner {
            inner
                .component_resources
                .entry(cid)
                .or_default()
                .insert(resource_id);
        }
        inner
            .flow_resources
            .entry(flow_id)
            .or_default()
            .insert(resource_id);

        Ok(BufferHandle::new(resource_id))
    }

    // -----------------------------------------------------------------------
    // Release
    // -----------------------------------------------------------------------

    /// Release a buffer back to the pool or deallocate it.
    ///
    /// For a buffer [shared](Self::share) by several holders, each call
    /// releases one holder's reference: the buffer stays live, readable, and
    /// owned by `caller` until the last holder releases it, and only that call
    /// returns it to the pool.
    ///
    /// # WARM PATH
    pub fn release(&self, handle: BufferHandle, caller: OwnerId) -> error::Result<()> {
        let mut inner = self.inner.lock();
        let entry = inner.table.get_mut(handle)?;

        // Validate ownership and state, and retire the caller's hold.
        if let ownership::Release::Retained { .. } =
            ownership::release_to_pool(handle, entry, caller)?
        {
            // Another holder has yet to read it. Its allocation, budget, and
            // index entries all stay until that holder releases it too.
            return Ok(());
        }

        // Extract info for cleanup (before removing from table)
        let ptr = entry.buffer_ptr;
        let alloc_size = entry.alloc_size;
        let tier = entry.pool_tier;
        let is_fallback = entry.flags.is_fallback;
        let capacity = entry.payload_capacity;
        let flow_id = entry.flow_id;
        let resource_id = handle.resource_id();

        // Remove from table
        let _removed = inner.table.remove(handle)?;

        // Update reverse indices
        if let OwnerId::Component(cid) = caller {
            if let Some(set) = inner.component_resources.get_mut(&cid) {
                set.remove(&resource_id);
            }
            // Release budget
            self.budgets.release_bytes(cid, capacity as u64);
        }
        if let Some(set) = inner.flow_resources.get_mut(&flow_id) {
            set.remove(&resource_id);
        }

        // Drop the lock before pool operations
        drop(inner);

        // Zero the payload and return to pool
        unsafe {
            buffer::zero_payload(ptr, capacity);
            self.pools.release(ptr, alloc_size, tier, is_fallback);
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Sharing
    // -----------------------------------------------------------------------

    /// Record that a buffer is held by `holders` holders, each of which will
    /// [release](Self::release) it independently.
    ///
    /// This is how one buffer reaches several consumers without being copied
    /// per consumer. A stage whose output feeds more than one stream hands the
    /// same buffer to each of them; every consumer reads it through its own
    /// borrow and releases it when its call returns. Without a holder count
    /// the first of those releases would free the buffer while the others had
    /// yet to read it.
    ///
    /// The buffer keeps its owner and state. While shared it cannot be
    /// transferred, written, or relabelled — every holder must read the same
    /// bytes — and it cannot be shared again.
    ///
    /// # Errors
    /// - [`ResourceError::NotOwner`](torvyn_types::ResourceError::NotOwner) if
    ///   `caller` does not own the buffer.
    /// - [`ResourceError::SharedBuffer`](torvyn_types::ResourceError::SharedBuffer)
    ///   if the buffer is already shared.
    /// - A handle error if the buffer is stale, pooled, or in transit.
    ///
    /// # WARM PATH — once per element delivered to more than one stream.
    pub fn share(
        &self,
        handle: BufferHandle,
        caller: OwnerId,
        holders: NonZeroU32,
    ) -> error::Result<()> {
        let mut inner = self.inner.lock();
        let entry = inner.table.get_mut(handle)?;
        ownership::share(handle, entry, caller, holders)
    }

    // -----------------------------------------------------------------------
    // Ownership Transfer
    // -----------------------------------------------------------------------

    /// Transfer ownership of a buffer from one entity to another.
    ///
    /// # HOT PATH
    pub fn transfer_ownership(
        &self,
        handle: BufferHandle,
        from: OwnerId,
        to: OwnerId,
    ) -> error::Result<()> {
        // Budget check for recipient
        let mut inner = self.inner.lock();
        let entry = inner.table.get(handle)?;
        let capacity = entry.payload_capacity;

        if let OwnerId::Component(cid) = to {
            self.budgets.try_reserve(cid, capacity as u64)?;
        }

        let entry = inner.table.get_mut(handle)?;
        let resource_id = handle.resource_id();

        // Begin transfer (Owned → Transit)
        ownership::begin_transfer(handle, entry, from)?;
        // Complete transfer (Transit → Owned by `to`)
        ownership::complete_transfer(handle, entry, to)?;

        // Update reverse indices
        if let OwnerId::Component(old_cid) = from {
            if let Some(set) = inner.component_resources.get_mut(&old_cid) {
                set.remove(&resource_id);
            }
            self.budgets.release_bytes(old_cid, capacity as u64);
        }
        if let OwnerId::Component(new_cid) = to {
            inner
                .component_resources
                .entry(new_cid)
                .or_default()
                .insert(resource_id);
        }

        Ok(())
    }

    // -----------------------------------------------------------------------
    // Borrow Lifecycle
    // -----------------------------------------------------------------------

    /// Record the start of a borrow.
    ///
    /// # HOT PATH
    pub fn borrow_start(&self, handle: BufferHandle, borrower: ComponentId) -> error::Result<()> {
        let mut inner = self.inner.lock();
        let entry = inner.table.get_mut(handle)?;
        ownership::borrow_start(handle, entry, borrower)
    }

    /// Record the end of a borrow.
    ///
    /// # HOT PATH
    pub fn borrow_end(&self, handle: BufferHandle, borrower: ComponentId) -> error::Result<()> {
        let mut inner = self.inner.lock();
        let entry = inner.table.get_mut(handle)?;
        ownership::borrow_end(handle, entry, borrower)
    }

    // -----------------------------------------------------------------------
    // Payload Read / Write
    // -----------------------------------------------------------------------

    /// Read payload bytes from a buffer. Records a copy event.
    ///
    /// Returns a `Vec<u8>` containing the requested bytes. The copy from host
    /// memory into the Vec is recorded in the copy ledger.
    ///
    /// # HOT PATH — but involves a copy (unavoidable per Wasm memory model).
    pub fn read_payload(
        &self,
        handle: BufferHandle,
        _caller: OwnerId,
        offset: u32,
        length: u32,
        flow_id: FlowId,
    ) -> error::Result<Vec<u8>> {
        let inner = self.inner.lock();
        let entry = inner.table.get(handle)?;

        // Validate bounds
        let end = offset as u64 + length as u64;
        if end > entry.payload_len as u64 {
            return Err(error::out_of_bounds(
                handle,
                offset as u64,
                entry.payload_len as u64,
            ));
        }

        // SAFETY: entry.buffer_ptr is valid, and we've validated the bounds
        // against payload_len. The buffer is either Owned or Borrowed (read access).
        let data = unsafe { buffer::read_payload(entry.buffer_ptr, offset, length) };
        let result = data.to_vec();

        let resource_id = handle.resource_id();
        let from = entry.owner.component_id().unwrap_or(ComponentId::new(0));
        let to = ComponentId::new(0); // host is the intermediary

        drop(inner);

        // Record the copy
        self.ledger.record_copy(
            flow_id,
            resource_id,
            from,
            to,
            length as u64,
            CopyReason::HostToComponent,
            self.event_sink.as_ref(),
        );

        Ok(result)
    }

    /// Write payload bytes to a buffer. Caller must be the owner.
    ///
    /// # HOT PATH — but involves a copy.
    pub fn write_payload(
        &self,
        handle: BufferHandle,
        caller: OwnerId,
        offset: u32,
        data: &[u8],
        flow_id: FlowId,
    ) -> error::Result<()> {
        let mut inner = self.inner.lock();
        let entry = inner.table.get_mut(handle)?;

        // Verify ownership
        if entry.owner != caller {
            return Err(error::not_owner(
                handle,
                &format!("{}", entry.owner),
                &format!("{}", caller),
            ));
        }

        // Verify state (must be Owned, not Borrowed)
        if entry.state != ResourceState::Owned {
            return Err(error::borrows_outstanding(handle, entry.borrow_count));
        }

        // Every holder of a shared buffer must read the same bytes.
        if entry.is_shared() {
            return Err(error::shared_buffer(handle, entry.holders()));
        }

        // Validate bounds
        let end = offset as u64 + data.len() as u64;
        if end > entry.payload_capacity as u64 {
            return Err(error::capacity_exceeded(
                handle,
                entry.payload_capacity,
                end,
            ));
        }

        // SAFETY: We've verified ownership, state, and bounds.
        unsafe {
            buffer::write_payload(entry.buffer_ptr, offset, data);
        }

        // Update payload_len
        let new_end = offset + data.len() as u32;
        if new_end > entry.payload_len {
            entry.payload_len = new_end;
        }

        let resource_id = handle.resource_id();
        let from = ComponentId::new(0); // component writes via host
        let to = caller.component_id().unwrap_or(ComponentId::new(0));

        drop(inner);

        // Record the copy
        self.ledger.record_copy(
            flow_id,
            resource_id,
            from,
            to,
            data.len() as u64,
            CopyReason::ComponentToHost,
            self.event_sink.as_ref(),
        );

        Ok(())
    }

    /// Set the content type on a buffer.
    ///
    /// # WARM PATH
    pub fn set_content_type(
        &self,
        handle: BufferHandle,
        caller: OwnerId,
        content_type: &str,
    ) -> error::Result<()> {
        let mut inner = self.inner.lock();
        let entry = inner.table.get_mut(handle)?;

        if entry.owner != caller {
            return Err(error::not_owner(
                handle,
                &format!("{}", entry.owner),
                &format!("{}", caller),
            ));
        }

        // The content type is part of what every holder reads.
        if entry.is_shared() {
            return Err(error::shared_buffer(handle, entry.holders()));
        }

        entry.content_type = ContentType::from_str(content_type);
        Ok(())
    }

    /// Get the payload length of a buffer.
    ///
    /// # HOT PATH
    pub fn payload_len(&self, handle: BufferHandle) -> error::Result<u32> {
        let inner = self.inner.lock();
        let entry = inner.table.get(handle)?;
        Ok(entry.payload_len)
    }

    /// Get the content type of a buffer.
    ///
    /// # WARM PATH
    pub fn content_type(&self, handle: BufferHandle) -> error::Result<String> {
        let inner = self.inner.lock();
        let entry = inner.table.get(handle)?;
        Ok(entry.content_type.as_str().to_string())
    }

    // -----------------------------------------------------------------------
    // Diagnostics
    // -----------------------------------------------------------------------

    /// Query the current state of a resource.
    ///
    /// # COLD PATH — diagnostics.
    pub fn inspect(&self, handle: BufferHandle) -> error::Result<ResourceInspection> {
        let inner = self.inner.lock();
        let entry = inner.table.get(handle)?;
        Ok(ResourceInspection {
            resource_id: handle.resource_id(),
            state: entry.state,
            owner: entry.owner,
            borrow_count: entry.borrow_count,
            holders: entry.holders(),
            payload_capacity: entry.payload_capacity,
            payload_len: entry.payload_len,
            pool_tier: entry.pool_tier,
            is_fallback: entry.flags.is_fallback,
            content_type: entry.content_type.as_str().to_string(),
            flow_id: entry.flow_id,
        })
    }

    /// Enumerate all resources held by a component.
    ///
    /// # COLD PATH — diagnostics and cleanup.
    pub fn resources_held_by(&self, component: ComponentId) -> Vec<ResourceId> {
        let inner = self.inner.lock();
        inner
            .component_resources
            .get(&component)
            .map(|set| set.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Force-reclaim all resources held by a component (crash cleanup).
    ///
    /// Per Doc 03, Section 3.4: enumerate, release borrows, reclaim owned.
    ///
    /// # COLD PATH
    pub fn force_reclaim(&self, component: ComponentId) -> Vec<ResourceReclaimed> {
        let mut inner = self.inner.lock();
        let resource_ids: Vec<ResourceId> = inner
            .component_resources
            .remove(&component)
            .map(|set| set.into_iter().collect())
            .unwrap_or_default();

        let mut reclaimed = Vec::new();

        for rid in resource_ids {
            let handle = BufferHandle::new(rid);
            if let Ok(entry) = inner.table.get_mut(handle) {
                let prev_state = entry.state;
                let prev_owner = entry.owner;
                let capacity = entry.payload_capacity;
                let ptr = entry.buffer_ptr;
                let alloc_size = entry.alloc_size;
                let tier = entry.pool_tier;
                let is_fallback = entry.flags.is_fallback;
                let flow_id = entry.flow_id;

                // Clear borrows
                entry.borrow_count = 0;
                entry.state = ResourceState::Owned;
                entry.owner = OwnerId::Host;

                // Remove from table
                if inner.table.remove(handle).is_ok() {
                    // Remove from flow index
                    if let Some(set) = inner.flow_resources.get_mut(&flow_id) {
                        set.remove(&rid);
                    }

                    // Return to pool
                    unsafe {
                        buffer::zero_payload(ptr, capacity);
                        self.pools.release(ptr, alloc_size, tier, is_fallback);
                    }

                    reclaimed.push(ResourceReclaimed {
                        resource_id: rid,
                        previous_state: prev_state,
                        previous_owner: prev_owner,
                        payload_capacity: capacity,
                        returned_to_pool: !is_fallback,
                    });
                }
            }
        }

        // Release the component's budget
        self.budgets.unregister(component);

        reclaimed
    }

    /// Get copy stats for a flow.
    ///
    /// # COLD PATH — reporting.
    pub fn flow_copy_stats(&self, flow_id: FlowId) -> FlowCopyStatsSnapshot {
        self.ledger.flow_stats(flow_id)
    }

    /// Release all resources associated with a flow.
    ///
    /// Per C03-5: called by the reactor when a flow reaches terminal state.
    ///
    /// Equivalent to [`Self::reclaim_flow_buffers`] followed by dropping the
    /// flow's copy-ledger entry. Callers that still need the flow's copy
    /// statistics after cleanup — the reactor reports them post-terminal —
    /// should call [`Self::reclaim_flow_buffers`] instead.
    ///
    /// # COLD PATH
    pub fn release_flow_resources(&self, flow_id: FlowId) -> error::Result<FlowResourceStats> {
        let stats = self.reclaim_flow_buffers(flow_id);

        // Clean up copy accounting for this flow
        let _ = self.ledger.remove_flow(flow_id);

        Ok(stats)
    }

    /// Return every buffer still associated with a flow to the pool,
    /// **retaining** the flow's copy-ledger entry.
    ///
    /// This is the flow-scoped counterpart to [`Self::force_reclaim`], and
    /// the two are not interchangeable. `force_reclaim` walks the
    /// *component*-keyed index, so it cannot see buffers owned by
    /// [`OwnerId::Host`] — which is every buffer that has been handed from
    /// one stage to the next, since [`Self::transfer_ownership`] removes
    /// the resource from the source component's index and a host owner has
    /// no index of its own. Those buffers are reachable only through the
    /// flow index, which is what this method walks.
    ///
    /// The copy ledger is left in place so post-terminal observability
    /// (the reactor's completion stats, and the end-to-end copy-accounting
    /// assertions) can still read the flow's totals.
    ///
    /// # COLD PATH — called once per flow when it reaches a terminal state.
    pub fn reclaim_flow_buffers(&self, flow_id: FlowId) -> FlowResourceStats {
        let mut inner = self.inner.lock();
        let resource_ids: Vec<ResourceId> = inner
            .flow_resources
            .remove(&flow_id)
            .map(|set| set.into_iter().collect())
            .unwrap_or_default();

        let mut stats = FlowResourceStats::default();

        for rid in resource_ids {
            let handle = BufferHandle::new(rid);
            if let Ok(entry) = inner.table.get_mut(handle) {
                let capacity = entry.payload_capacity;
                let ptr = entry.buffer_ptr;
                let alloc_size = entry.alloc_size;
                let tier = entry.pool_tier;
                let is_fallback = entry.flags.is_fallback;

                // Clear any outstanding borrows
                if entry.borrow_count > 0 {
                    stats.borrows_cleared += entry.borrow_count;
                    entry.borrow_count = 0;
                }

                // Remove from component reverse index
                if let OwnerId::Component(cid) = entry.owner {
                    if let Some(set) = inner.component_resources.get_mut(&cid) {
                        set.remove(&rid);
                    }
                    self.budgets.release_bytes(cid, capacity as u64);
                }

                // Remove from table
                if inner.table.remove(handle).is_ok() {
                    unsafe {
                        buffer::zero_payload(ptr, capacity);
                        self.pools.release(ptr, alloc_size, tier, is_fallback);
                    }

                    if is_fallback {
                        stats.deallocated += 1;
                    } else {
                        stats.returned_to_pool += 1;
                    }
                    stats.total_bytes_released += capacity as u64;
                }
            }
        }

        stats
    }

    /// Register a flow for copy accounting.
    ///
    /// # COLD PATH
    pub fn register_flow(&self, flow_id: FlowId) {
        self.ledger.register_flow(flow_id);
    }

    /// Register a component with a memory budget.
    ///
    /// # COLD PATH
    pub fn register_component(&self, component: ComponentId, max_owned_bytes: Option<u64>) {
        self.budgets.register(component, max_owned_bytes);
    }

    /// Get pool metrics for a tier.
    pub fn pool_metrics(&self, tier: PoolTier) -> crate::pool::TierMetrics {
        self.pools.tier_metrics(tier)
    }

    /// Get the number of live resources.
    pub fn live_resource_count(&self) -> u32 {
        self.inner.lock().table.len()
    }
}

/// Diagnostic view of a resource.
#[derive(Clone, Debug)]
pub struct ResourceInspection {
    /// The resource ID.
    pub resource_id: ResourceId,
    /// Current ownership state.
    pub state: ResourceState,
    /// Current owner.
    pub owner: OwnerId,
    /// Number of outstanding borrows.
    pub borrow_count: u32,
    /// How many holders must release the buffer before it returns to the
    /// pool: 1 unless it has been [shared](DefaultResourceManager::share).
    pub holders: u32,
    /// Payload capacity in bytes.
    pub payload_capacity: u32,
    /// Current payload length.
    pub payload_len: u32,
    /// Pool tier this buffer belongs to.
    pub pool_tier: PoolTier,
    /// Whether this is a fallback allocation.
    pub is_fallback: bool,
    /// Content type tag.
    pub content_type: String,
    /// The flow this resource was allocated for.
    pub flow_id: FlowId,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use torvyn_types::ResourceError;

    fn test_config() -> ResourceManagerConfig {
        ResourceManagerConfig {
            table_capacity: 64,
            pool_configs: [
                TierConfig {
                    tier: PoolTier::Small,
                    pool_size: 16,
                    preallocate: true,
                },
                TierConfig {
                    tier: PoolTier::Medium,
                    pool_size: 8,
                    preallocate: true,
                },
                TierConfig {
                    tier: PoolTier::Large,
                    pool_size: 4,
                    preallocate: true,
                },
                TierConfig {
                    tier: PoolTier::Huge,
                    pool_size: 2,
                    preallocate: false,
                },
            ],
            default_budget_bytes: 1024 * 1024, // 1 MiB
        }
    }

    fn test_manager() -> DefaultResourceManager {
        DefaultResourceManager::new(test_config(), Arc::new(NoopEventSink))
    }

    // --- Allocation ---

    #[test]
    fn test_allocate_and_inspect() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let handle = mgr.allocate(OwnerId::Host, 100, flow).unwrap();
        let info = mgr.inspect(handle).unwrap();
        assert_eq!(info.state, ResourceState::Owned);
        assert_eq!(info.owner, OwnerId::Host);
        assert_eq!(info.payload_len, 0);
        assert!(info.payload_capacity >= 100);
    }

    #[test]
    fn test_allocate_and_release() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let handle = mgr.allocate(OwnerId::Host, 100, flow).unwrap();
        mgr.release(handle, OwnerId::Host).unwrap();
        assert_eq!(mgr.live_resource_count(), 0);
    }

    // --- Read / Write ---

    #[test]
    fn test_write_and_read_payload() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let handle = mgr.allocate(owner, 256, flow).unwrap();
        mgr.write_payload(handle, owner, 0, b"hello world", flow)
            .unwrap();

        let data = mgr.read_payload(handle, owner, 0, 11, flow).unwrap();
        assert_eq!(&data, b"hello world");

        mgr.release(handle, owner).unwrap();
    }

    #[test]
    fn test_read_out_of_bounds() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let handle = mgr.allocate(owner, 256, flow).unwrap();
        mgr.write_payload(handle, owner, 0, b"short", flow).unwrap();

        let result = mgr.read_payload(handle, owner, 0, 100, flow);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ResourceError::OutOfBounds { .. }
        ));

        mgr.release(handle, owner).unwrap();
    }

    // --- Borrow Lifecycle ---

    #[test]
    fn test_borrow_lifecycle() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let handle = mgr.allocate(owner, 256, flow).unwrap();

        mgr.borrow_start(handle, ComponentId::new(1)).unwrap();
        let info = mgr.inspect(handle).unwrap();
        assert_eq!(info.state, ResourceState::Borrowed);
        assert_eq!(info.borrow_count, 1);

        mgr.borrow_end(handle, ComponentId::new(1)).unwrap();
        let info = mgr.inspect(handle).unwrap();
        assert_eq!(info.state, ResourceState::Owned);
        assert_eq!(info.borrow_count, 0);

        mgr.release(handle, owner).unwrap();
    }

    // --- Ownership Transfer ---

    #[test]
    fn test_transfer_ownership() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(ComponentId::new(1), None);
        mgr.register_component(ComponentId::new(2), None);

        let owner_a = OwnerId::Component(ComponentId::new(1));
        let owner_b = OwnerId::Component(ComponentId::new(2));

        let handle = mgr.allocate(owner_a, 256, flow).unwrap();
        mgr.transfer_ownership(handle, owner_a, owner_b).unwrap();

        let info = mgr.inspect(handle).unwrap();
        assert_eq!(info.owner, owner_b);

        mgr.release(handle, owner_b).unwrap();
    }

    // --- Force Reclaim ---

    #[test]
    fn test_force_reclaim() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(ComponentId::new(1), None);

        let owner = OwnerId::Component(ComponentId::new(1));
        let _h1 = mgr.allocate(owner, 100, flow).unwrap();
        let _h2 = mgr.allocate(owner, 200, flow).unwrap();
        assert_eq!(mgr.live_resource_count(), 2);

        let reclaimed = mgr.force_reclaim(ComponentId::new(1));
        assert_eq!(reclaimed.len(), 2);
        assert_eq!(mgr.live_resource_count(), 0);
    }

    // --- Budget Enforcement ---

    #[test]
    fn test_budget_exceeded() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(ComponentId::new(1), Some(512));

        let owner = OwnerId::Component(ComponentId::new(1));

        // Small tier = 256 bytes — first allocation succeeds
        let h1 = mgr.allocate(owner, 100, flow).unwrap();

        // Second allocation would exceed 512 budget (256 + 256 = 512, OK)
        let h2 = mgr.allocate(owner, 100, flow).unwrap();

        // Third would exceed (256 + 256 + 256 = 768 > 512)
        let result = mgr.allocate(owner, 100, flow);
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ResourceError::BudgetExceeded { .. }
        ));

        mgr.release(h1, owner).unwrap();
        mgr.release(h2, owner).unwrap();
    }

    // --- Copy Accounting ---

    #[test]
    fn test_copy_accounting() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let handle = mgr.allocate(owner, 256, flow).unwrap();
        mgr.write_payload(handle, owner, 0, &[0u8; 100], flow)
            .unwrap();
        let _ = mgr.read_payload(handle, owner, 0, 100, flow).unwrap();

        let stats = mgr.flow_copy_stats(flow);
        assert_eq!(stats.total_copy_ops, 2); // one write, one read
        assert_eq!(stats.total_payload_bytes, 200); // 100 + 100

        mgr.release(handle, owner).unwrap();
    }

    // --- Flow Resource Cleanup ---

    #[test]
    fn test_release_flow_resources() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let _h1 = mgr.allocate(owner, 100, flow).unwrap();
        let _h2 = mgr.allocate(owner, 200, flow).unwrap();
        assert_eq!(mgr.live_resource_count(), 2);

        let stats = mgr.release_flow_resources(flow).unwrap();
        assert_eq!(stats.returned_to_pool + stats.deallocated, 2);
        assert_eq!(mgr.live_resource_count(), 0);
    }

    #[test]
    fn test_force_reclaim_retains_copy_ledger_and_frees_budget() {
        // The reactor calls `force_reclaim` per component when a flow reaches a
        // terminal state, relying on two properties: the component's
        // outstanding buffers and reserved budget are reclaimed, while the
        // flow's copy-ledger entry is *retained* for post-terminal
        // observability (the real-Wasm end-to-end tests read those stats after
        // the flow is reaped). Lock both in.
        let mgr = test_manager();
        let flow = FlowId::new(1);
        let component = ComponentId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(component, Some(512));

        let owner = OwnerId::Component(component);
        let h1 = mgr.allocate(owner, 100, flow).unwrap();
        let _h2 = mgr.allocate(owner, 100, flow).unwrap();
        // Record a copy so the flow's ledger entry holds observable data.
        mgr.write_payload(h1, owner, 0, &[7u8; 64], flow).unwrap();
        assert_eq!(mgr.live_resource_count(), 2);
        assert_eq!(mgr.flow_copy_stats(flow).total_copy_ops, 1);

        // Budget is now fully reserved (256 + 256 == 512); a third allocation
        // must fail until the component's resources are reclaimed.
        assert!(mgr.allocate(owner, 100, flow).is_err());

        // Terminal reclamation: returns the two outstanding buffers to the pool
        // and unregisters the component's budget.
        let reclaimed = mgr.force_reclaim(component);
        assert_eq!(reclaimed.len(), 2);
        assert_eq!(
            mgr.live_resource_count(),
            0,
            "outstanding buffers must return to the pool"
        );

        // Copy stats survive — the property the reactor depends on when it
        // reclaims a terminal flow's components.
        assert_eq!(
            mgr.flow_copy_stats(flow).total_copy_ops,
            1,
            "force_reclaim must retain the copy-ledger entry"
        );

        // Budget was reclaimed, so a re-registered component can allocate again
        // — proving the per-component budget leak is fixed, not just buffers.
        mgr.register_component(component, Some(512));
        let _h3 = mgr
            .allocate(owner, 100, flow)
            .expect("budget must be free after reclamation");
    }

    /// `force_reclaim` is component-keyed and therefore **cannot** see a
    /// buffer that has been handed downstream.
    ///
    /// This replays the real hot-path sequence: a component allocates an
    /// output buffer, then the invoker transfers it to the host
    /// (`Owned(Component) → Transit → Owned(Host)`) as it emits the
    /// element. `transfer_ownership` drops the resource from the source
    /// component's reverse index, and a host owner has no index of its
    /// own — so the component-keyed sweep finds nothing, and the buffer is
    /// reachable only through the flow index.
    ///
    /// The pre-existing `force_reclaim` test passes because it never
    /// transfers ownership, which is a sequence the runtime never executes.
    #[test]
    fn test_force_reclaim_cannot_see_host_owned_buffers() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        let component = ComponentId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(component, Some(64 * 1024));

        let owner = OwnerId::Component(component);
        for _ in 0..3 {
            let handle = mgr.allocate(owner, 100, flow).unwrap();
            mgr.transfer_ownership(handle, owner, OwnerId::Host)
                .unwrap();
        }
        assert_eq!(mgr.live_resource_count(), 3);

        // The component-keyed sweep is blind to these.
        assert_eq!(
            mgr.force_reclaim(component).len(),
            0,
            "host-owned buffers are not in the component index",
        );
        assert_eq!(
            mgr.live_resource_count(),
            3,
            "force_reclaim alone leaks every buffer that traversed the pipeline",
        );

        // The flow-keyed sweep is the one that reaches them.
        let stats = mgr.reclaim_flow_buffers(flow);
        assert_eq!(stats.returned_to_pool + stats.deallocated, 3);
        assert_eq!(
            mgr.live_resource_count(),
            0,
            "reclaim_flow_buffers must return host-owned buffers to the pool",
        );
    }

    /// The reactor reports a flow's copy statistics *after* reclaiming it,
    /// so terminal cleanup must not drop the ledger entry. This is the
    /// property that makes `reclaim_flow_buffers` distinct from
    /// `release_flow_resources`.
    #[test]
    fn test_reclaim_flow_buffers_retains_copy_ledger() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let handle = mgr.allocate(owner, 100, flow).unwrap();
        mgr.write_payload(handle, owner, 0, &[7u8; 64], flow)
            .unwrap();
        assert_eq!(mgr.flow_copy_stats(flow).total_copy_ops, 1);

        let stats = mgr.reclaim_flow_buffers(flow);

        assert_eq!(stats.returned_to_pool + stats.deallocated, 1);
        assert_eq!(mgr.live_resource_count(), 0);
        assert_eq!(
            mgr.flow_copy_stats(flow).total_copy_ops,
            1,
            "copy stats must survive for post-terminal observability",
        );
    }

    /// `release_flow_resources` keeps its stronger contract: it reclaims
    /// buffers *and* drops the ledger entry.
    #[test]
    fn test_release_flow_resources_still_drops_copy_ledger() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let handle = mgr.allocate(owner, 100, flow).unwrap();
        mgr.write_payload(handle, owner, 0, &[7u8; 64], flow)
            .unwrap();
        assert_eq!(mgr.flow_copy_stats(flow).total_copy_ops, 1);

        let stats = mgr.release_flow_resources(flow).unwrap();

        assert_eq!(stats.returned_to_pool + stats.deallocated, 1);
        assert_eq!(mgr.live_resource_count(), 0);
        assert_eq!(
            mgr.flow_copy_stats(flow).total_copy_ops,
            0,
            "release_flow_resources drops the ledger entry",
        );
    }

    /// Terminal cleanup runs both sweeps, and must be idempotent — a flow
    /// whose buffers were already returned during normal operation must
    /// reclaim nothing rather than double-free.
    #[test]
    fn test_reclaim_flow_buffers_is_idempotent() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let handle = mgr.allocate(OwnerId::Host, 100, flow).unwrap();
        mgr.release(handle, OwnerId::Host).unwrap();
        assert_eq!(mgr.live_resource_count(), 0);

        let first = mgr.reclaim_flow_buffers(flow);
        let second = mgr.reclaim_flow_buffers(flow);

        assert_eq!(first.returned_to_pool + first.deallocated, 0);
        assert_eq!(second.returned_to_pool + second.deallocated, 0);
        assert_eq!(mgr.live_resource_count(), 0);
    }

    // --- Sharing ---

    fn holders(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).expect("test holder counts are non-zero")
    }

    /// Whether `result` is the error for a handle that no longer resolves.
    ///
    /// A freed slot reports `NotAllocated` until it is reused and `StaleHandle`
    /// once a newer generation occupies it; either means the buffer is gone.
    fn handle_is_gone<T>(result: error::Result<T>) -> bool {
        matches!(
            result,
            Err(ResourceError::NotAllocated { .. } | ResourceError::StaleHandle { .. })
        )
    }

    /// A host-owned buffer carrying `payload`, as a stage's emitted output is
    /// by the time the reactor delivers it: written by its producer, then
    /// transferred to the host.
    fn emitted_buffer(
        mgr: &DefaultResourceManager,
        producer: ComponentId,
        flow: FlowId,
        payload: &[u8],
    ) -> BufferHandle {
        let owner = OwnerId::Component(producer);
        let handle = mgr.allocate(owner, 256, flow).unwrap();
        mgr.write_payload(handle, owner, 0, payload, flow).unwrap();
        mgr.transfer_ownership(handle, owner, OwnerId::Host)
            .unwrap();
        handle
    }

    #[test]
    fn a_shared_buffer_returns_to_the_pool_only_on_its_last_release() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(ComponentId::new(1), None);

        let handle = emitted_buffer(&mgr, ComponentId::new(1), flow, b"payload");
        mgr.share(handle, OwnerId::Host, holders(3)).unwrap();
        assert_eq!(mgr.inspect(handle).unwrap().holders, 3);

        mgr.release(handle, OwnerId::Host).unwrap();
        mgr.release(handle, OwnerId::Host).unwrap();
        // Two holders are done; the third has not read it yet, so the bytes
        // must still be there for it.
        assert_eq!(mgr.live_resource_count(), 1);
        assert_eq!(mgr.inspect(handle).unwrap().holders, 1);
        assert_eq!(
            mgr.read_payload(handle, OwnerId::Host, 0, 7, flow).unwrap(),
            b"payload"
        );

        mgr.release(handle, OwnerId::Host).unwrap();
        assert_eq!(mgr.live_resource_count(), 0);
        assert!(
            handle_is_gone(mgr.inspect(handle)),
            "the last release must free the buffer"
        );
    }

    #[test]
    fn a_release_after_the_last_holder_is_refused() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(ComponentId::new(1), None);

        let handle = emitted_buffer(&mgr, ComponentId::new(1), flow, b"x");
        mgr.share(handle, OwnerId::Host, holders(2)).unwrap();
        mgr.release(handle, OwnerId::Host).unwrap();
        mgr.release(handle, OwnerId::Host).unwrap();

        // A third release has no holder to retire: the handle no longer
        // resolves, and nothing else may be freed on its behalf.
        assert!(handle_is_gone(mgr.release(handle, OwnerId::Host)));
    }

    #[test]
    fn a_shared_buffer_cannot_be_written_relabelled_or_transferred() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let handle = mgr.allocate(owner, 256, flow).unwrap();
        mgr.write_payload(handle, owner, 0, b"original", flow)
            .unwrap();
        mgr.set_content_type(handle, owner, "text/plain").unwrap();
        mgr.share(handle, owner, holders(2)).unwrap();

        let shared = |result: error::Result<()>| {
            matches!(result, Err(ResourceError::SharedBuffer { holders: 2, .. }))
        };
        assert!(shared(mgr.write_payload(
            handle,
            owner,
            0,
            b"tampered",
            flow
        )));
        assert!(shared(mgr.set_content_type(
            handle,
            owner,
            "application/json"
        )));
        assert!(shared(mgr.transfer_ownership(
            handle,
            owner,
            OwnerId::Component(ComponentId::new(2))
        )));

        // None of the refused operations changed what a holder reads.
        assert_eq!(
            mgr.read_payload(handle, owner, 0, 8, flow).unwrap(),
            b"original"
        );
        assert_eq!(mgr.content_type(handle).unwrap(), "text/plain");
        assert_eq!(mgr.inspect(handle).unwrap().owner, owner);
    }

    #[test]
    fn sharing_requires_the_owner() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let handle = mgr.allocate(OwnerId::Host, 64, flow).unwrap();
        assert!(matches!(
            mgr.share(handle, OwnerId::Component(ComponentId::new(3)), holders(2)),
            Err(ResourceError::NotOwner { .. })
        ));
        assert_eq!(mgr.inspect(handle).unwrap().holders, 1);
    }

    #[test]
    fn a_freed_buffer_cannot_be_shared() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let handle = mgr.allocate(OwnerId::Host, 64, flow).unwrap();
        mgr.release(handle, OwnerId::Host).unwrap();
        assert!(handle_is_gone(mgr.share(handle, OwnerId::Host, holders(2))));
    }

    #[test]
    fn a_component_owned_shared_buffer_keeps_its_budget_until_the_last_release() {
        // Budget is charged once per allocation, so it must be returned once:
        // by the release that frees the buffer, not by each holder's.
        let mgr = test_manager();
        let flow = FlowId::new(1);
        let component = ComponentId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(component, Some(256));

        let owner = OwnerId::Component(component);
        let handle = mgr.allocate(owner, 100, flow).unwrap();
        mgr.share(handle, owner, holders(2)).unwrap();

        mgr.release(handle, owner).unwrap();
        assert!(
            mgr.allocate(owner, 100, flow).is_err(),
            "the budget was returned while a holder still had the buffer"
        );
        assert_eq!(mgr.resources_held_by(component), vec![handle.resource_id()]);

        mgr.release(handle, owner).unwrap();
        assert!(mgr.resources_held_by(component).is_empty());
        let reused = mgr
            .allocate(owner, 100, flow)
            .expect("the last release must return the budget");
        mgr.release(reused, owner).unwrap();
    }

    #[test]
    fn terminal_reclamation_frees_a_buffer_some_holders_never_released() {
        // A flow that fails mid-fan-out leaves shared buffers whose remaining
        // holders will never run. The flow-keyed sweep must free them anyway.
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(ComponentId::new(1), None);

        let handle = emitted_buffer(&mgr, ComponentId::new(1), flow, b"orphaned");
        mgr.share(handle, OwnerId::Host, holders(4)).unwrap();
        mgr.release(handle, OwnerId::Host).unwrap();

        let stats = mgr.reclaim_flow_buffers(flow);
        assert_eq!(stats.returned_to_pool + stats.deallocated, 1);
        assert_eq!(mgr.live_resource_count(), 0);
    }

    #[test]
    fn a_fanned_out_element_is_copied_once_in_and_once_per_reader() {
        // The fan-out hot path, as the reactor and invoker drive it: the
        // producer writes once, the buffer is handed to two consumers without
        // being duplicated, each consumer reads it, and each releases it.
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(ComponentId::new(1), None);

        for i in 0u64..50 {
            let payload = format!("element-{i:03}");
            let handle = emitted_buffer(&mgr, ComponentId::new(1), flow, payload.as_bytes());
            mgr.share(handle, OwnerId::Host, holders(2)).unwrap();

            for _consumer in 0..2 {
                let read = mgr
                    .read_payload(handle, OwnerId::Host, 0, payload.len() as u32, flow)
                    .unwrap();
                assert_eq!(read, payload.as_bytes());
                mgr.release(handle, OwnerId::Host).unwrap();
            }
        }

        assert_eq!(
            mgr.live_resource_count(),
            0,
            "every shared buffer was freed"
        );
        let stats = mgr.flow_copy_stats(flow);
        // One write by the producer, one read per consumer — and no copy made
        // to give the second consumer its own buffer.
        assert_eq!(stats.total_copy_ops, 50 * 3);
        assert_eq!(stats.copies_by_reason[0], 50 * 2, "HostToComponent reads");
        assert_eq!(stats.copies_by_reason[1], 50, "ComponentToHost writes");
    }

    // --- Content Type ---

    #[test]
    fn test_set_and_get_content_type() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);

        let owner = OwnerId::Host;
        let handle = mgr.allocate(owner, 100, flow).unwrap();
        mgr.set_content_type(handle, owner, "application/json")
            .unwrap();

        let ct = mgr.content_type(handle).unwrap();
        assert_eq!(ct, "application/json");

        mgr.release(handle, owner).unwrap();
    }

    // --- Full Pipeline Lifecycle ---

    #[test]
    fn test_full_pipeline_lifecycle_100_elements() {
        let mgr = test_manager();
        let flow = FlowId::new(1);
        mgr.register_flow(flow);
        mgr.register_component(ComponentId::new(1), None); // source
        mgr.register_component(ComponentId::new(2), None); // processor
        mgr.register_component(ComponentId::new(3), None); // sink

        let source = OwnerId::Component(ComponentId::new(1));
        let processor = OwnerId::Component(ComponentId::new(2));

        for i in 0u64..100 {
            // Source produces: allocate + write
            let src_buf = mgr.allocate(source, 256, flow).unwrap();
            let payload = format!("element-{i}");
            mgr.write_payload(src_buf, source, 0, payload.as_bytes(), flow)
                .unwrap();

            // Transfer to host (transit)
            mgr.transfer_ownership(src_buf, source, OwnerId::Host)
                .unwrap();

            // Host borrows to processor
            mgr.borrow_start(src_buf, ComponentId::new(2)).unwrap();
            let _data = mgr
                .read_payload(src_buf, OwnerId::Host, 0, payload.len() as u32, flow)
                .unwrap();
            mgr.borrow_end(src_buf, ComponentId::new(2)).unwrap();

            // Processor produces new buffer
            let proc_buf = mgr.allocate(processor, 256, flow).unwrap();
            let output = format!("processed-{i}");
            mgr.write_payload(proc_buf, processor, 0, output.as_bytes(), flow)
                .unwrap();

            // Release source buffer
            mgr.transfer_ownership(src_buf, OwnerId::Host, OwnerId::Host)
                .unwrap();
            mgr.release(src_buf, OwnerId::Host).unwrap();

            // Transfer proc buffer to host, then borrow to sink
            mgr.transfer_ownership(proc_buf, processor, OwnerId::Host)
                .unwrap();
            mgr.borrow_start(proc_buf, ComponentId::new(3)).unwrap();
            let _sink_data = mgr
                .read_payload(proc_buf, OwnerId::Host, 0, output.len() as u32, flow)
                .unwrap();
            mgr.borrow_end(proc_buf, ComponentId::new(3)).unwrap();

            // Release proc buffer
            mgr.release(proc_buf, OwnerId::Host).unwrap();
        }

        // Verify no leaks
        assert_eq!(mgr.live_resource_count(), 0);

        // Verify copy accounting
        let stats = mgr.flow_copy_stats(flow);
        // Per element: write(source) + read(processor) + write(processor) + read(sink) = 4 copies
        assert_eq!(stats.total_copy_ops, 400); // 100 elements * 4 copies
    }
}
