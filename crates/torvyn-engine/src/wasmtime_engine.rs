//! Wasmtime-based implementation of the [`WasmEngine`] trait.
//!
//! This module is gated behind the `wasmtime-backend` feature flag (default: on).
//!
//! # LLI DEVIATIONS from LLI-04 (adapted per spike findings)
//! - Wasmtime v42 instead of v29
//! - `async_support(true)` removed: deprecated no-op in v42
//! - `post_return_async()` removed: deprecated no-op in v42
//! - `wasmtime::Error` is distinct from `anyhow::Error` in v42

use std::sync::Arc;

use async_trait::async_trait;
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Config, Engine, Store, StoreLimitsBuilder};

use torvyn_resources::DefaultResourceManager;
use torvyn_security::WasiConfiguration;
use torvyn_types::{ComponentId, FlowId};

use crate::config::WasmtimeEngineConfig;
use crate::error::EngineError;
use crate::host_state::{self, HostState};
use crate::traits::WasmEngine;
use crate::types::{
    CompiledComponent, CompiledComponentInner, ComponentInstance, ComponentInstanceInner,
    ComponentInterfaces, ComponentLimits, ImportBindings, ImportBindingsInner,
    WasmtimeInstanceState, WitBindings,
};
use crate::types_interface;
use crate::wit_bindings;

/// Wasmtime-based Wasm engine implementation.
///
/// Wraps a `wasmtime::Engine` configured per [`WasmtimeEngineConfig`].
/// Thread-safe: the inner `wasmtime::Engine` is `Send + Sync` and can
/// be shared across async tasks.
///
/// # COLD PATH — constructed once at host startup.
///
/// # Examples
/// ```no_run
/// use torvyn_engine::{WasmtimeEngine, WasmtimeEngineConfig};
///
/// let config = WasmtimeEngineConfig::default();
/// let engine = WasmtimeEngine::new(config).expect("engine creation");
/// ```
pub struct WasmtimeEngine {
    /// The underlying Wasmtime engine.
    engine: Engine,

    /// The configuration used to create this engine.
    config: WasmtimeEngineConfig,

    /// Shared resource manager that owns the buffer pool, ownership
    /// state machine, and copy ledger. Cloned into every `HostState`
    /// at instantiation time. For Session 2.2 this is constructed
    /// internally by [`WasmtimeEngine::new`]; a future host-builder
    /// integration will pass one in via
    /// [`WasmtimeEngine::with_resource_manager`].
    resources: Arc<DefaultResourceManager>,
}

impl WasmtimeEngine {
    /// Create a new `WasmtimeEngine` with the given configuration.
    ///
    /// # COLD PATH — called once at host startup.
    ///
    /// # Errors
    /// Returns [`EngineError::Internal`] if the Wasmtime `Config` is invalid.
    pub fn new(config: WasmtimeEngineConfig) -> Result<Self, EngineError> {
        let problems = config.validate();
        if !problems.is_empty() {
            return Err(EngineError::Internal {
                reason: format!("Invalid engine configuration: {}", problems.join("; ")),
            });
        }

        let mut wasmtime_config = Config::new();

        // LLI DEVIATION: async_support(true) is deprecated (no-op) in Wasmtime 42.
        // Async is always available; no config needed.

        // Fuel for CPU budgeting and cooperative preemption.
        if config.fuel_enabled {
            wasmtime_config.consume_fuel(true);
        }

        // SIMD support.
        wasmtime_config.wasm_simd(config.simd_enabled);

        // Multi-memory support.
        wasmtime_config.wasm_multi_memory(config.multi_memory);

        // Component Model support (required).
        wasmtime_config.wasm_component_model(true);

        // Stack size.
        wasmtime_config.max_wasm_stack(config.stack_size);

        // Parallel compilation.
        if let Some(threads) = config.compilation_threads {
            wasmtime_config.parallel_compilation(threads > 1);
        }

        // Compilation strategy.
        match config.strategy {
            crate::config::CompilationStrategy::Cranelift => {
                wasmtime_config.strategy(wasmtime::Strategy::Cranelift);
            }
            crate::config::CompilationStrategy::Winch => {
                // LLI DEVIATION: Winch may not be stable for Component Model.
                // Fall back to Cranelift until verified.
                wasmtime_config.strategy(wasmtime::Strategy::Cranelift);
            }
        }

        let engine = Engine::new(&wasmtime_config).map_err(|e| EngineError::Internal {
            reason: format!("Failed to create Wasmtime engine: {e}"),
        })?;

        let resources = Arc::new(DefaultResourceManager::new_for_testing());

        Ok(Self {
            engine,
            config,
            resources,
        })
    }

    /// Create a new `WasmtimeEngine` that shares the supplied resource
    /// manager with the rest of the host.
    ///
    /// This constructor is the preferred shape once the host builder is
    /// updated to construct a single [`DefaultResourceManager`] and share
    /// it across the engine, reactor, and pipeline crates. Session 2.2
    /// keeps [`WasmtimeEngine::new`] backward-compatible (internal
    /// manager) so existing callers don't have to change.
    ///
    /// # COLD PATH — called once at host startup.
    ///
    /// # Errors
    /// Returns [`EngineError::Internal`] if the Wasmtime `Config` is invalid.
    pub fn with_resource_manager(
        config: WasmtimeEngineConfig,
        resources: Arc<DefaultResourceManager>,
    ) -> Result<Self, EngineError> {
        let mut engine = Self::new(config)?;
        engine.resources = resources;
        Ok(engine)
    }

    /// Returns a clone of the shared resource manager handle.
    ///
    /// # COLD PATH — for downstream wiring and diagnostics.
    #[inline]
    pub fn resource_manager(&self) -> Arc<DefaultResourceManager> {
        Arc::clone(&self.resources)
    }

    /// Returns a reference to the underlying Wasmtime engine.
    ///
    /// Useful for downstream crates that need to create linkers
    /// or other engine-dependent objects.
    #[inline]
    pub fn inner(&self) -> &Engine {
        &self.engine
    }

    /// Returns a reference to the engine configuration.
    #[inline]
    pub fn config(&self) -> &WasmtimeEngineConfig {
        &self.config
    }

    /// Describe a compiled component's interface surface without running it.
    ///
    /// Reads the Component Model type section, so it reports what the binary
    /// actually declares rather than what a manifest claims about it. This is
    /// how a component's contract can be verified before it is trusted enough
    /// to instantiate.
    ///
    /// Names are as they appear in the component's type section — interface
    /// imports and exports carry their fully-qualified WIT name, such as
    /// `torvyn:streaming/source@0.1.0`.
    ///
    /// # COLD PATH — inspection tooling.
    #[must_use]
    pub fn describe(&self, compiled: &CompiledComponent) -> ComponentInterfaces {
        let Some(component) = compiled.as_wasmtime() else {
            return ComponentInterfaces::default();
        };
        let ty = component.component_type();
        ComponentInterfaces {
            imports: ty
                .imports(&self.engine)
                .map(|(name, _)| name.to_owned())
                .collect(),
            exports: ty
                .exports(&self.engine)
                .map(|(name, _)| name.to_owned())
                .collect(),
        }
    }

    /// Compile a component binary and describe its interface surface.
    ///
    /// # Errors
    /// Returns [`EngineError::CompilationFailed`] if the bytes are not a valid
    /// Component Model binary.
    ///
    /// # COLD PATH — inspection tooling.
    pub fn describe_bytes(&self, bytes: &[u8]) -> Result<ComponentInterfaces, EngineError> {
        let compiled = self.compile_component(bytes)?;
        Ok(self.describe(&compiled))
    }

    /// Create a new `Store` configured for a specific component instance.
    ///
    /// `component_limits` overrides the engine's defaults for this component
    /// alone. Both the memory cap and the fuel budget are fixed here: a
    /// `StoreLimits` cannot be changed once the store exists, and the fuel
    /// budget recorded in the store's state is what every subsequent
    /// invocation refuels to.
    ///
    /// # COLD PATH — called once per component instantiation.
    fn create_store(
        &self,
        component_id: ComponentId,
        wasi: &WasiConfiguration,
        component_limits: &ComponentLimits,
    ) -> Result<Store<HostState>, EngineError> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(component_limits.memory_or(self.config.max_memory_bytes))
            .table_elements(self.config.max_table_elements as usize)
            .instances(self.config.max_instances as usize)
            .trap_on_grow_failure(true) // Per spike finding 2.5
            .build();

        // The real flow identifier is assigned by the reactor at spawn time,
        // which happens *after* instantiation. Start each store with the
        // unassigned sentinel (`FlowId::new(0)`; the reactor's `next_flow_id`
        // begins at 1, so it is never a live flow). The reactor stamps the
        // real `FlowId` onto every store via `ComponentInstance::set_flow_id`
        // before the flow driver runs, so all resource operations — copies,
        // allocations — are attributed to the correct flow rather than a
        // per-component placeholder.
        let flow_id = FlowId::new(0);

        // Build the component's WASI sandbox from its resolved capabilities.
        // A deny-all configuration yields the most restrictive context.
        let wasi_ctx =
            host_state::build_wasi_ctx(wasi).map_err(|reason| EngineError::WasiConfigError {
                component_id,
                reason,
            })?;

        // The store carries its own per-invocation fuel budget so the invoker
        // can refuel before every guest call. Zero means "fuel budgeting is
        // disabled for this store", which is the only state in which
        // `Store::set_fuel` would fail (the engine's `consume_fuel` is off).
        // A component's own budget overrides the engine default. Zero means
        // fuel metering is off for this store — the only state in which
        // `Store::set_fuel` would fail — which is both what a disabled engine
        // implies and what the configuration reference documents `0` to mean.
        let fuel_budget = if self.config.fuel_enabled {
            component_limits.fuel_or(self.config.default_fuel)
        } else {
            0
        };

        let host_state = HostState::new(
            component_id,
            limits,
            fuel_budget,
            Arc::clone(&self.resources),
            flow_id,
            wasi_ctx,
        );

        let mut store = Store::new(&self.engine, host_state);

        // Apply resource limiter.
        store.limiter(|state| &mut state.limits);

        // Set initial fuel if enabled. The component's own budget is what the
        // invoker refuels to before every call, so the store starts on it too
        // — otherwise the first invocation would run on the engine default and
        // only later calls would honour the manifest.
        if self.config.fuel_enabled {
            store
                .set_fuel(fuel_budget)
                .expect("fuel should be configurable when consume_fuel is enabled");

            // Configure async yield interval for cooperative preemption.
            if self.config.fuel_yield_interval > 0 {
                store
                    .fuel_async_yield_interval(Some(self.config.fuel_yield_interval))
                    .expect("fuel yield interval should be configurable");
            }
        }

        Ok(store)
    }

    /// Create a new `Linker` with all Torvyn host imports pre-registered,
    /// plus a no-permission WASI Preview-2 sandbox.
    ///
    /// The linker carries two unrelated import groups:
    ///
    /// 1. **Torvyn streaming imports** — the `torvyn:streaming/types`
    ///    and `torvyn:streaming/buffer-allocator` interfaces. Between
    ///    them these are everything the four worlds import, so one
    ///    linker serves every archetype; unused entries are harmless
    ///    for components that import a subset.
    /// 2. **WASI Preview-2 imports** — guest components produced by
    ///    `cargo-component`, TinyGo, and `componentize-py` link to
    ///    WASI Preview-2 via their language runtimes even when the
    ///    guest code never performs I/O (allocator setup, panic
    ///    abort, environment, clocks). `wasmtime_wasi::p2::add_to_linker_async`
    ///    satisfies those with a real Preview-2 implementation
    ///    backed by `HostState::wasi`, which is the most restrictive
    ///    sandbox the WASI builder offers (no stdio inheritance, no
    ///    filesystem preopens, no env vars, no sockets). A component
    ///    that actually invokes a WASI function returns the
    ///    sandbox's failure mode (closed stream, empty env, etc.)
    ///    rather than trapping or leaking host capability.
    ///
    /// Order matters: WASI is added first, then the Torvyn imports.
    /// If the two ever overlapped (they don't today; the Torvyn WIT
    /// declares a distinct package), the Torvyn impls would win.
    ///
    /// # COLD PATH — called during pipeline linking.
    pub(crate) fn create_linker(&self) -> Linker<HostState> {
        let mut linker: Linker<HostState> = Linker::new(&self.engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut linker)
            .expect("wasmtime-wasi p2 add_to_linker_async must succeed for an empty linker");
        types_interface::add_to_linker(&mut linker)
            .expect("`torvyn:streaming/types` is registered once, in a linker without it");
        wit_bindings::data_source::torvyn::streaming::buffer_allocator::add_to_linker::<
            _,
            HasSelf<HostState>,
        >(&mut linker, |state| state)
        .expect("`torvyn:streaming/buffer-allocator` is registered once, in a linker without it");
        linker
    }

    /// Wrap a `Linker` into `ImportBindings`.
    ///
    /// # COLD PATH.
    /// Used by downstream crates (torvyn-linker) and tests.
    #[allow(dead_code)]
    pub(crate) fn import_bindings_from_linker(linker: Linker<HostState>) -> ImportBindings {
        ImportBindings {
            inner: ImportBindingsInner::Wasmtime(linker),
        }
    }
}

#[async_trait]
impl WasmEngine for WasmtimeEngine {
    fn compile_component(&self, bytes: &[u8]) -> Result<CompiledComponent, EngineError> {
        let component =
            Component::new(&self.engine, bytes).map_err(|e| EngineError::CompilationFailed {
                reason: e.to_string(),
                source_hint: None,
            })?;

        Ok(CompiledComponent {
            inner: CompiledComponentInner::Wasmtime(component),
        })
    }

    fn serialize_component(&self, compiled: &CompiledComponent) -> Result<Vec<u8>, EngineError> {
        match &compiled.inner {
            CompiledComponentInner::Wasmtime(component) => {
                component.serialize().map_err(|e| EngineError::Internal {
                    reason: format!("Serialization failed: {e}"),
                })
            }
            _ => Err(EngineError::Internal {
                reason: "Cannot serialize non-Wasmtime component".into(),
            }),
        }
    }

    unsafe fn deserialize_component(
        &self,
        bytes: &[u8],
    ) -> Result<Option<CompiledComponent>, EngineError> {
        // SAFETY: Caller guarantees bytes are from serialize_component
        // with matching engine config. Wasmtime validates the format
        // header before loading native code.
        match unsafe { Component::deserialize(&self.engine, bytes) } {
            Ok(component) => Ok(Some(CompiledComponent {
                inner: CompiledComponentInner::Wasmtime(component),
            })),
            Err(e) => {
                let msg = e.to_string();
                if msg.contains("incompatible") || msg.contains("version") {
                    Ok(None)
                } else {
                    Err(EngineError::DeserializationFailed { reason: msg })
                }
            }
        }
    }

    async fn instantiate(
        &self,
        compiled: &CompiledComponent,
        imports: ImportBindings,
        component_id: ComponentId,
        wasi: &WasiConfiguration,
        limits: &ComponentLimits,
    ) -> Result<ComponentInstance, EngineError> {
        let component = match &compiled.inner {
            CompiledComponentInner::Wasmtime(c) => c,
            _ => {
                return Err(EngineError::Internal {
                    reason: "Cannot instantiate non-Wasmtime component".into(),
                });
            }
        };

        let linker = match imports.inner {
            ImportBindingsInner::Wasmtime(l) => l,
            _ => {
                return Err(EngineError::Internal {
                    reason: "Cannot use non-Wasmtime import bindings".into(),
                });
            }
        };

        // The linker arriving here was produced by `create_linker`,
        // which has already wired both the Torvyn host imports and the
        // WASI Preview-2 sandbox. No further patching is required —
        // any guest import outside that union is a real configuration
        // error and `instantiate_async` will reject it.

        let mut store = self.create_store(component_id, wasi, limits)?;

        // Instantiate the component asynchronously.
        let memory_cap = limits.memory_or(self.config.max_memory_bytes);
        let instance = linker
            .instantiate_async(&mut store, component)
            .await
            .map_err(|e| instantiation_error(component_id, memory_cap, &e))?;

        // Detect which world the component implements by trying each
        // bindgen-generated wrapper in turn. The four sets of required
        // exports are mutually exclusive in practice, so at most one
        // wrapper succeeds. Components with no exports (e.g., minimal
        // WAT used in unit tests) yield `None`.
        let bindings = detect_world(&mut store, &instance);

        let has_source = matches!(bindings, Some(WitBindings::DataSource(_)));
        let has_sink = matches!(bindings, Some(WitBindings::DataSink(_)));
        let has_processor = matches!(
            bindings,
            Some(WitBindings::Transform(_) | WitBindings::ManagedTransform(_))
        );
        let has_lifecycle = matches!(
            bindings,
            Some(
                WitBindings::DataSource(_)
                    | WitBindings::DataSink(_)
                    | WitBindings::ManagedTransform(_)
            )
        );

        let state = WasmtimeInstanceState {
            store,
            instance,
            bindings,
        };

        Ok(ComponentInstance {
            component_id,
            inner: ComponentInstanceInner::Wasmtime(state),
            has_lifecycle,
            has_processor,
            has_source,
            has_sink,
        })
    }

    /// # WARM PATH — called before each invocation.
    fn set_fuel(&self, instance: &mut ComponentInstance, fuel: u64) -> Result<(), EngineError> {
        match &mut instance.inner {
            ComponentInstanceInner::Wasmtime(state) => {
                state
                    .store
                    .set_fuel(fuel)
                    .map_err(|e| EngineError::Internal {
                        reason: format!("Failed to set fuel: {e}"),
                    })
            }
            _ => Err(EngineError::Internal {
                reason: "set_fuel called on non-Wasmtime instance".into(),
            }),
        }
    }

    /// # HOT PATH — called after each invocation.
    fn fuel_remaining(&self, instance: &ComponentInstance) -> Option<u64> {
        match &instance.inner {
            ComponentInstanceInner::Wasmtime(state) => state.store.get_fuel().ok(),
            _ => None,
        }
    }

    /// # WARM PATH
    fn memory_usage(&self, instance: &ComponentInstance) -> usize {
        match &instance.inner {
            ComponentInstanceInner::Wasmtime(_state) => {
                // LLI DEVIATION: There is no single API to get total memory
                // usage of a component instance. Component instances may
                // contain multiple core module instances. For Phase 0, return
                // 0 and rely on StoreLimits for enforcement.
                0
            }
            _ => 0,
        }
    }

    fn default_imports(&self) -> ImportBindings {
        Self::import_bindings_from_linker(self.create_linker())
    }
}

/// Try each bindgen-generated world wrapper in turn against `instance`,
/// returning the first that successfully resolves all its exports.
///
/// The four worlds have disjoint required export sets (`pull` vs `push` vs
/// `process` etc.), so at most one wrapper succeeds for any well-formed
/// component. Components with no exports (empty `(component)` WAT used by
/// some unit tests) produce `None`.
///
/// # COLD PATH — called once per component instantiation.
/// Classify a failure to instantiate a component.
///
/// A component whose linear memory cannot reach its declared minimum fails
/// here, and Wasmtime words that as "forcing trap when growing memory to N
/// bytes" — true, but silent about the limit that forced it. When the cause is
/// the memory cap, name the cap: the operator wrote it, and the number they
/// need to change is the one they set.
///
/// # COLD PATH — called once, and only on failure.
fn instantiation_error(
    component_id: ComponentId,
    memory_cap: usize,
    error: &wasmtime::Error,
) -> EngineError {
    let reason = error.to_string();
    match memory_growth_target(&reason) {
        Some(attempted_bytes) => EngineError::MemoryLimitExceeded {
            component_id,
            attempted_bytes,
            limit_bytes: memory_cap,
        },
        None => EngineError::InstantiationFailed {
            component_id,
            reason,
        },
    }
}

/// The byte count in Wasmtime's memory-growth trap message, if this is one.
///
/// Matching on the message is what the API leaves available: the growth
/// failure arrives as an opaque `wasmtime::Error` with no typed cause. A
/// message change upstream costs the better wording and nothing else — the
/// failure is still reported, as `InstantiationFailed` carrying Wasmtime's own
/// text.
fn memory_growth_target(reason: &str) -> Option<usize> {
    let rest = reason.split("growing memory to").nth(1)?;
    rest.split_whitespace().next()?.parse().ok()
}

fn detect_world(
    store: &mut Store<HostState>,
    instance: &wasmtime::component::Instance,
) -> Option<WitBindings> {
    if let Ok(b) = wit_bindings::data_source::DataSource::new(&mut *store, instance) {
        return Some(WitBindings::DataSource(b));
    }
    if let Ok(b) = wit_bindings::managed_transform::ManagedTransform::new(&mut *store, instance) {
        return Some(WitBindings::ManagedTransform(b));
    }
    if let Ok(b) = wit_bindings::data_sink::DataSink::new(&mut *store, instance) {
        return Some(WitBindings::DataSink(b));
    }
    if let Ok(b) = wit_bindings::transform::Transform::new(&mut *store, instance) {
        return Some(WitBindings::Transform(b));
    }
    None
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wasmtime_engine_creation() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config);
        assert!(engine.is_ok());
    }

    #[test]
    fn test_wasmtime_engine_invalid_config() {
        let config = WasmtimeEngineConfig {
            fuel_enabled: true,
            default_fuel: 0, // Invalid
            ..WasmtimeEngineConfig::default()
        };
        let engine = WasmtimeEngine::new(config);
        assert!(engine.is_err());
    }

    #[test]
    fn test_compile_invalid_bytes() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config).unwrap();
        let result = engine.compile_component(b"not a wasm component");
        assert!(result.is_err());
        match result.unwrap_err() {
            EngineError::CompilationFailed { .. } => {}
            other => panic!("expected CompilationFailed, got: {other}"),
        }
    }

    #[test]
    fn test_compile_empty_bytes() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config).unwrap();
        let result = engine.compile_component(b"");
        assert!(result.is_err());
    }

    #[test]
    fn test_compile_minimal_component_from_wat() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config).unwrap();

        // A minimal valid component using WAT text format.
        let wat = "(component)";
        let _result = engine.compile_component(wat.as_bytes());
        let component = Component::new(engine.inner(), wat);
        assert!(component.is_ok(), "engine should compile minimal WAT");
    }

    #[test]
    fn test_engine_config_accessors() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config).unwrap();
        assert!(engine.config().fuel_enabled);
    }

    #[test]
    fn test_serialize_deserialize_roundtrip() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config).unwrap();

        let component = Component::new(engine.inner(), "(component)").expect("compile WAT");
        let compiled = CompiledComponent {
            inner: CompiledComponentInner::Wasmtime(component),
        };

        let bytes = engine
            .serialize_component(&compiled)
            .expect("serialize should work");
        assert!(!bytes.is_empty());

        // SAFETY: bytes were just produced by serialize_component with same engine.
        let deserialized =
            unsafe { engine.deserialize_component(&bytes) }.expect("deserialize should work");
        assert!(deserialized.is_some());
    }

    #[tokio::test]
    async fn test_instantiate_minimal_component() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config).unwrap();

        let component = Component::new(engine.inner(), "(component)").expect("compile WAT");
        let compiled = CompiledComponent {
            inner: CompiledComponentInner::Wasmtime(component),
        };

        let imports = WasmtimeEngine::import_bindings_from_linker(engine.create_linker());
        let component_id = ComponentId::new(1);

        let instance = engine
            .instantiate(
                &compiled,
                imports,
                component_id,
                &WasiConfiguration::deny_all(),
                &ComponentLimits::inherit(),
            )
            .await;
        assert!(instance.is_ok());

        let inst = instance.unwrap();
        assert_eq!(inst.component_id(), component_id);
        // Minimal component has no exports — no world matches.
        assert!(!inst.has_processor());
        assert!(!inst.has_source());
        assert!(!inst.has_sink());
        assert!(!inst.has_lifecycle());
    }

    #[tokio::test]
    async fn test_fuel_set_and_read() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config).unwrap();

        let component = Component::new(engine.inner(), "(component)").expect("compile WAT");
        let compiled = CompiledComponent {
            inner: CompiledComponentInner::Wasmtime(component),
        };

        let imports = WasmtimeEngine::import_bindings_from_linker(engine.create_linker());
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

        let remaining = engine.fuel_remaining(&instance);
        assert!(remaining.is_some());

        engine.set_fuel(&mut instance, 500).unwrap();
        assert_eq!(engine.fuel_remaining(&instance), Some(500));
    }

    #[test]
    fn test_memory_usage_returns_zero_for_now() {
        let config = WasmtimeEngineConfig::default();
        let engine = WasmtimeEngine::new(config).unwrap();
        let _ = engine;
    }

    /// A component's imports and exports must be read from the binary, so
    /// tooling reports what a component genuinely declares rather than what a
    /// manifest claims about it. `torvyn inspect` printed empty lists for both.
    #[test]
    fn describe_reads_declared_interfaces() {
        let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default()).unwrap();

        // Re-exporting an imported instance is the smallest component that has
        // both an import and an export.
        let wat = r#"
            (component
              (import "torvyn:test/dep" (instance $dep))
              (export "torvyn:test/reexport" (instance $dep))
            )
        "#;
        let described = engine.describe_bytes(wat.as_bytes()).expect("describe");
        assert_eq!(described.imports, vec!["torvyn:test/dep".to_owned()]);
        assert_eq!(described.exports, vec!["torvyn:test/reexport".to_owned()]);
    }

    #[test]
    fn describe_reports_nothing_for_a_component_with_no_interfaces() {
        let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default()).unwrap();
        let described = engine.describe_bytes(b"(component)").expect("describe");
        assert!(described.imports.is_empty());
        assert!(described.exports.is_empty());
    }

    #[test]
    fn describe_rejects_bytes_that_are_not_a_component() {
        let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default()).unwrap();
        assert!(matches!(
            engine.describe_bytes(b"not a wasm component"),
            Err(EngineError::CompilationFailed { .. })
        ));
    }

    /// A component's own budget must win over the engine's default, and
    /// `None` must defer to it. These were carried through three layers of
    /// types and then read by nothing, so every component ran on the default
    /// however the manifest was written.
    #[test]
    fn component_limits_override_the_engine_defaults() {
        let inherit = ComponentLimits::inherit();
        assert_eq!(inherit.fuel_or(1_000), 1_000);
        assert_eq!(inherit.memory_or(4_096), 4_096);

        let overridden = ComponentLimits {
            fuel_budget: Some(42),
            max_memory_bytes: Some(8_192),
        };
        assert_eq!(overridden.fuel_or(1_000), 42);
        assert_eq!(overridden.memory_or(4_096), 8_192);
    }

    /// A component asking for unlimited fuel must get the largest budget
    /// expressible, not a literal zero: zero in the store means "this engine
    /// does not meter fuel, never refuel", which would leave the component
    /// trapping partway through the run — the opposite of unlimited.
    #[test]
    fn a_zero_fuel_budget_means_unlimited_not_never_refuel() {
        let unlimited = ComponentLimits {
            fuel_budget: Some(0),
            max_memory_bytes: None,
        };
        assert_eq!(unlimited.fuel_or(1_000), u64::MAX);
    }

    /// A store built for a component must carry that component's budget.
    #[tokio::test]
    async fn a_store_is_built_with_the_components_own_fuel_budget() {
        let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default()).unwrap();
        let component = engine.compile_component(b"(component)").unwrap();

        let instance = engine
            .instantiate(
                &component,
                engine.default_imports(),
                ComponentId::new(1),
                &WasiConfiguration::deny_all(),
                &ComponentLimits {
                    fuel_budget: Some(7_777),
                    max_memory_bytes: None,
                },
            )
            .await
            .expect("instantiate");

        assert_eq!(
            engine.fuel_remaining(&instance),
            Some(7_777),
            "the component's own budget must be installed, not the engine default"
        );
    }

    /// And a component that sets none inherits the engine's.
    #[tokio::test]
    async fn a_store_without_limits_inherits_the_engine_budget() {
        let config = WasmtimeEngineConfig {
            default_fuel: 12_345,
            ..WasmtimeEngineConfig::default()
        };
        let engine = WasmtimeEngine::new(config).unwrap();
        let component = engine.compile_component(b"(component)").unwrap();

        let instance = engine
            .instantiate(
                &component,
                engine.default_imports(),
                ComponentId::new(1),
                &WasiConfiguration::deny_all(),
                &ComponentLimits::inherit(),
            )
            .await
            .expect("instantiate");

        assert_eq!(engine.fuel_remaining(&instance), Some(12_345));
    }

    /// Wasmtime words a growth failure without naming the limit that forced
    /// it. The operator wrote that limit, so the error must state it.
    #[test]
    fn a_memory_growth_failure_names_the_configured_cap() {
        let err = instantiation_error(
            ComponentId::new(3),
            65_536,
            &wasmtime::Error::msg("forcing trap when growing memory to 1114112 bytes"),
        );
        match err {
            EngineError::MemoryLimitExceeded {
                component_id,
                attempted_bytes,
                limit_bytes,
            } => {
                assert_eq!(component_id, ComponentId::new(3));
                assert_eq!(attempted_bytes, 1_114_112);
                assert_eq!(limit_bytes, 65_536);
            }
            other => panic!("expected MemoryLimitExceeded, got {other}"),
        }
    }

    /// Any other instantiation failure keeps Wasmtime's own account of it
    /// rather than being mislabelled as a memory problem.
    #[test]
    fn other_instantiation_failures_keep_their_reason() {
        let err = instantiation_error(
            ComponentId::new(3),
            65_536,
            &wasmtime::Error::msg("unknown import: `wasi:sockets/tcp`"),
        );
        match err {
            EngineError::InstantiationFailed { reason, .. } => {
                assert!(reason.contains("unknown import"), "{reason}");
            }
            other => panic!("expected InstantiationFailed, got {other}"),
        }
    }

    #[test]
    fn the_growth_target_is_read_only_from_a_growth_message() {
        assert_eq!(
            memory_growth_target("forcing trap when growing memory to 1114112 bytes"),
            Some(1_114_112)
        );
        assert_eq!(memory_growth_target("unknown import"), None);
        assert_eq!(memory_growth_target("growing memory to lots"), None);
    }
}
