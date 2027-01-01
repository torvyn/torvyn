//! Host functions for the `torvyn:streaming/types` interface.
//!
//! These are registered here, function by function, and not by the
//! [`bindgen!`] output in [`crate::wit_bindings`] that the other interfaces
//! use, because of the four that carry a payload. The signatures `bindgen!`
//! gives a host function own their lists: the bytes of a `write` would arrive
//! in a `Vec` that Wasmtime had copied them into, and those of a `read` would
//! have to be copied into one to be returned. That is a second copy of every
//! payload, on every crossing, which the copy ledger has no way to see. The
//! types used here leave the bytes where they are:
//!
//! - [`WasmList`] describes a list in the guest's memory, and a `write` reads
//!   it there.
//! - `&[u8]` is a result Wasmtime copies into the guest's memory straight from
//!   the buffer.
//!
//! `bindgen!` offers neither (its tracking issue is
//! [bytecodealliance/wasmtime#5641]), and an interface is registered as a
//! whole, so the other ten functions are here with them.
//!
//! What `bindgen!` would have checked at compile time is checked by
//! `tests/wit_conformance.rs`: that this file provides every function and
//! resource the WIT declares, with the types it declares.
//!
//! [`bindgen!`]: wasmtime::component::bindgen
//! [bytecodealliance/wasmtime#5641]: https://github.com/bytecodealliance/wasmtime/issues/5641

use wasmtime::component::{Linker, Resource, ResourceType, WasmList};
use wasmtime::StoreContextMut;

use crate::host_state::{HostBuffer, HostFlowContext, HostMutableBuffer, HostState};

/// The interface's name as components import it.
const INTERFACE: &str = "torvyn:streaming/types@0.1.0";

/// Register the whole `types` interface with a linker.
///
/// Every function here does its work without waiting for anything, so they are
/// registered as plain functions rather than async ones, which would put a
/// future on the heap for each call.
///
/// # COLD PATH — called during pipeline linking.
///
/// # Errors
/// Returns an error if the linker already has any of these names.
pub(crate) fn add_to_linker(linker: &mut Linker<HostState>) -> wasmtime::Result<()> {
    type Store<'a> = StoreContextMut<'a, HostState>;
    type Buffer = Resource<HostBuffer>;
    type MutableBuffer = Resource<HostMutableBuffer>;
    type FlowContext = Resource<HostFlowContext>;

    let mut types = linker.instance(INTERFACE)?;

    // resource buffer
    types.resource(
        "buffer",
        ResourceType::host::<HostBuffer>(),
        |mut store, rep| store.data_mut().buffer_drop(Resource::new_own(rep)),
    )?;
    types.func_wrap(
        "[method]buffer.size",
        |store: Store<'_>, (buffer,): (Buffer,)| Ok((store.data().buffer_size(&buffer)?,)),
    )?;
    types.func_wrap(
        "[method]buffer.content-type",
        |store: Store<'_>, (buffer,): (Buffer,)| Ok((store.data().buffer_content_type(&buffer)?,)),
    )?;
    types.func_wrap(
        "[method]buffer.read",
        |mut store: Store<'_>, (buffer, offset, len): (Buffer, u64, u64)| {
            let bytes = store.data_mut().buffer_read(&buffer, offset, len)?;
            // SAFETY: The bytes are on loan to `HostState`, and go straight
            // from here to Wasmtime as the function's result.
            Ok((unsafe { until_copied(bytes) },))
        },
    )?;
    types.func_wrap(
        "[method]buffer.read-all",
        |mut store: Store<'_>, (buffer,): (Buffer,)| {
            let bytes = store.data_mut().buffer_read_all(&buffer)?;
            // SAFETY: As for `read`.
            Ok((unsafe { until_copied(bytes) },))
        },
    )?;

    // resource mutable-buffer
    types.resource(
        "mutable-buffer",
        ResourceType::host::<HostMutableBuffer>(),
        |mut store, rep| store.data_mut().mutable_buffer_drop(Resource::new_own(rep)),
    )?;
    types.func_wrap(
        "[method]mutable-buffer.write",
        |store: Store<'_>, (buffer, offset, bytes): (MutableBuffer, u64, WasmList<u8>)| {
            let bytes = bytes.as_le_slice(&store);
            Ok((store.data().mutable_buffer_write(&buffer, offset, bytes)?,))
        },
    )?;
    types.func_wrap(
        "[method]mutable-buffer.append",
        |store: Store<'_>, (buffer, bytes): (MutableBuffer, WasmList<u8>)| {
            let bytes = bytes.as_le_slice(&store);
            Ok((store.data().mutable_buffer_append(&buffer, bytes)?,))
        },
    )?;
    types.func_wrap(
        "[method]mutable-buffer.size",
        |store: Store<'_>, (buffer,): (MutableBuffer,)| {
            Ok((store.data().mutable_buffer_size(&buffer)?,))
        },
    )?;
    types.func_wrap(
        "[method]mutable-buffer.capacity",
        |store: Store<'_>, (buffer,): (MutableBuffer,)| {
            Ok((store.data().mutable_buffer_capacity(&buffer)?,))
        },
    )?;
    types.func_wrap(
        "[method]mutable-buffer.set-content-type",
        |store: Store<'_>, (buffer, content_type): (MutableBuffer, String)| {
            store
                .data()
                .mutable_buffer_set_content_type(&buffer, &content_type)
        },
    )?;
    types.func_wrap(
        "[method]mutable-buffer.freeze",
        |mut store: Store<'_>, (buffer,): (MutableBuffer,)| {
            Ok((store.data_mut().mutable_buffer_freeze(&buffer)?,))
        },
    )?;

    // resource flow-context
    types.resource(
        "flow-context",
        ResourceType::host::<HostFlowContext>(),
        |mut store, rep| store.data_mut().flow_context_drop(Resource::new_own(rep)),
    )?;
    types.func_wrap(
        "[method]flow-context.trace-id",
        |store: Store<'_>, (_,): (FlowContext,)| Ok((store.data().flow_context_trace_id(),)),
    )?;
    types.func_wrap(
        "[method]flow-context.span-id",
        |store: Store<'_>, (_,): (FlowContext,)| Ok((store.data().flow_context_span_id(),)),
    )?;
    types.func_wrap(
        "[method]flow-context.deadline-ns",
        |store: Store<'_>, (_,): (FlowContext,)| Ok((store.data().flow_context_deadline_ns(),)),
    )?;
    types.func_wrap(
        "[method]flow-context.flow-id",
        |store: Store<'_>, (_,): (FlowContext,)| Ok((store.data().flow_context_flow_id(),)),
    )?;

    Ok(())
}

/// Give lent payload bytes the `'static` lifetime a host function's result
/// must have.
///
/// Wasmtime asks for it because the function has returned by the time its
/// result is copied into the guest. What the bytes really live for is their
/// loan, held in `HostState::lent`, and that is long enough:
///
/// - The loan keeps the bytes in memory and unchanged, whatever happens to
///   their buffer. See [`torvyn_resources::PayloadRef`].
/// - It ends only when the component next calls `read` or `read-all`, when the
///   guest call ends, or when the store is dropped. None of them can come
///   before the copy. Until Wasmtime has made it, the only guest code that
///   runs is the component's own allocator, asked for room to copy into, and
///   the Component Model traps a component that calls an import from there.
///   The guest call has not ended, because the guest is waiting for this
///   result; and abandoning it part way unwinds the copy before anything else.
/// - Wasmtime keeps nothing of a result once it has copied it.
///
/// `tests/payload_path.rs` holds each of these to what Wasmtime does.
///
/// # Safety
/// `bytes` must be on loan to the `HostState` whose component is being
/// answered, or be empty, and must be returned to Wasmtime as the result of the
/// host function that borrowed them, and not be kept.
#[inline]
unsafe fn until_copied(bytes: &[u8]) -> &'static [u8] {
    // SAFETY: The same memory, for as long as the caller promises it is used.
    unsafe { std::slice::from_raw_parts(bytes.as_ptr(), bytes.len()) }
}
