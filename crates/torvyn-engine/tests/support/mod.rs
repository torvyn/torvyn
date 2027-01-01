//! Real components for the engine's tests, without a component toolchain.
//!
//! A guest here is a core module in WebAssembly text. [`component`] encodes it
//! into a component against the WIT in `torvyn-contracts`, which is what
//! `cargo component` does with the module `rustc` gives it. The host cannot
//! tell the two apart, and these can be made to do things that bindings would
//! not let a guest written in Rust do.

// Every test binary compiles this module, and none uses all of it.
#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use torvyn_engine::{
    ComponentInstance, ComponentInvoker, ComponentLimits, ProcessResult, StreamElement,
    WasiConfiguration, WasmEngine, WasmtimeEngine, WasmtimeEngineConfig, WasmtimeInvoker,
};
use torvyn_resources::{
    DefaultResourceManager, OwnerId, PoolTier, ResourceManagerConfig, TierConfig,
};
use torvyn_types::{
    BufferHandle, ComponentId, ElementMeta, FlowId, NoopEventSink, ProcessError, ResourceId,
};
use wit_component::{ComponentEncoder, StringEncoding};
use wit_parser::{PackageId, Resolve};

/// The `torvyn:streaming` package, parsed from the WIT the engine is built with.
pub fn streaming_wit() -> (Resolve, PackageId) {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../torvyn-contracts/wit/torvyn-streaming");
    let mut resolve = Resolve::default();
    let (package, _) = resolve.push_dir(&path).expect("parse torvyn:streaming");
    (resolve, package)
}

/// Encode a core module as a component implementing one of the package's worlds.
pub fn encode(mut module: Vec<u8>, world: &str) -> Vec<u8> {
    let (resolve, package) = streaming_wit();
    let world = resolve
        .select_world(&[package], Some(world))
        .expect("a world of torvyn:streaming");
    wit_component::embed_component_metadata(&mut module, &resolve, world, StringEncoding::UTF8)
        .expect("embed the world");
    ComponentEncoder::default()
        .validate(true)
        .module(&module)
        .expect("the module matches its world")
        .encode()
        .expect("encode the component")
}

/// As [`encode`], from WebAssembly text.
pub fn component(text: &str, world: &str) -> Vec<u8> {
    encode(wat::parse_str(text).expect("valid WebAssembly text"), world)
}

/// A processor that copies its input to its output in the way each element's
/// `sequence` asks for. See [`Op`].
const ECHO: &str = r#"
(module
  (import "torvyn:streaming/types@0.1.0" "[method]buffer.size"
    (func $size (param i32) (result i64)))
  (import "torvyn:streaming/types@0.1.0" "[method]buffer.read"
    (func $read (param i32 i64 i64 i32)))
  (import "torvyn:streaming/types@0.1.0" "[method]buffer.read-all"
    (func $read_all (param i32 i32)))
  (import "torvyn:streaming/types@0.1.0" "[resource-drop]buffer"
    (func $drop_buffer (param i32)))
  (import "torvyn:streaming/types@0.1.0" "[method]mutable-buffer.write"
    (func $write (param i32 i64 i32 i32 i32)))
  (import "torvyn:streaming/types@0.1.0" "[method]mutable-buffer.append"
    (func $append (param i32 i32 i32 i32)))
  (import "torvyn:streaming/types@0.1.0" "[method]mutable-buffer.freeze"
    (func $freeze (param i32) (result i32)))
  (import "torvyn:streaming/types@0.1.0" "[resource-drop]mutable-buffer"
    (func $drop_mutable (param i32)))
  (import "torvyn:streaming/types@0.1.0" "[resource-drop]flow-context"
    (func $drop_context (param i32)))
  (import "torvyn:streaming/buffer-allocator@0.1.0" "allocate"
    (func $allocate (param i64 i32)))

  ;;   0..48  what `process` returns
  ;;  64..72  the list a read returned: pointer, length
  ;;  80..96  the result of an `allocate`, a `write` or an `append`
  ;; 128..    the names of the `buffer-error` cases, 32 bytes apart
  ;; 1024..   what `cabi_realloc` hands out
  (memory (export "memory") 1)
  (data (i32.const 128) "capacity-exceeded")
  (data (i32.const 160) "out-of-bounds")
  (data (i32.const 192) "allocation-failed")
  (global $next (mut i32) (i32.const 1024))

  ;; What `cabi_realloc` does before allocating: 0 nothing, 1 call an import,
  ;; 2 run for long enough to be preempted many times.
  (global $unrest (mut i32) (i32.const 0))
  (global $input (mut i32) (i32.const 0))

  (func (export "cabi_realloc")
    (param $old i32) (param $old_size i32) (param $align i32) (param $size i32)
    (result i32)
    (local $at i32) (local $end i32) (local $spins i32)
    (if (i32.eq (global.get $unrest) (i32.const 1))
      (then (drop (call $size (global.get $input)))))
    (if (i32.eq (global.get $unrest) (i32.const 2))
      (then
        (local.set $spins (i32.const 50000))
        (loop $spin
          (local.set $spins (i32.sub (local.get $spins) (i32.const 1)))
          (br_if $spin (local.get $spins)))))
    (local.set $at
      (i32.and
        (i32.add (global.get $next) (i32.sub (local.get $align) (i32.const 1)))
        (i32.sub (i32.const 0) (local.get $align))))
    (local.set $end (i32.add (local.get $at) (local.get $size)))
    (block $fits
      (loop $grow
        (br_if $fits
          (i32.le_u (local.get $end) (i32.mul (memory.size) (i32.const 65536))))
        (if (i32.eq (memory.grow (i32.const 1)) (i32.const -1)) (then (unreachable)))
        (br $grow)))
    (global.set $next (local.get $end))
    (local.get $at))

  ;; Allocate a buffer, or trap: nothing here asks for one that is too large.
  (func $new_buffer (param $capacity i64) (result i32)
    (call $allocate (local.get $capacity) (i32.const 80))
    (if (i32.load8_u (i32.const 80)) (then (unreachable)))
    (i32.load (i32.const 84)))

  (func (export "torvyn:streaming/processor@0.1.0#process")
    (param $op i64) (param $arg i64) (param $type i32) (param $type_len i32)
    (param $in i32) (param $context i32)
    (result i32)
    (local $ptr i32) (local $len i32) (local $half i32) (local $out i32)
    (local $frozen i32) (local $offset i64) (local $capacity i64)

    (global.set $input (local.get $in))
    (local.set $offset (i64.shr_u (local.get $arg) (i64.const 32)))

    ;; Read.
    (if (i64.eq (local.get $op) (i64.const 4)) (then (global.set $unrest (i32.const 1))))
    (if (i64.eq (local.get $op) (i64.const 5)) (then (global.set $unrest (i32.const 2))))
    (if (i64.eq (local.get $op) (i64.const 1))
      (then
        (call $read (local.get $in) (local.get $offset)
          (i64.and (local.get $arg) (i64.const 0xffffffff)) (i32.const 64)))
      (else (call $read_all (local.get $in) (i32.const 64))))
    (global.set $unrest (i32.const 0))
    (local.set $ptr (i32.load (i32.const 64)))
    (local.set $len (i32.load (i32.const 68)))

    (if (i64.eq (local.get $op) (i64.const 7)) (then (unreachable)))

    ;; Take the bytes through a buffer of the guest's own, and let go of it
    ;; before using them.
    (if (i64.eq (local.get $op) (i64.const 9))
      (then
        (local.set $out (call $new_buffer (i64.extend_i32_u (local.get $len))))
        (call $write (local.get $out) (i64.const 0)
          (local.get $ptr) (local.get $len) (i32.const 80))
        (if (i32.load8_u (i32.const 80)) (then (unreachable)))
        (local.set $frozen (call $freeze (local.get $out)))
        (call $drop_mutable (local.get $out))
        (call $read_all (local.get $frozen) (i32.const 64))
        (call $drop_buffer (local.get $frozen))
        (local.set $ptr (i32.load (i32.const 64)))
        (local.set $len (i32.load (i32.const 68)))))

    ;; Filter it out.
    (if (i64.eq (local.get $op) (i64.const 6))
      (then
        (call $drop_buffer (local.get $in))
        (call $drop_context (local.get $context))
        (i32.store8 (i32.const 0) (i32.const 0))
        (i32.store8 (i32.const 8) (i32.const 1))
        (return (i32.const 0))))

    ;; Write, to a buffer with room for it unless the point is that it has not.
    (local.set $capacity (i64.extend_i32_u (local.get $len)))
    (if (i64.eq (local.get $op) (i64.const 3))
      (then (local.set $capacity (i64.mul (local.get $capacity) (i64.const 2)))))
    (if (i64.eq (local.get $op) (i64.const 8))
      (then (local.set $capacity (i64.add (local.get $capacity) (local.get $offset)))))
    (if (i64.eq (local.get $op) (i64.const 10))
      (then (local.set $capacity (i64.const 1))))
    (local.set $out (call $new_buffer (local.get $capacity)))

    (if (i64.eq (local.get $op) (i64.const 2))
      (then
        (local.set $half (i32.shr_u (local.get $len) (i32.const 1)))
        (call $append (local.get $out) (local.get $ptr) (local.get $half) (i32.const 80))
        (if (i32.load8_u (i32.const 80)) (then (unreachable)))
        (call $append (local.get $out)
          (i32.add (local.get $ptr) (local.get $half))
          (i32.sub (local.get $len) (local.get $half))
          (i32.const 80)))
      (else
        (if (i64.ge_u (local.get $op) (i64.const 8))
          (then
            (if (i64.eq (local.get $op) (i64.const 9)) (then (local.set $offset (i64.const 0)))))
          (else (local.set $offset (i64.const 0))))
        (call $write (local.get $out) (local.get $offset)
          (local.get $ptr) (local.get $len) (i32.const 80))))

    (if (i64.eq (local.get $op) (i64.const 3))
      (then
        (if (i32.load8_u (i32.const 80)) (then (unreachable)))
        (call $read_all (local.get $in) (i32.const 64))
        (call $append (local.get $out)
          (i32.load (i32.const 64)) (i32.load (i32.const 68)) (i32.const 80))))

    (call $drop_buffer (local.get $in))
    (call $drop_context (local.get $context))

    ;; Err(process-error::internal(<the buffer error's name>))
    (if (i32.load8_u (i32.const 80))
      (then
        (call $drop_mutable (local.get $out))
        (i32.store8 (i32.const 0) (i32.const 1))
        (i32.store8 (i32.const 8) (i32.const 2))
        (i32.store (i32.const 12)
          (i32.add (i32.const 128)
            (i32.mul (i32.load8_u (i32.const 84)) (i32.const 32))))
        (i32.store (i32.const 16)
          (select (i32.const 13) (i32.const 17)
            (i32.eq (i32.load8_u (i32.const 84)) (i32.const 1))))
        (return (i32.const 0))))

    ;; Ok(process-result::emit(<an output-element with the input's metadata>))
    (local.set $frozen (call $freeze (local.get $out)))
    (call $drop_mutable (local.get $out))
    (i32.store8 (i32.const 0) (i32.const 0))
    (i32.store8 (i32.const 8) (i32.const 0))
    (i64.store (i32.const 16) (local.get $op))
    (i64.store (i32.const 24) (local.get $arg))
    (i32.store (i32.const 32) (local.get $type))
    (i32.store (i32.const 36) (local.get $type_len))
    (i32.store (i32.const 40) (local.get $frozen))
    (i32.const 0))

  (func (export "cabi_post_torvyn:streaming/processor@0.1.0#process") (param i32)
    (global.set $next (i32.const 1024))))
"#;

/// What the [`Echo`] processor does with an element.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// `read-all`, then one `write`.
    ReadAll,
    /// `read` of this many bytes from this offset, then one `write`.
    Read {
        /// Where to start.
        offset: u32,
        /// How many bytes to ask for.
        len: u32,
    },
    /// `read-all`, then an `append` of each half.
    AppendHalves,
    /// `read-all` and `write`, then `read-all` and `append`.
    ReadAllTwice,
    /// `read-all`, during which the guest's allocator calls an import.
    CallOutFromRealloc,
    /// `read-all`, during which the guest's allocator runs for a long time.
    StallInRealloc,
    /// `read-all`, then drop the element.
    Filter,
    /// `read-all`, then trap.
    Trap,
    /// `read-all`, then `write` at this offset in an empty buffer.
    WriteAt(u32),
    /// `read-all`, and pass the bytes through a buffer that the guest drops
    /// before using what it read back from it.
    ThroughOwnBuffer,
    /// `read-all`, then `write` at this offset in a buffer of the smallest size.
    Overflow(u32),
}

impl Op {
    /// The element metadata that asks the guest for this.
    fn meta(self) -> ElementMeta {
        let (op, offset, len) = match self {
            Op::ReadAll => (0, 0, 0),
            Op::Read { offset, len } => (1, offset, len),
            Op::AppendHalves => (2, 0, 0),
            Op::ReadAllTwice => (3, 0, 0),
            Op::CallOutFromRealloc => (4, 0, 0),
            Op::StallInRealloc => (5, 0, 0),
            Op::Filter => (6, 0, 0),
            Op::Trap => (7, 0, 0),
            Op::WriteAt(offset) => (8, offset, 0),
            Op::ThroughOwnBuffer => (9, 0, 0),
            Op::Overflow(offset) => (10, offset, 0),
        };
        ElementMeta::new(
            op,
            u64::from(offset) << 32 | u64::from(len),
            "application/octet-stream".into(),
        )
    }
}

/// How many buffers each pool of [`resources`] has.
pub const POOL_SIZE: u32 = 4;

/// A resource manager with few buffers, so that a pool's count of free ones
/// says where a buffer's memory is.
pub fn resources() -> Arc<DefaultResourceManager> {
    let tier = |tier| TierConfig {
        tier,
        pool_size: POOL_SIZE,
        preallocate: tier != PoolTier::Huge,
    };
    let config = ResourceManagerConfig {
        pool_configs: PoolTier::ALL.map(tier),
        ..ResourceManagerConfig::default()
    };
    Arc::new(DefaultResourceManager::new(config, Arc::new(NoopEventSink)))
}

/// Instantiate a component in an engine of its own.
pub async fn instantiate(
    bytes: &[u8],
    component: ComponentId,
    flow: FlowId,
    resources: &Arc<DefaultResourceManager>,
) -> ComponentInstance {
    let config = WasmtimeEngineConfig {
        // Often enough to suspend a call many times over, with fuel to spare.
        fuel_yield_interval: 1_000,
        default_fuel: 1_000_000_000,
        ..WasmtimeEngineConfig::default()
    };
    let engine = WasmtimeEngine::with_resource_manager(config, Arc::clone(resources))
        .expect("create the engine");
    let compiled = engine.compile_component(bytes).expect("compile");
    let mut instance = engine
        .instantiate(
            &compiled,
            engine.default_imports(),
            component,
            &WasiConfiguration::deny_all(),
            &ComponentLimits::inherit(),
        )
        .await
        .expect("instantiate");
    instance.set_flow_id(flow);
    instance
}

/// One processor stage running [`ECHO`], called the way the reactor calls it.
pub struct Echo {
    pub resources: Arc<DefaultResourceManager>,
    pub instance: ComponentInstance,
    pub invoker: WasmtimeInvoker,
}

impl Echo {
    pub const COMPONENT: ComponentId = ComponentId::new(5);
    pub const FLOW: FlowId = FlowId::new(9);

    pub async fn new() -> Self {
        let resources = resources();
        resources.register_flow(Self::FLOW);
        let bytes = component(ECHO, "transform");
        let instance = instantiate(&bytes, Self::COMPONENT, Self::FLOW, &resources).await;
        Self {
            resources,
            instance,
            invoker: WasmtimeInvoker::new(),
        }
    }

    /// An element for the stage, in a buffer the host owns.
    pub fn element(&self, op: Op, payload: &[u8]) -> StreamElement {
        let capacity = u32::try_from(payload.len()).expect("a payload of this size");
        let buffer = self
            .resources
            .allocate(OwnerId::Host, capacity, Self::FLOW)
            .expect("allocate the input");
        self.resources
            .write_payload(buffer, OwnerId::Host, 0, payload, Self::FLOW)
            .expect("fill the input");
        StreamElement {
            meta: op.meta(),
            payload: buffer,
        }
    }

    /// Put one element through the stage. Returns the bytes it put out, or
    /// `None` if it dropped the element.
    pub async fn process(
        &mut self,
        op: Op,
        payload: &[u8],
    ) -> Result<Option<Vec<u8>>, ProcessError> {
        let element = self.element(op, payload);
        let result = self
            .invoker
            .invoke_process(&mut self.instance, Self::COMPONENT, element)
            .await?;
        Ok(match result {
            ProcessResult::Output(output) => Some(self.take(output.payload)),
            ProcessResult::Filtered => None,
            other => panic!("a processor returned {other:?}"),
        })
    }

    /// Read a buffer the host owns, and release it. Counted nowhere: the
    /// flow's ledger is for what the stage did.
    pub fn take(&self, buffer: BufferHandle) -> Vec<u8> {
        let bytes = self.bytes(buffer);
        self.resources
            .release(buffer, OwnerId::Host)
            .expect("release the output");
        bytes
    }

    /// The payload of any live buffer, read without the flow's ledger.
    pub fn bytes(&self, buffer: BufferHandle) -> Vec<u8> {
        const TEST: FlowId = FlowId::new(u64::MAX);
        let len = self.resources.payload_len(buffer).expect("its length");
        self.resources
            .read_payload(buffer, OwnerId::Host, 0, len, TEST)
            .expect("its payload")
    }

    /// Buffers the component owns.
    pub fn held(&self) -> Vec<BufferHandle> {
        self.resources
            .resources_held_by(Self::COMPONENT)
            .into_iter()
            .map(|id: ResourceId| BufferHandle::new(id))
            .collect()
    }

    /// Copies and bytes the flow's ledger has recorded.
    pub fn ledger(&self) -> (u64, u64) {
        let stats = self.resources.flow_copy_stats(Self::FLOW);
        (stats.total_copy_ops, stats.total_payload_bytes)
    }
}

/// How many of a tier's buffers are free.
pub fn free(resources: &DefaultResourceManager, tier: PoolTier) -> u32 {
    resources.pool_metrics(tier).available
}

/// A payload in which neighbouring bytes differ and the pattern does not
/// repeat at any power of two, so bytes from the wrong place are noticed.
pub fn pattern(len: usize, seed: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 7 + i / 251 + seed) % 251).expect("below 251"))
        .collect()
}
