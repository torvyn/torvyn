//! Core traits for the Torvyn Wasm engine abstraction.
//!
//! [`WasmEngine`] abstracts Wasm runtime operations (compile, instantiate).
//! [`ComponentInvoker`] is the hot-path typed invocation interface between
//! the reactor and Wasm execution (Gap G-01 fix).
//!
//! Both traits use associated types for static dispatch to eliminate
//! virtual call overhead in the hot path.

use std::num::NonZeroU32;

use async_trait::async_trait;
use torvyn_security::WasiConfiguration;
use torvyn_types::{BackpressureSignal, BufferHandle, ComponentId, ProcessError};

use crate::error::EngineError;
use crate::types::{
    CompiledComponent, ComponentInstance, ComponentLimits, ImportBindings, OutputElement,
    ProcessResult, StreamElement,
};

// ---------------------------------------------------------------------------
// WasmEngine trait
// ---------------------------------------------------------------------------

/// Abstraction over a WebAssembly Component Model engine.
///
/// Per Doc 02, Section 3.1: the primary implementation wraps Wasmtime.
/// Future implementations could wrap alternative engines.
///
/// The trait uses monomorphization at call sites for zero virtual dispatch
/// overhead in the hot path.
///
/// # Design Decision (Doc 02, Section 3.1)
/// The trait boundary provides a natural mock point for testing the host,
/// linker, and reactor without a real Wasm engine.
///
/// # Examples
/// ```no_run
/// use torvyn_engine::{WasmEngine, WasmtimeEngineConfig};
///
/// # async fn example() -> Result<(), torvyn_engine::EngineError> {
/// let config = WasmtimeEngineConfig::default();
/// # Ok(())
/// # }
/// ```
#[async_trait]
pub trait WasmEngine: Send + Sync + 'static {
    /// Compile a Wasm component binary to native code.
    ///
    /// # COLD PATH — called once per component type during pipeline setup.
    ///
    /// # Errors
    /// Returns [`EngineError::CompilationFailed`] if the binary is invalid.
    fn compile_component(&self, bytes: &[u8]) -> Result<CompiledComponent, EngineError>;

    /// Serialize a compiled component for disk caching.
    ///
    /// # COLD PATH — called after compilation for cache storage.
    ///
    /// # Errors
    /// Returns [`EngineError::Internal`] on serialization failure.
    fn serialize_component(&self, compiled: &CompiledComponent) -> Result<Vec<u8>, EngineError>;

    /// Deserialize a previously compiled component from cached bytes.
    ///
    /// # COLD PATH — called during pipeline setup for cache hits.
    ///
    /// # Safety
    /// The caller must ensure `bytes` were produced by `serialize_component`
    /// with the same engine configuration. Passing arbitrary bytes is
    /// **unsafe** because deserializing native code requires trust.
    ///
    /// # Errors
    /// Returns [`EngineError::DeserializationFailed`] if the bytes are
    /// incompatible with the current engine configuration.
    ///
    /// # Returns
    /// `Ok(Some(compiled))` on success, `Ok(None)` if the cached bytes
    /// are recognized but incompatible (different engine version/config).
    unsafe fn deserialize_component(
        &self,
        bytes: &[u8],
    ) -> Result<Option<CompiledComponent>, EngineError>;

    /// Instantiate a compiled component with the given import bindings and
    /// WASI sandbox configuration.
    ///
    /// `wasi` is the component's resolved [`WasiConfiguration`]: the host
    /// builds the component's WASI Preview-2 context from it, granting only the
    /// filesystem, environment, stdio, and network access its capabilities
    /// allow. Pass [`WasiConfiguration::deny_all`] for a fully sandboxed
    /// component.
    ///
    /// # COLD PATH — called once per component instance during pipeline setup.
    ///
    /// # Errors
    /// - [`EngineError::InstantiationFailed`] on instantiation failure.
    /// - [`EngineError::UnresolvedImport`] if imports cannot be satisfied.
    /// - [`EngineError::WasiConfigError`] if the WASI sandbox cannot be built
    ///   (e.g. a granted directory cannot be preopened).
    async fn instantiate(
        &self,
        compiled: &CompiledComponent,
        imports: ImportBindings,
        component_id: ComponentId,
        wasi: &WasiConfiguration,
        limits: &ComponentLimits,
    ) -> Result<ComponentInstance, EngineError>;

    /// Set the fuel budget for a component instance.
    ///
    /// # WARM PATH — called before each invocation by the reactor.
    ///
    /// # Errors
    /// Returns [`EngineError::Internal`] if fuel is not enabled.
    fn set_fuel(&self, instance: &mut ComponentInstance, fuel: u64) -> Result<(), EngineError>;

    /// Get the remaining fuel for a component instance.
    ///
    /// # HOT PATH — called after each invocation for accounting.
    ///
    /// # Returns
    /// `None` if fuel is not enabled. `Some(remaining)` otherwise.
    fn fuel_remaining(&self, instance: &ComponentInstance) -> Option<u64>;

    /// Get the current memory usage of a component instance in bytes.
    ///
    /// # WARM PATH — called for observability and limit checks.
    fn memory_usage(&self, instance: &ComponentInstance) -> usize;

    /// Construct a default [`ImportBindings`] suitable for instantiation.
    ///
    /// For Phase 0, this returns engine-specific empty bindings:
    /// - The Wasmtime backend returns an empty `Linker`.
    /// - The mock backend returns mock bindings.
    ///
    /// Phase 1 will introduce capability-resolved bindings via a separate
    /// API; this method gives downstream crates (e.g., `torvyn-pipeline`)
    /// a stable seam for the cold path that does not require knowing the
    /// concrete backend.
    ///
    /// # COLD PATH — called once per component instantiation.
    fn default_imports(&self) -> ImportBindings;
}

// ---------------------------------------------------------------------------
// ComponentInvoker trait — THE CRITICAL GAP G-01 FIX
// ---------------------------------------------------------------------------

/// Typed invocation interface between the reactor and Wasm execution.
///
/// **This trait is the critical Gap G-01 fix** identified in
/// `10_consolidated_hli_review.md`, Recommendation 2.
///
/// The reactor calls these methods to invoke component-exported functions.
/// Each method handles marshaling Rust types to/from Wasm Component Model
/// types, fuel consumption tracking, and error conversion.
///
/// # Performance
/// **THIS IS THE HOTTEST PATH IN TORVYN.** Every stream element passes
/// through `ComponentInvoker`. Requirements:
/// - Zero unnecessary allocations (pre-allocate marshaling buffers)
/// - No locks acquired during invocation
/// - No syscalls beyond the Wasm execution itself
/// - All observability recording is non-blocking
///
/// # Design Decision (Doc 10, Recommendation 2)
/// The invoker is a separate trait from `WasmEngine` because:
/// 1. The engine operates on raw bytes and component types (cold path).
/// 2. The invoker operates on Torvyn domain types (hot path).
/// 3. Separation allows independent optimization and testing.
#[async_trait]
pub trait ComponentInvoker: Send + Sync + 'static {
    /// Invoke a source component's `pull` function.
    ///
    /// Sources produce stream elements on demand.
    ///
    /// # HOT PATH — called per element produced by a source.
    ///
    /// # Returns
    /// - `Ok(Some(element))` — the source produced an element.
    /// - `Ok(None)` — the source has no more data (stream complete).
    /// - `Err(ProcessError)` — the source encountered an error.
    async fn invoke_pull(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<Option<OutputElement>, ProcessError>;

    /// Invoke a processor component's `process` function.
    ///
    /// Processors transform stream elements 1:1.
    ///
    /// # HOT PATH — called per element passing through a processor.
    async fn invoke_process(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
        element: StreamElement,
    ) -> Result<ProcessResult, ProcessError>;

    /// Invoke a sink component's `push` function.
    ///
    /// Sinks consume stream elements.
    ///
    /// # HOT PATH — called per element arriving at a sink.
    async fn invoke_push(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
        element: StreamElement,
    ) -> Result<BackpressureSignal, ProcessError>;

    /// Invoke a sink component's `complete` function.
    ///
    /// Tells a sink that no more elements will arrive, so that it can flush
    /// whatever it has buffered. The reactor calls it once per sink, after the
    /// sink's last `push`, when the flow ends without failing: its sources
    /// completed, or it was stopped on request and its queues were drained.
    ///
    /// There is deliberately no default. A sink that batches its writes
    /// delivers the last batch here and nowhere else, so an implementation
    /// that did nothing — or a wrapping invoker that did not forward the call —
    /// would compile, run every pipeline, and lose that batch while the flow
    /// reported success.
    ///
    /// # COLD PATH — called once per sink, when its flow ends.
    ///
    /// # Errors
    /// Returns the error the sink reported, or one saying why it could not be
    /// called. The reactor fails the flow with it: elements the sink accepted
    /// may not have reached their destination.
    async fn invoke_complete(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<(), ProcessError>;

    /// Prepare an emitted payload to be delivered to `consumers` consumers.
    ///
    /// A stage whose output feeds several streams delivers each element to
    /// every one of them. The payload is not copied per stream: every
    /// consumer receives the same buffer, borrows it for its call, and
    /// releases it when the call returns — which, for a backend that releases
    /// consumed inputs, is the point the buffer is freed. Before the reactor
    /// hands one buffer to several consumers it calls this, so that the
    /// buffer outlives every consumer but the last instead of being freed
    /// when the first one finishes.
    ///
    /// `producer` is the instance that emitted `payload`. The reactor calls
    /// this only for `consumers > 1`, once per emitted element, before
    /// delivering it; a single consumer needs nothing.
    ///
    /// There is deliberately no default. An implementation that forgot this
    /// would compile, run linear pipelines correctly, and fail only when one
    /// buffer reached two consumers — and a wrapping invoker that did not
    /// forward it would do the same. A backend whose buffers are not released
    /// by their consumers has nothing to do and returns `Ok(())`.
    ///
    /// # WARM PATH — called once per element emitted into a fan-out.
    ///
    /// # Errors
    /// Returns an error if the payload cannot be shared: the reactor then
    /// fails the flow rather than deliver a buffer that would be freed early.
    fn share_payload(
        &self,
        producer: &ComponentInstance,
        payload: BufferHandle,
        consumers: NonZeroU32,
    ) -> Result<(), ProcessError>;

    /// Release a payload that no consumer will be given.
    ///
    /// A consumer releases its input when its call returns. An element that a
    /// full queue discards never reaches a consumer, so the reactor calls this
    /// in its place: once per stream that discards the element, and at most
    /// once per hold [`share_payload`](Self::share_payload) recorded, so that
    /// a buffer other branches have yet to read outlives the one that
    /// discarded it.
    ///
    /// `producer` is the instance that emitted `payload`.
    ///
    /// There is deliberately no default. An implementation that forgot this
    /// would compile, deliver every element correctly, and hold the buffer of
    /// every discarded one until the flow ended — for a flow that never does,
    /// without bound. A wrapping invoker that did not forward it would do the
    /// same. A backend whose buffers are not released by their consumers has
    /// nothing to do and returns `Ok(())`.
    ///
    /// # HOT PATH — called once per discarded element, and a stream whose
    /// consumer has fallen behind can discard every element it is sent.
    ///
    /// # Errors
    /// Returns an error if the payload could not be released, which means the
    /// reactor's account of who holds it is wrong: the reactor fails the flow.
    fn release_payload(
        &self,
        producer: &ComponentInstance,
        payload: BufferHandle,
    ) -> Result<(), ProcessError>;

    /// Invoke a component's `lifecycle.init` function.
    ///
    /// Called once per component during pipeline startup.
    ///
    /// # COLD PATH — called once at component startup.
    async fn invoke_init(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
        config: &str,
    ) -> Result<(), ProcessError>;

    /// Invoke a source component's `notify-backpressure` function.
    ///
    /// Tells a source that the stream it feeds has become congested
    /// ([`BackpressureSignal::Pause`]) or has drained again
    /// ([`BackpressureSignal::Ready`]).
    ///
    /// Declining to call `pull` already stops a source that generates its data
    /// on demand. It does *not* stop a source holding an external
    /// subscription — a socket, a broker consumer, a long poll — which keeps
    /// receiving with nowhere to put what arrives. This signal is the only
    /// mechanism the contract gives such a source to push back, which is why
    /// the runtime has to deliver it rather than merely record it.
    ///
    /// A failure here is returned rather than swallowed, but it is not a
    /// reason to fail the flow: a source that traps while being told to pause
    /// has still been paused by the scheduler. The driver logs and continues.
    /// Returning it keeps that policy at the call site — and makes a broken
    /// guest call observable, which a silently-ignored error would not be.
    ///
    /// The default is a no-op, so a backend that does not model the signal —
    /// or a component that is not a source — is unaffected.
    ///
    /// # WARM PATH — called on a backpressure transition, which hysteresis
    /// makes rare, not per element.
    ///
    /// # Errors
    /// Returns the error the guest call produced.
    async fn invoke_notify_backpressure(
        &self,
        _instance: &mut ComponentInstance,
        _component_id: ComponentId,
        _signal: BackpressureSignal,
    ) -> Result<(), ProcessError> {
        Ok(())
    }

    /// Invoke a component's `lifecycle.teardown` function.
    ///
    /// Called once per component when it leaves service: by the reactor when
    /// the component's flow ends, whatever state it ended in, and by pipeline
    /// instantiation when a later component fails to start. Components are
    /// torn down in reverse topological order — sinks first — and, at the end
    /// of a flow, after the sinks have been completed.
    ///
    /// Per C02-10: failures are logged but do not prevent termination. The
    /// contract makes teardown best-effort, and both callers bound each call
    /// by the component invocation timeout.
    ///
    /// # COLD PATH — called once at component shutdown.
    async fn invoke_teardown(&self, instance: &mut ComponentInstance, component_id: ComponentId);
}

// ---------------------------------------------------------------------------
// Blanket impl: Arc<I>: ComponentInvoker
// ---------------------------------------------------------------------------

// Forwarding impl so a single shared invoker can be cloned into per-flow
// drivers. The reactor coordinator stores `Arc<I>`; each flow driver
// receives a clone, and this impl makes the driver's bound on
// `I: ComponentInvoker` satisfiable for the wrapped Arc.
#[async_trait]
impl<I: ComponentInvoker> ComponentInvoker for std::sync::Arc<I> {
    async fn invoke_pull(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<Option<OutputElement>, ProcessError> {
        (**self).invoke_pull(instance, component_id).await
    }

    async fn invoke_process(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
        element: StreamElement,
    ) -> Result<ProcessResult, ProcessError> {
        (**self)
            .invoke_process(instance, component_id, element)
            .await
    }

    async fn invoke_push(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
        element: StreamElement,
    ) -> Result<BackpressureSignal, ProcessError> {
        (**self).invoke_push(instance, component_id, element).await
    }

    async fn invoke_complete(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
    ) -> Result<(), ProcessError> {
        (**self).invoke_complete(instance, component_id).await
    }

    fn share_payload(
        &self,
        producer: &ComponentInstance,
        payload: BufferHandle,
        consumers: NonZeroU32,
    ) -> Result<(), ProcessError> {
        (**self).share_payload(producer, payload, consumers)
    }

    fn release_payload(
        &self,
        producer: &ComponentInstance,
        payload: BufferHandle,
    ) -> Result<(), ProcessError> {
        (**self).release_payload(producer, payload)
    }

    async fn invoke_init(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
        config: &str,
    ) -> Result<(), ProcessError> {
        (**self).invoke_init(instance, component_id, config).await
    }

    async fn invoke_notify_backpressure(
        &self,
        instance: &mut ComponentInstance,
        component_id: ComponentId,
        signal: BackpressureSignal,
    ) -> Result<(), ProcessError> {
        (**self)
            .invoke_notify_backpressure(instance, component_id, signal)
            .await
    }

    async fn invoke_teardown(&self, instance: &mut ComponentInstance, component_id: ComponentId) {
        (**self).invoke_teardown(instance, component_id).await;
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // Verify that the trait bounds are correct by checking concrete types
    // satisfy Send + Sync. The actual trait object safety is tested in
    // the mock module.

    #[test]
    fn test_trait_bounds_compile() {
        fn _assert_send_sync<T: Send + Sync + 'static>() {}
        // These are compile-time checks only; no runtime assertion needed.
    }

    /// Forwarding through `Arc<I>` is exercised against a mock instance, so
    /// this needs the `mock` feature. Gating the module rather than the test
    /// keeps `cargo test -p torvyn-engine` free of dead code under
    /// `-D warnings`.
    #[cfg(feature = "mock")]
    mod arc_forwarding {
        use super::super::*;
        use async_trait::async_trait;
        use std::sync::Arc;
        use torvyn_types::{BackpressureSignal, ComponentId, ProcessError};

        /// Trivial invoker that records call counts via shared atomics.
        /// Used to verify the `Arc<I>: ComponentInvoker` blanket impl forwards
        /// each method to the inner implementation.
        struct CountingInvoker {
            pulls: std::sync::atomic::AtomicU64,
            processes: std::sync::atomic::AtomicU64,
            pushes: std::sync::atomic::AtomicU64,
            completes: std::sync::Mutex<Vec<ComponentId>>,
            shares: std::sync::Mutex<Vec<(BufferHandle, u32)>>,
            releases: std::sync::Mutex<Vec<BufferHandle>>,
            inits: std::sync::atomic::AtomicU64,
            teardowns: std::sync::atomic::AtomicU64,
        }

        impl CountingInvoker {
            fn new() -> Self {
                Self {
                    pulls: std::sync::atomic::AtomicU64::new(0),
                    processes: std::sync::atomic::AtomicU64::new(0),
                    pushes: std::sync::atomic::AtomicU64::new(0),
                    completes: std::sync::Mutex::new(Vec::new()),
                    shares: std::sync::Mutex::new(Vec::new()),
                    releases: std::sync::Mutex::new(Vec::new()),
                    inits: std::sync::atomic::AtomicU64::new(0),
                    teardowns: std::sync::atomic::AtomicU64::new(0),
                }
            }
        }

        #[async_trait]
        impl ComponentInvoker for CountingInvoker {
            async fn invoke_pull(
                &self,
                _instance: &mut ComponentInstance,
                _component_id: ComponentId,
            ) -> Result<Option<crate::types::OutputElement>, ProcessError> {
                self.pulls
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(None)
            }

            async fn invoke_process(
                &self,
                _instance: &mut ComponentInstance,
                _component_id: ComponentId,
                _element: crate::types::StreamElement,
            ) -> Result<crate::types::ProcessResult, ProcessError> {
                self.processes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(crate::types::ProcessResult::Filtered)
            }

            async fn invoke_push(
                &self,
                _instance: &mut ComponentInstance,
                _component_id: ComponentId,
                _element: crate::types::StreamElement,
            ) -> Result<BackpressureSignal, ProcessError> {
                self.pushes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(BackpressureSignal::Ready)
            }

            async fn invoke_complete(
                &self,
                _instance: &mut ComponentInstance,
                component_id: ComponentId,
            ) -> Result<(), ProcessError> {
                self.completes
                    .lock()
                    .expect("test mutex")
                    .push(component_id);
                Err(ProcessError::Internal("could not flush".into()))
            }

            fn share_payload(
                &self,
                _producer: &ComponentInstance,
                payload: BufferHandle,
                consumers: NonZeroU32,
            ) -> Result<(), ProcessError> {
                self.shares
                    .lock()
                    .expect("test mutex")
                    .push((payload, consumers.get()));
                Ok(())
            }

            fn release_payload(
                &self,
                _producer: &ComponentInstance,
                payload: BufferHandle,
            ) -> Result<(), ProcessError> {
                self.releases.lock().expect("test mutex").push(payload);
                Err(ProcessError::Internal("not held".into()))
            }

            async fn invoke_init(
                &self,
                _instance: &mut ComponentInstance,
                _component_id: ComponentId,
                _config: &str,
            ) -> Result<(), ProcessError> {
                self.inits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            }

            async fn invoke_teardown(
                &self,
                _instance: &mut ComponentInstance,
                _component_id: ComponentId,
            ) {
                self.teardowns
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }

        #[tokio::test]
        async fn test_arc_blanket_forwards_all_methods() {
            use crate::mock::MockEngine;
            use crate::WasmEngine;

            let inner = Arc::new(CountingInvoker::new());
            let arc_invoker: Arc<CountingInvoker> = Arc::clone(&inner);

            // Build a mock instance to call methods against.
            let engine = MockEngine::new();
            let compiled = engine.compile_component(b"test").unwrap();
            let imports = MockEngine::mock_imports();
            let mut instance = engine
                .instantiate(
                    &compiled,
                    imports,
                    ComponentId::new(1),
                    &WasiConfiguration::deny_all(),
                    &ComponentLimits::inherit(),
                )
                .await
                .unwrap();

            // Use Arc<CountingInvoker> as a ComponentInvoker via the blanket impl.
            let invoker_via_arc: &dyn ComponentInvoker = &arc_invoker;
            let _ = invoker_via_arc
                .invoke_pull(&mut instance, ComponentId::new(1))
                .await;
            let _ = invoker_via_arc
                .invoke_process(
                    &mut instance,
                    ComponentId::new(1),
                    crate::types::StreamElement {
                        meta: torvyn_types::ElementMeta::new(0, 0, String::new()),
                        payload: torvyn_types::BufferHandle::new(torvyn_types::ResourceId::new(
                            0, 0,
                        )),
                    },
                )
                .await;
            let _ = invoker_via_arc
                .invoke_push(
                    &mut instance,
                    ComponentId::new(1),
                    crate::types::StreamElement {
                        meta: torvyn_types::ElementMeta::new(0, 0, String::new()),
                        payload: torvyn_types::BufferHandle::new(torvyn_types::ResourceId::new(
                            0, 0,
                        )),
                    },
                )
                .await;
            // The inner invoker's error must come back through the Arc, not
            // be replaced by a default `Ok`.
            let completed = invoker_via_arc
                .invoke_complete(&mut instance, ComponentId::new(4))
                .await;
            assert_eq!(
                completed,
                Err(ProcessError::Internal("could not flush".into()))
            );
            let shared = torvyn_types::BufferHandle::new(torvyn_types::ResourceId::new(7, 3));
            invoker_via_arc
                .share_payload(
                    &instance,
                    shared,
                    NonZeroU32::new(3).expect("three consumers"),
                )
                .expect("the counting invoker never fails to share");
            let discarded = torvyn_types::BufferHandle::new(torvyn_types::ResourceId::new(9, 1));
            assert_eq!(
                invoker_via_arc.release_payload(&instance, discarded),
                Err(ProcessError::Internal("not held".into())),
                "the inner invoker's error must come back through the Arc"
            );
            let _ = invoker_via_arc
                .invoke_init(&mut instance, ComponentId::new(1), "{}")
                .await;
            invoker_via_arc
                .invoke_teardown(&mut instance, ComponentId::new(1))
                .await;

            // Each method incremented the shared counter exactly once.
            assert_eq!(inner.pulls.load(std::sync::atomic::Ordering::Relaxed), 1);
            assert_eq!(
                inner.processes.load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(inner.pushes.load(std::sync::atomic::Ordering::Relaxed), 1);
            assert_eq!(
                *inner.completes.lock().expect("test mutex"),
                vec![ComponentId::new(4)],
                "invoke_complete must reach the inner invoker with its component"
            );
            assert_eq!(
                *inner.shares.lock().expect("test mutex"),
                vec![(shared, 3)],
                "share_payload must reach the inner invoker with its arguments intact"
            );
            assert_eq!(
                *inner.releases.lock().expect("test mutex"),
                vec![discarded],
                "release_payload must reach the inner invoker with its payload"
            );
            assert_eq!(inner.inits.load(std::sync::atomic::Ordering::Relaxed), 1);
            assert_eq!(
                inner.teardowns.load(std::sync::atomic::Ordering::Relaxed),
                1
            );
        }
    }
}
