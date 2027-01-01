//! Host-side state stored in each Wasmtime `Store<HostState>`.
//!
//! `HostState` carries the Torvyn-specific context that every host function
//! works on, and its methods are those functions: one for each function of the
//! `torvyn:streaming/types` interface, which `crate::types_interface`
//! registers, and the bindgen-generated trait for
//! `torvyn:streaming/buffer-allocator`. The three resource types —
//! [`HostBuffer`], [`HostMutableBuffer`], [`HostFlowContext`] — are the Rust
//! counterparts of the WIT resources defined in `torvyn:streaming/types`,
//! plumbed in via the `bindgen!` `with:` redirect in [`crate::wit_bindings`].
//!
//! # Session 2.2: wired to `DefaultResourceManager`
//!
//! Buffer payload bytes live exclusively in the shared
//! [`torvyn_resources::DefaultResourceManager`]; the per-store
//! `wasmtime::component::ResourceTable` is a thin handle-indirection table
//! mapping `Resource<HostBuffer>` (a per-store integer) to a
//! [`torvyn_types::BufferHandle`] (manager-wide identity).
//!
//! Every guest call that crosses the boundary with bytes — `buffer.read`,
//! `buffer.read-all`, `mutable-buffer.write`, `mutable-buffer.append` —
//! funnels through `DefaultResourceManager::{lend_payload, write_payload}`,
//! which record the copy in the `CopyLedger`.
//!
//! Each makes exactly the one copy it records, between the guest's memory and
//! the buffer. A write is handed the guest's bytes where they lie, and a read
//! returns the buffer's own, lent for as long as Wasmtime takes to copy them
//! into the guest (`HostState::lent`).

use std::sync::Arc;

use wasmtime::component::{Resource, ResourceTable};
use wasmtime_wasi::sockets::SocketAddrUse;
use wasmtime_wasi::{DirPerms, FilePerms, WasiCtx, WasiCtxBuilder, WasiCtxView, WasiView};

use torvyn_resources::{DefaultResourceManager, OwnerId, PayloadRef};
use torvyn_security::{SocketUse, WasiConfiguration};
use torvyn_types::{BufferHandle, ComponentId, FlowId, ResourceId, TraceContext};

/// Sentinel value that the `mutable-buffer.freeze` impl writes into the
/// retired [`HostMutableBuffer`] wrapper so its eventual host-side
/// `drop` callback knows the manager-wide buffer has already moved to
/// the new [`HostBuffer`] wrapper and must not be double-released.
const FROZEN_SENTINEL: BufferHandle = BufferHandle::new(ResourceId::new(u32::MAX, u32::MAX));

use crate::wit_bindings::data_sink::torvyn::streaming::types as wit_types;
use crate::wit_bindings::data_source::torvyn::streaming::buffer_allocator as wit_alloc;

/// Maximum capacity for a single mutable buffer (16 MiB), per `types.wit`
/// note C01-3 ("internal buffer capacity is capped at 16 MiB").
const MAX_BUFFER_CAPACITY: u64 = 16 * 1024 * 1024;

/// Host state stored in each Wasmtime `Store`.
///
/// This is the `T` in `Store<T>`. It holds Torvyn-specific context: the
/// component identity, store-level resource limits, the fuel budget that
/// was applied at instantiation, a [`ResourceTable`] mapping per-store
/// `Resource<T>` handles to host wrapper structs, an `Arc` to the shared
/// [`DefaultResourceManager`] that owns the actual buffer bytes, and a
/// [`FlowId`] used as the accounting key for every manager call originating
/// from this instance.
///
/// The struct is single-owner: only the owning `Store<HostState>` ever
/// holds a `&mut HostState`. The manager's interior `Mutex` is the sole
/// synchronisation point on the hot path.
pub(crate) struct HostState {
    /// The component ID for this instance.
    pub(crate) component_id: ComponentId,

    /// Resource limits for this store.
    pub(crate) limits: wasmtime::StoreLimits,

    /// This component's fuel budget **per guest invocation**.
    ///
    /// The invoker resets the store's fuel to this value before every guest
    /// call (see `WasmtimeInvoker::refuel`), which is what makes the budget
    /// per-invocation — as [`WasmtimeEngineConfig::default_fuel`] documents —
    /// rather than a per-lifetime cap that would trap a healthy component once
    /// its *cumulative* consumption crossed the budget.
    ///
    /// Zero means fuel budgeting is disabled for this store; it is set to zero
    /// exactly when the engine was built without `consume_fuel`, so a non-zero
    /// budget guarantees `Store::set_fuel` succeeds.
    ///
    /// [`WasmtimeEngineConfig::default_fuel`]: crate::WasmtimeEngineConfig::default_fuel
    pub(crate) fuel_budget: u64,

    /// Resource table shared by Torvyn host resources
    /// (`buffer`, `mutable-buffer`, `flow-context`) and the
    /// `wasmtime-wasi` Preview-2 resource types (`input-stream`,
    /// `output-stream`, `error`, etc.). Per-store: each
    /// `Resource<T>` is meaningful only inside this store.
    pub(crate) table: ResourceTable,

    /// Shared manager that owns the buffer pool, ownership state machine,
    /// and copy ledger. Cloned by `Arc::clone` from the engine; this is
    /// the only place the manager pointer lives during the lifetime of
    /// the store.
    pub(crate) resources: Arc<DefaultResourceManager>,

    /// Flow identifier used as the accounting key for every manager call
    /// originating from this instance. For Session 2.2 this is derived
    /// from the component ID; Session 2.3 wires real reactor-assigned
    /// flow identifiers.
    pub(crate) flow_id: FlowId,

    /// W3C trace context assigned to this component's flow, when the flow is
    /// being traced.
    ///
    /// Stamped by the reactor alongside [`Self::set_flow_id`], from the
    /// observability sink's per-flow context. `None` means the flow is not
    /// being traced — because observability is off, because the level is
    /// below Diagnostic, or because head sampling declined the flow — and the
    /// guest's `flow-context` accessors report empty identifiers, which is
    /// the W3C representation of "no trace".
    pub(crate) trace_context: Option<TraceContext>,

    /// The payload bytes this component's last `read` or `read-all` returned.
    ///
    /// A host function returns before Wasmtime copies its result into the
    /// guest, so the bytes have to be held somewhere that outlives the
    /// function. They are held here, which keeps them in place even if their
    /// buffer is reclaimed from another thread in the meantime.
    ///
    /// One is enough: by the time the guest can call `read` again it has its
    /// copy of the last result. What the last read of a call leaves here,
    /// [`Self::end_loan`] gives back when that call ends.
    lent: Option<PayloadRef>,

    /// WASI Preview-2 sandbox context, built from the component's resolved
    /// [`WasiConfiguration`] by [`build_wasi_ctx`].
    ///
    /// Guest components produced by `cargo-component` / TinyGo /
    /// `componentize-py` pull in WASI imports through their language runtimes
    /// even when the guest code itself never performs I/O. The host satisfies
    /// those imports through this context, which grants only what the
    /// component's capabilities allow — a deny-all configuration yields no
    /// filesystem preopens, no environment, discarded stdio, and no sockets.
    ///
    /// The engine links the full WASI Preview-2 surface into the linker
    /// ([`crate::wasmtime_engine`]), so access is gated here, by the context.
    /// Filesystem, environment, stdio, and network are gated precisely.
    /// `wasi:clocks` and `wasi:random` are always provided by `wasmtime-wasi`
    /// once linked and therefore cannot be denied at the context level; gating
    /// them would require selectively omitting their interfaces from the
    /// linker. `wasi:http` is not wired (it needs the `wasmtime-wasi-http`
    /// integration).
    pub(crate) wasi: WasiCtx,
}

/// Build a WASI Preview-2 context from a resolved [`WasiConfiguration`].
///
/// Applies the capabilities `wasmtime-wasi` can gate at the context level:
/// filesystem preopens, environment, stdout/stderr, and TCP/UDP sockets. A
/// deny-all configuration produces the most restrictive context
/// `wasmtime-wasi` ships (an empty [`WasiCtxBuilder`]).
///
/// See the [`HostState::wasi`] field docs for the capabilities that cannot be
/// gated here (clocks, random, http).
///
/// # COLD PATH — called once per `Store<HostState>` creation.
///
/// # Errors
/// Returns a human-readable reason if a granted directory cannot be preopened
/// (e.g. it does not exist or is not accessible). The caller wraps this in
/// [`EngineError::WasiConfigError`](crate::error::EngineError::WasiConfigError).
pub(crate) fn build_wasi_ctx(wasi: &WasiConfiguration) -> Result<WasiCtx, String> {
    let mut builder = WasiCtxBuilder::new();

    if wasi.allow_stdout {
        builder.inherit_stdout();
    }
    if wasi.allow_stderr {
        builder.inherit_stderr();
    }
    if wasi.allow_environment {
        builder.inherit_env();
    }

    for dir in &wasi.preopened_dirs {
        let mut dir_perms = DirPerms::empty();
        let mut file_perms = FilePerms::empty();
        if dir.read {
            dir_perms |= DirPerms::READ;
            file_perms |= FilePerms::READ;
        }
        if dir.write {
            dir_perms |= DirPerms::MUTATE;
            file_perms |= FilePerms::WRITE;
        }
        builder
            .preopened_dir(&dir.host_path, &dir.guest_path, dir_perms, file_perms)
            .map_err(|e| {
                format!(
                    "failed to preopen granted directory '{}': {e}",
                    dir.host_path
                )
            })?;
    }

    // Network. `wasmtime-wasi` enables TCP and UDP by default and asks one
    // check about every address a guest binds, connects to, or sends to; the
    // default check refuses them all. The check installed here is the
    // component's own policy, asked about each address and operation, so a
    // grant scoped to one host and port reaches that host and port and no
    // other. It used to be `inherit_network`, which allowed every address to
    // any network grant whatever its scope said — and since TCP was toggled
    // as a whole, a grant to connect was also a grant to listen.
    //
    // The families and name lookups are switched off unless granted, so a
    // component without a socket grant cannot so much as create a socket.
    let network = &wasi.network;
    builder.allow_tcp(network.allows_tcp());
    builder.allow_udp(network.allows_udp());
    builder.allow_ip_name_lookup(network.allows_name_lookup());
    if !network.is_deny_all() {
        let policy = network.clone();
        builder.socket_addr_check(move |address, operation| {
            let permitted = policy.permits(address, socket_use(operation));
            Box::pin(async move { permitted })
        });
    }

    Ok(builder.build())
}

/// The security policy's name for a socket operation `wasmtime-wasi` checks.
///
/// Exhaustive on purpose: an operation a future `wasmtime-wasi` adds must be
/// classified here before it can be checked, rather than fall through to an
/// answer chosen for some other operation.
#[inline]
fn socket_use(operation: SocketAddrUse) -> SocketUse {
    match operation {
        SocketAddrUse::TcpBind => SocketUse::TcpBind,
        SocketAddrUse::TcpConnect => SocketUse::TcpConnect,
        SocketAddrUse::UdpBind => SocketUse::UdpBind,
        SocketAddrUse::UdpConnect => SocketUse::UdpConnect,
        SocketAddrUse::UdpOutgoingDatagram => SocketUse::UdpSend,
    }
}

/// A fully-sandboxed (deny-all) WASI context, for tests that construct a
/// [`HostState`] directly without going through the engine.
#[cfg(test)]
pub(crate) fn deny_all_wasi_ctx() -> WasiCtx {
    build_wasi_ctx(&WasiConfiguration::deny_all()).expect("deny-all WASI context is infallible")
}

impl HostState {
    /// Construct a new host state, register the flow and the component
    /// with the manager, and return the populated state.
    ///
    /// The `wasi` context is built by [`build_wasi_ctx`] from the component's
    /// resolved [`WasiConfiguration`] and passed in by the caller.
    ///
    /// # COLD PATH — called once per `Store<HostState>` creation.
    pub(crate) fn new(
        component_id: ComponentId,
        limits: wasmtime::StoreLimits,
        fuel_budget: u64,
        resources: Arc<DefaultResourceManager>,
        flow_id: FlowId,
        wasi: WasiCtx,
    ) -> Self {
        // The flow is registered with the resource manager by the reactor,
        // once, under the reactor-assigned `FlowId` (see
        // `ReactorCoordinator::spawn_flow_with_instances`). At store-creation
        // time `flow_id` is still the unassigned sentinel, so registering here
        // would only create a stale per-component entry.
        resources.register_component(component_id, None);
        Self {
            component_id,
            limits,
            fuel_budget,
            table: ResourceTable::new(),
            resources,
            flow_id,
            trace_context: None,
            lent: None,
            wasi,
        }
    }

    /// Stamp the reactor-assigned flow identifier onto this store.
    ///
    /// Called once by the reactor after it assigns the flow's `FlowId` and
    /// before the flow driver runs, replacing the unassigned sentinel set at
    /// store creation. Every subsequent resource operation (copy accounting,
    /// allocation) is then attributed to the correct flow.
    ///
    /// # COLD PATH — called once per component instance at flow spawn.
    #[inline]
    pub(crate) fn set_flow_id(&mut self, flow_id: FlowId) {
        self.flow_id = flow_id;
    }

    /// Stamp the flow's W3C trace context onto this store.
    ///
    /// Called by the reactor at flow spawn, next to [`Self::set_flow_id`], so
    /// a guest calling `flow-context.trace-id()` receives the same trace
    /// identifier the host records its spans under — which is what lets a
    /// component's own logs be correlated with the host's trace.
    ///
    /// # COLD PATH — called once per component instance at flow spawn.
    #[inline]
    pub(crate) fn set_trace_context(&mut self, trace_context: TraceContext) {
        self.trace_context = Some(trace_context);
    }

    /// The [`OwnerId`] used when this instance is the principal of a
    /// manager call (allocate / write / read / drop).
    #[inline]
    pub(crate) fn component_owner(&self) -> OwnerId {
        OwnerId::Component(self.component_id)
    }

    /// Give back the payload bytes lent to this component, if any are.
    ///
    /// Called when a guest call ends, however it ends, and before the buffers
    /// the call was given are released. Their memory then returns to the pool
    /// as they are, rather than when the component next reads something.
    ///
    /// # HOT PATH — called per guest invocation.
    #[inline]
    pub(crate) fn end_loan(&mut self) {
        self.lent = None;
    }
}

impl WasiView for HostState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl Drop for HostState {
    /// No manager-side cleanup on `HostState` drop — by design, because
    /// cleanup happens earlier and at a better-informed layer.
    ///
    /// Buffers are reclaimed at two points, neither of which is here:
    ///
    /// - **Per element**, by `WasmtimeInvoker::reclaim_input_element`, as
    ///   soon as a consumed element's `process` / `push` call returns.
    ///   This is what keeps a long-running flow's memory bounded.
    /// - **Per flow**, by the reactor coordinator when it reaps a terminal
    ///   flow, via `DefaultResourceManager::reclaim_flow_buffers` — the
    ///   "return buffers to the pool but retain the copy ledger" mode, so
    ///   post-mortem copy-accounting queries still report real numbers.
    ///   (`release_flow_resources` is the stronger variant that also drops
    ///   the ledger entry, which would zero those queries.)
    ///
    /// Doing it here instead would be strictly worse: `HostState` is
    /// per-component, so a drop-time sweep could not see buffers that had
    /// already moved downstream, and it would run only when the whole
    /// store is torn down rather than as each element is consumed.
    ///
    /// Payload bytes on loan to the component are not a buffer, and the field
    /// that holds them gives them back as it goes.
    fn drop(&mut self) {
        // Intentionally empty — see method-level comment.
    }
}

/// Host-side handle for a WIT `buffer` resource. Contains only the
/// manager-wide [`BufferHandle`] and the last-known owner; the bytes
/// live inside [`DefaultResourceManager`].
///
/// `pub` only because the bindgen `with:` re-export chain needs to publicly
/// reference this type; the module itself is `#[doc(hidden)]` so it does not
/// form part of the crate's public API.
pub struct HostBuffer {
    pub(crate) handle: BufferHandle,
    pub(crate) owner: OwnerId,
}

/// Host-side handle for a WIT `mutable-buffer` resource. See [`HostBuffer`]
/// for the `pub` rationale.
pub struct HostMutableBuffer {
    pub(crate) handle: BufferHandle,
    pub(crate) owner: OwnerId,
}

/// Host-side data for a WIT `flow-context` resource. See [`HostBuffer`] for
/// the `pub` rationale.
///
/// Session 2.2 stub: empty. Session 2.3 carries trace/span identifiers and
/// the deadline propagated from the reactor.
pub struct HostFlowContext;

// ---------------------------------------------------------------------------
// The imported `types` interface
// ---------------------------------------------------------------------------

/// `resource buffer`.
impl HostState {
    /// `buffer.size`
    pub(crate) fn buffer_size(&self, h: &Resource<HostBuffer>) -> wasmtime::Result<u64> {
        let buf = self.table.get(h)?;
        let len = self.resources.payload_len(buf.handle).map_err(map_err)?;
        Ok(u64::from(len))
    }

    /// `buffer.content-type`
    pub(crate) fn buffer_content_type(&self, h: &Resource<HostBuffer>) -> wasmtime::Result<String> {
        let buf = self.table.get(h)?;
        self.resources.content_type(buf.handle).map_err(map_err)
    }

    /// `buffer.read`
    ///
    /// The bytes returned are the buffer's own, lent until the next read or
    /// the end of the guest call.
    pub(crate) fn buffer_read(
        &mut self,
        h: &Resource<HostBuffer>,
        offset: u64,
        len: u64,
    ) -> wasmtime::Result<&[u8]> {
        let handle = self.table.get(h)?.handle;
        let total = self.resources.payload_len(handle).map_err(map_err)?;
        let (offset, len) = clamp_read_range(offset, len, total);
        self.lend(handle, offset, len)
    }

    /// `buffer.read-all`
    ///
    /// As [`Self::buffer_read`], for the whole payload.
    pub(crate) fn buffer_read_all(&mut self, h: &Resource<HostBuffer>) -> wasmtime::Result<&[u8]> {
        let handle = self.table.get(h)?.handle;
        let total = self.resources.payload_len(handle).map_err(map_err)?;
        self.lend(handle, 0, total)
    }

    /// Lend part of a payload to the guest, in place of what was lent last.
    ///
    /// An empty read moves nothing, so it lends nothing and records no copy.
    fn lend(&mut self, handle: BufferHandle, offset: u32, len: u32) -> wasmtime::Result<&[u8]> {
        self.end_loan();
        if len == 0 {
            return Ok(&[]);
        }
        let lent = self
            .resources
            .lend_payload(handle, offset, len, self.flow_id)
            .map_err(map_err)?;
        Ok(self.lent.insert(lent))
    }

    /// Called by Wasmtime when the guest drops an owned `buffer` handle
    /// without returning it. Releases the underlying manager entry.
    pub(crate) fn buffer_drop(&mut self, h: Resource<HostBuffer>) -> wasmtime::Result<()> {
        let buf: HostBuffer = self.table.delete(h)?;
        if buf.handle == FROZEN_SENTINEL {
            return Ok(());
        }
        self.resources
            .release(buf.handle, buf.owner)
            .map_err(map_err)
    }
}

/// `resource mutable-buffer`.
impl HostState {
    /// `mutable-buffer.write`
    ///
    /// `bytes` are the guest's, where they lie in its memory.
    pub(crate) fn mutable_buffer_write(
        &self,
        h: &Resource<HostMutableBuffer>,
        offset: u64,
        bytes: &[u8],
    ) -> wasmtime::Result<Result<(), wit_types::BufferError>> {
        let buf = self.table.get(h)?;
        let Ok(offset) = u32::try_from(offset) else {
            return Ok(Err(wit_types::BufferError::OutOfBounds));
        };
        Ok(self
            .resources
            .write_payload(buf.handle, buf.owner, offset, bytes, self.flow_id)
            .map_err(buffer_error_from))
    }

    /// `mutable-buffer.append`
    ///
    /// As [`Self::mutable_buffer_write`], at the end of the payload.
    pub(crate) fn mutable_buffer_append(
        &self,
        h: &Resource<HostMutableBuffer>,
        bytes: &[u8],
    ) -> wasmtime::Result<Result<(), wit_types::BufferError>> {
        let buf = self.table.get(h)?;
        let end = self.resources.payload_len(buf.handle).map_err(map_err)?;
        Ok(self
            .resources
            .write_payload(buf.handle, buf.owner, end, bytes, self.flow_id)
            .map_err(buffer_error_from))
    }

    /// `mutable-buffer.size`
    pub(crate) fn mutable_buffer_size(
        &self,
        h: &Resource<HostMutableBuffer>,
    ) -> wasmtime::Result<u64> {
        let buf = self.table.get(h)?;
        let len = self.resources.payload_len(buf.handle).map_err(map_err)?;
        Ok(u64::from(len))
    }

    /// `mutable-buffer.capacity`
    pub(crate) fn mutable_buffer_capacity(
        &self,
        h: &Resource<HostMutableBuffer>,
    ) -> wasmtime::Result<u64> {
        let buf = self.table.get(h)?;
        let info = self.resources.inspect(buf.handle).map_err(map_err)?;
        Ok(u64::from(info.payload_capacity))
    }

    /// `mutable-buffer.set-content-type`
    pub(crate) fn mutable_buffer_set_content_type(
        &self,
        h: &Resource<HostMutableBuffer>,
        content_type: &str,
    ) -> wasmtime::Result<()> {
        let buf = self.table.get(h)?;
        self.resources
            .set_content_type(buf.handle, buf.owner, content_type)
            .map_err(map_err)
    }

    /// `mutable-buffer.freeze`
    pub(crate) fn mutable_buffer_freeze(
        &mut self,
        h: &Resource<HostMutableBuffer>,
    ) -> wasmtime::Result<Resource<HostBuffer>> {
        // `freeze` is a host-side relabel: the manager owns the bytes and
        // the WIT semantics ("mutable-buffer handle is consumed; an
        // immutable buffer handle is returned, ownership transfers to the
        // caller") map to "drop the mutable wrapper from the per-store
        // table, push an immutable wrapper that points at the same
        // manager-wide `BufferHandle`". The manager's state machine sees
        // no transition — the buffer remains owned by the component.
        //
        // `freeze` is a resource method, so the guest passes a *borrowed*
        // `self`. We cannot `delete` a borrowed handle, so instead:
        //   1. Read the manager-wide handle + owner via `get`.
        //   2. Mark the mutable entry as "frozen" by zeroing its handle —
        //      the eventual host-side `drop` callback then skips the
        //      manager release. (Manager ownership has already passed to
        //      the new `HostBuffer` wrapper.)
        //   3. Push a fresh `HostBuffer` wrapper and return that.
        let (handle, owner) = {
            let mb = self.table.get_mut(h)?;
            let result = (mb.handle, mb.owner);
            mb.handle = FROZEN_SENTINEL;
            result
        };
        let frozen = HostBuffer { handle, owner };
        let resource = self
            .table
            .push(frozen)
            .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
        Ok(resource)
    }

    /// Called by Wasmtime when the guest drops an owned `mutable-buffer`
    /// handle. The wrapper points at the freeze sentinel when `freeze` already
    /// handed manager ownership off to a new immutable wrapper; in that case
    /// there is nothing to release here.
    pub(crate) fn mutable_buffer_drop(
        &mut self,
        h: Resource<HostMutableBuffer>,
    ) -> wasmtime::Result<()> {
        let buf: HostMutableBuffer = self.table.delete(h)?;
        if buf.handle == FROZEN_SENTINEL {
            return Ok(());
        }
        self.resources
            .release(buf.handle, buf.owner)
            .map_err(map_err)
    }
}

/// `resource flow-context`.
impl HostState {
    /// `flow-context.trace-id`: the flow's W3C trace id, lower-case hex, or an
    /// empty string when the flow is not being traced.
    pub(crate) fn flow_context_trace_id(&self) -> String {
        self.trace_context
            .map(|ctx| ctx.trace_id.to_string())
            .unwrap_or_default()
    }

    /// `flow-context.span-id`: the flow's root span id, lower-case hex, or an
    /// empty string when the flow is not being traced.
    ///
    /// This is the span the host records the component's own invocation spans
    /// under, so a guest that emits its own telemetry should use it as the
    /// parent.
    pub(crate) fn flow_context_span_id(&self) -> String {
        self.trace_context
            .map(|ctx| ctx.span_id.to_string())
            .unwrap_or_default()
    }

    /// `flow-context.deadline-ns`. Not yet plumbed: the reactor enforces
    /// `component_invocation_timeout` host-side rather than surfacing a
    /// budget to the guest, so this reports 0 ("no deadline") rather than a
    /// value a component could act on.
    pub(crate) fn flow_context_deadline_ns(&self) -> u64 {
        0
    }

    /// `flow-context.flow-id`: the reactor-assigned flow id this component is
    /// running under.
    pub(crate) fn flow_context_flow_id(&self) -> String {
        self.flow_id.to_string()
    }

    /// Called by Wasmtime when the guest drops an owned `flow-context`.
    pub(crate) fn flow_context_drop(
        &mut self,
        h: Resource<HostFlowContext>,
    ) -> wasmtime::Result<()> {
        self.table.delete(h)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// buffer-allocator::Host — the imported allocator interface
// ---------------------------------------------------------------------------

impl wit_alloc::Host for HostState {
    async fn allocate(
        &mut self,
        capacity_hint: u64,
    ) -> wasmtime::Result<Result<Resource<HostMutableBuffer>, wit_types::BufferError>> {
        if capacity_hint > MAX_BUFFER_CAPACITY {
            return Ok(Err(wit_types::BufferError::CapacityExceeded));
        }
        // SAFETY of cast: `capacity_hint <= MAX_BUFFER_CAPACITY` (16 MiB),
        // which fits in u32.
        let min_capacity = capacity_hint as u32;
        let owner = self.component_owner();
        let handle = match self.resources.allocate(owner, min_capacity, self.flow_id) {
            Ok(h) => h,
            Err(e) => return Ok(Err(buffer_error_from(e))),
        };
        let wrapper = HostMutableBuffer { handle, owner };
        let resource = self
            .table
            .push(wrapper)
            .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
        Ok(Ok(resource))
    }

    async fn clone_into_mutable(
        &mut self,
        source: Resource<HostBuffer>,
    ) -> wasmtime::Result<Result<Resource<HostMutableBuffer>, wit_types::BufferError>> {
        let src = self.table.get(&source)?;
        let src_handle = src.handle;
        let src_owner = src.owner;
        let owner = self.component_owner();

        // Read the source bytes (records HostToComponent copy event).
        let total = self.resources.payload_len(src_handle).map_err(map_err)?;
        let bytes = if total == 0 {
            Vec::new()
        } else {
            self.resources
                .read_payload(src_handle, src_owner, 0, total, self.flow_id)
                .map_err(map_err)?
        };

        // Allocate the destination.
        let dst_handle = match self.resources.allocate(owner, total.max(1), self.flow_id) {
            Ok(h) => h,
            Err(e) => return Ok(Err(buffer_error_from(e))),
        };

        // Copy in (records ComponentToHost copy event).
        if !bytes.is_empty() {
            if let Err(e) = self
                .resources
                .write_payload(dst_handle, owner, 0, &bytes, self.flow_id)
            {
                // Roll back the allocation on failure.
                let _ = self.resources.release(dst_handle, owner);
                return Ok(Err(buffer_error_from(e)));
            }
        }

        let wrapper = HostMutableBuffer {
            handle: dst_handle,
            owner,
        };
        let resource = self
            .table
            .push(wrapper)
            .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
        Ok(Ok(resource))
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Clamp `(offset, len)` (both expressed in WIT-level u64) into a u32 pair
/// safe for the manager. Out-of-range offsets yield zero-length reads, in
/// line with the WIT note: "Returns fewer bytes if the buffer is shorter
/// than offset + len".
#[inline]
fn clamp_read_range(offset: u64, len: u64, payload_len: u32) -> (u32, u32) {
    let total = u64::from(payload_len);
    if offset >= total {
        return (0, 0);
    }
    let remaining = total - offset;
    let clamped_len = len.min(remaining);
    // Safe: offset < total <= u32::MAX after manager caps capacity at 16 MiB.
    (offset as u32, clamped_len as u32)
}

/// Surface a manager error as a wasmtime trap. This is the bindgen
/// `trappable_imports` convention — recoverable WIT-level errors are
/// returned as `Ok(Err(BufferError))` instead.
#[inline]
fn map_err(err: torvyn_types::ResourceError) -> wasmtime::Error {
    wasmtime::Error::msg(err.to_string())
}

/// Map a [`torvyn_types::ResourceError`] to the WIT `buffer-error` variant
/// the guest expects.
#[inline]
fn buffer_error_from(err: torvyn_types::ResourceError) -> wit_types::BufferError {
    use torvyn_types::ResourceError;
    match err {
        ResourceError::CapacityExceeded { .. } | ResourceError::BudgetExceeded { .. } => {
            wit_types::BufferError::CapacityExceeded
        }
        ResourceError::OutOfBounds { .. } => wit_types::BufferError::OutOfBounds,
        other => wit_types::BufferError::AllocationFailed(other.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use torvyn_security::PreopenedDir;
    use torvyn_types::ResourceState;
    use wit_alloc::Host as _;

    #[test]
    fn build_wasi_ctx_deny_all_is_infallible() {
        // The most restrictive configuration must always build.
        assert!(build_wasi_ctx(&WasiConfiguration::deny_all()).is_ok());
    }

    #[test]
    fn build_wasi_ctx_applies_non_filesystem_grants() {
        // Environment, stdio, and socket grants are applied with no I/O and
        // therefore never fail to build.
        let mut wasi = WasiConfiguration::from_grant_strings(&[
            "network:tcp-connect:192.0.2.10:443",
            "network:tcp-listen",
            "network:udp:*:53",
        ])
        .expect("valid grants");
        wasi.allow_environment = true;
        wasi.allow_stdout = true;
        wasi.allow_stderr = true;
        assert!(build_wasi_ctx(&wasi).is_ok());
    }

    #[test]
    fn every_checked_socket_operation_maps_to_its_own_policy_operation() {
        // A mapping that sent two operations to one policy answer would let a
        // grant for one through as the other — a connect grant as a listen.
        let mapped = [
            socket_use(SocketAddrUse::TcpBind),
            socket_use(SocketAddrUse::TcpConnect),
            socket_use(SocketAddrUse::UdpBind),
            socket_use(SocketAddrUse::UdpConnect),
            socket_use(SocketAddrUse::UdpOutgoingDatagram),
        ];
        assert_eq!(
            mapped,
            [
                SocketUse::TcpBind,
                SocketUse::TcpConnect,
                SocketUse::UdpBind,
                SocketUse::UdpConnect,
                SocketUse::UdpSend,
            ]
        );
    }

    #[test]
    fn build_wasi_ctx_preopens_existing_directory() {
        // A granted directory that exists is preopened successfully — the
        // positive half of filesystem capability enforcement.
        let tmp = std::env::temp_dir();
        let mut wasi = WasiConfiguration::deny_all();
        wasi.preopened_dirs.push(PreopenedDir {
            host_path: tmp.to_string_lossy().into_owned(),
            guest_path: "/sandbox".to_owned(),
            read: true,
            write: false,
        });
        assert!(
            build_wasi_ctx(&wasi).is_ok(),
            "preopen of an existing directory must succeed"
        );
    }

    #[test]
    fn build_wasi_ctx_missing_preopen_directory_errors() {
        // A granted directory that does not exist surfaces a descriptive
        // error (which `create_store` maps to `EngineError::WasiConfigError`),
        // rather than silently dropping the grant.
        let mut wasi = WasiConfiguration::deny_all();
        wasi.preopened_dirs.push(PreopenedDir {
            host_path: "/torvyn-nonexistent/never/exists".to_owned(),
            guest_path: "/data".to_owned(),
            read: true,
            write: false,
        });
        // `WasiCtx` is not `Debug`, so match rather than `expect_err`.
        let err = match build_wasi_ctx(&wasi) {
            Ok(_) => panic!("a missing preopen directory must error"),
            Err(e) => e,
        };
        assert!(
            err.contains("preopen"),
            "error should describe the failed preopen, got: {err}"
        );
    }

    fn test_state(component_id: u64, flow_id: u64) -> HostState {
        let resources = Arc::new(DefaultResourceManager::new_for_testing());
        // In production the reactor registers the flow under its assigned
        // `FlowId` before the driver runs; do the same here so the
        // copy-accounting assertions below see a live ledger entry.
        resources.register_flow(FlowId::new(flow_id));
        HostState::new(
            ComponentId::new(component_id),
            wasmtime::StoreLimitsBuilder::new().build(),
            1_000_000,
            resources,
            FlowId::new(flow_id),
            deny_all_wasi_ctx(),
        )
    }

    #[tokio::test]
    async fn host_state_allocate_pushes_to_manager() {
        let mut state = test_state(7, 7);
        let resources = Arc::clone(&state.resources);

        let result = state.allocate(256).await.expect("trap-free");
        let resource = result.expect("allocator success");

        assert_eq!(resources.live_resource_count(), 1);
        let mb = state.table.get(&resource).expect("entry present");
        assert_eq!(mb.owner, OwnerId::Component(ComponentId::new(7)));

        let inspect = resources.inspect(mb.handle).expect("inspect");
        assert_eq!(inspect.owner, OwnerId::Component(ComponentId::new(7)));
        assert_eq!(inspect.state, ResourceState::Owned);
    }

    #[tokio::test]
    async fn host_state_write_records_copy_event() {
        let mut state = test_state(7, 7);
        let resources = Arc::clone(&state.resources);
        let flow = state.flow_id;

        let resource = state
            .allocate(256)
            .await
            .expect("trap-free")
            .expect("allocator success");
        let bytes = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let inner = state
            .mutable_buffer_write(&resource, 0, &bytes)
            .expect("trap-free");
        assert!(inner.is_ok());

        let stats = resources.flow_copy_stats(flow);
        assert_eq!(stats.total_copy_ops, 1);
        assert_eq!(stats.total_payload_bytes, 16);
    }

    #[tokio::test]
    async fn host_state_freeze_is_relabel() {
        let mut state = test_state(7, 7);
        let resources = Arc::clone(&state.resources);
        let flow = state.flow_id;
        let cid = state.component_id;

        let mb_resource = state
            .allocate(256)
            .await
            .expect("trap-free")
            .expect("allocator success");
        let mb_handle = state.table.get(&mb_resource).expect("entry present").handle;

        state
            .mutable_buffer_write(&mb_resource, 0, &[0xAA; 16])
            .expect("trap-free")
            .expect("write success");

        let immutable = state
            .mutable_buffer_freeze(&mb_resource)
            .expect("trap-free");

        let entry = state.table.get(&immutable).expect("immutable entry");
        assert_eq!(
            entry.handle, mb_handle,
            "freeze preserves the manager-wide BufferHandle"
        );
        assert_eq!(
            entry.owner,
            OwnerId::Component(cid),
            "freeze does not transfer ownership"
        );
        assert_eq!(resources.live_resource_count(), 1);

        let stats = resources.flow_copy_stats(flow);
        assert_eq!(
            stats.total_copy_ops, 1,
            "freeze itself records no copy event"
        );
    }

    #[tokio::test]
    async fn host_state_read_records_copy_event() {
        let mut state = test_state(7, 7);
        let resources = Arc::clone(&state.resources);
        let flow = state.flow_id;

        let mb_resource = state
            .allocate(256)
            .await
            .expect("trap-free")
            .expect("allocator success");
        state
            .mutable_buffer_write(&mb_resource, 0, &[0xCC; 16])
            .expect("trap-free")
            .expect("write success");

        let immutable = state
            .mutable_buffer_freeze(&mb_resource)
            .expect("trap-free");

        let read_back = state.buffer_read_all(&immutable).expect("trap-free");
        assert_eq!(read_back, [0xCC; 16]);

        let stats = resources.flow_copy_stats(flow);
        assert_eq!(stats.total_copy_ops, 2);
        assert_eq!(stats.total_payload_bytes, 32);
    }

    /// Offsets and lengths arrive as the contract's `u64`, and a buffer holds
    /// less than a `u32` can count, so most of their range is out of range.
    #[tokio::test]
    async fn host_state_handles_offsets_no_buffer_reaches() {
        const FAR: u64 = u32::MAX as u64 + 1;
        let mut state = test_state(7, 7);
        let buffer = state.allocate(256).await.expect("trap-free").expect("ok");

        for offset in [FAR, FAR + 1, u64::MAX] {
            assert!(
                matches!(
                    state.mutable_buffer_write(&buffer, offset, &[1]),
                    Ok(Err(wit_types::BufferError::OutOfBounds))
                ),
                "a write at {offset}"
            );
        }
        assert_eq!(state.mutable_buffer_size(&buffer).expect("size"), 0);

        state
            .mutable_buffer_append(&buffer, &[1, 2, 3])
            .expect("trap-free")
            .expect("append");
        let frozen = state.mutable_buffer_freeze(&buffer).expect("freeze");
        for (offset, len, expected) in [
            (0, u64::MAX, &[1, 2, 3][..]),
            (1, FAR, &[2, 3]),
            (FAR, 1, &[]),
            (FAR + 1, FAR, &[]),
            (u64::MAX, u64::MAX, &[]),
        ] {
            assert_eq!(
                state.buffer_read(&frozen, offset, len).expect("trap-free"),
                expected,
                "read({offset}, {len})"
            );
        }
    }

    /// What a read returns is the buffer's own memory, held until the next
    /// read or the end of the call.
    #[tokio::test]
    async fn host_state_holds_one_loan_at_a_time() {
        let mut state = test_state(7, 7);
        let mut frozen = Vec::new();
        for byte in [1, 2] {
            let buffer = state.allocate(64).await.expect("trap-free").expect("ok");
            state
                .mutable_buffer_write(&buffer, 0, &[byte; 64])
                .expect("trap-free")
                .expect("write");
            frozen.push(state.mutable_buffer_freeze(&buffer).expect("freeze"));
        }
        // A buffer that is released goes back to its pool once it is not lent.
        let resources = Arc::clone(&state.resources);
        let free = || {
            resources
                .pool_metrics(torvyn_resources::PoolTier::Small)
                .available
        };
        let before = free();
        let (second, first) = (frozen.pop().expect("two"), frozen.pop().expect("two"));

        assert_eq!(state.buffer_read_all(&first).expect("read"), [1; 64]);
        state.buffer_drop(first).expect("drop");
        assert_eq!(free(), before, "the first is released, and still lent");

        assert_eq!(state.buffer_read_all(&second).expect("read"), [2; 64]);
        state.buffer_drop(second).expect("drop");
        assert_eq!(free(), before + 1, "the second read ended the first loan");

        state.end_loan();
        assert_eq!(free(), before + 2);
        state.end_loan();
        assert_eq!(free(), before + 2, "there is nothing left to give back");
    }

    #[tokio::test]
    async fn host_state_drop_releases_to_pool() {
        let mut state = test_state(7, 7);
        let resources = Arc::clone(&state.resources);

        let mb_resource = state
            .allocate(256)
            .await
            .expect("trap-free")
            .expect("allocator success");
        assert_eq!(resources.live_resource_count(), 1);

        state.mutable_buffer_drop(mb_resource).expect("trap-free");

        assert_eq!(resources.live_resource_count(), 0);
    }

    #[tokio::test]
    async fn host_state_drop_does_not_reclaim_leaving_cleanup_to_the_reactor() {
        // Pinning the deliberate division of labour: dropping a
        // `HostState` does NOT return its outstanding buffers to the pool
        // or wipe its `CopyLedger` entry. Reclamation belongs to the
        // layers that can see the whole flow — the invoker frees each
        // element as it is consumed, and the reactor coordinator sweeps
        // the remainder via `reclaim_flow_buffers` when it reaps a
        // terminal flow. Keeping `Drop` inert is what lets post-flow copy
        // stats still be sampled.
        //
        // The buffers below are allocated directly against the manager and
        // never enter a flow, so neither of those paths applies to them.
        let resources = Arc::new(DefaultResourceManager::new_for_testing());
        let flow = FlowId::new(7);
        {
            let mut state = HostState::new(
                ComponentId::new(7),
                wasmtime::StoreLimitsBuilder::new().build(),
                1_000_000,
                Arc::clone(&resources),
                flow,
                deny_all_wasi_ctx(),
            );
            let _ = state.allocate(256).await.expect("trap-free").expect("ok");
            let _ = state.allocate(256).await.expect("trap-free").expect("ok");
            assert_eq!(resources.live_resource_count(), 2);
            // state goes out of scope here, invoking `Drop for HostState`,
            // which is intentionally a no-op for Phase 0.
        }
        assert_eq!(
            resources.live_resource_count(),
            2,
            "Drop must leave buffers allocated for post-mortem inspection"
        );
        // The same goes for the ledger entry — explicit teardown is
        // required to reclaim it.
        resources
            .release_flow_resources(flow)
            .expect("explicit release must succeed");
        assert_eq!(resources.live_resource_count(), 0);
    }

    #[tokio::test]
    async fn host_state_allocate_capacity_exceeded() {
        let mut state = test_state(7, 7);
        let resources = Arc::clone(&state.resources);

        let outcome = state
            .allocate(MAX_BUFFER_CAPACITY + 1)
            .await
            .expect("trap-free");
        assert!(matches!(
            outcome,
            Err(wit_types::BufferError::CapacityExceeded)
        ));
        assert_eq!(resources.live_resource_count(), 0);
    }
}
