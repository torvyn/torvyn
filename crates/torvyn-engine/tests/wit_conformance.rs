//! The host provides what the WIT says it does.
//!
//! `torvyn:streaming/types` is registered by hand, in
//! `src/types_interface.rs`, so no generated code notices when the WIT gains a
//! function, loses one, or changes a type. These tests do. They take the
//! worlds from the WIT files themselves, build a component for each that
//! imports every function and resource its world offers, and instantiate it:
//! Wasmtime then finds each import by name and checks its type.

#![cfg(feature = "wasmtime-backend")]

mod support;

use std::collections::BTreeSet;

use torvyn_engine::{WasmEngine, WasmtimeEngine, WasmtimeEngineConfig};
use torvyn_types::{ComponentId, FlowId};
use wasmtime::component::types::ComponentItem;
use wasmtime::component::Component;
use wit_parser::{LiftLowerAbi, ManglingAndAbi, TypeDefKind, WorldItem};

const WORLDS: [&str; 4] = ["data-source", "data-sink", "transform", "managed-transform"];

/// Every `interface#name` a world imports: its functions and its resources.
fn declared(world: &str) -> BTreeSet<String> {
    let (resolve, package) = support::streaming_wit();
    let id = resolve.select_world(&[package], Some(world)).expect(world);
    let mut names = BTreeSet::new();
    for (key, item) in &resolve.worlds[id].imports {
        let WorldItem::Interface { id, .. } = item else {
            panic!("{world} imports something that is not an interface");
        };
        let interface = resolve.name_world_key(key);
        for function in resolve.interfaces[*id].functions.keys() {
            names.insert(format!("{interface}#{function}"));
        }
        for (name, ty) in &resolve.interfaces[*id].types {
            if matches!(resolve.types[*ty].kind, TypeDefKind::Resource) {
                names.insert(format!("{interface}#{name}"));
            }
        }
    }
    names
}

/// The same, as a built component imports them.
fn imported(engine: &WasmtimeEngine, bytes: &[u8]) -> BTreeSet<String> {
    let component = Component::new(engine.inner(), bytes).expect("compile");
    let ty = component.component_type();
    let mut names = BTreeSet::new();
    for (interface, item) in ty.imports(engine.inner()) {
        let ComponentItem::ComponentInstance(instance) = item else {
            panic!("{interface} is not an interface");
        };
        for (name, item) in instance.exports(engine.inner()) {
            match item {
                ComponentItem::ComponentFunc(_) => {
                    names.insert(format!("{interface}#{name}"));
                }
                // `use`d resources are listed where they are used as well.
                ComponentItem::Resource(_) if interface.contains("/types@") => {
                    names.insert(format!("{interface}#{name}"));
                }
                _ => {}
            }
        }
    }
    names
}

/// A component that imports all its world offers and exports all it asks for.
fn everything(world: &str) -> Vec<u8> {
    let (resolve, package) = support::streaming_wit();
    let id = resolve.select_world(&[package], Some(world)).expect(world);
    let abi = ManglingAndAbi::Legacy(LiftLowerAbi::Sync);
    support::encode(wit_component::dummy_module(&resolve, id, abi), world)
}

#[tokio::test]
async fn the_host_provides_every_import_of_every_world() {
    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default()).expect("engine");
    for world in WORLDS {
        let bytes = everything(world);

        // Without this, a component that had lost an import on the way to
        // being built would prove nothing about the host.
        assert_eq!(imported(&engine, &bytes), declared(world), "{world}");

        let instance = support::instantiate(
            &bytes,
            ComponentId::new(1),
            FlowId::new(1),
            &support::resources(),
        )
        .await;
        assert_eq!(instance.has_source(), world == "data-source");
        assert_eq!(instance.has_sink(), world == "data-sink");
        assert_eq!(instance.has_processor(), world.contains("transform"));
    }
}

/// The worlds tested are all there are.
#[test]
fn every_world_is_tested() {
    let (resolve, package) = support::streaming_wit();
    let worlds: BTreeSet<&str> = resolve.packages[package]
        .worlds
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(worlds, BTreeSet::from(WORLDS));
}

/// A component built for a function the host does not have is refused, by
/// name: the check above is one that can fail.
#[tokio::test]
async fn an_import_the_host_lacks_is_refused() {
    let engine = WasmtimeEngine::new(WasmtimeEngineConfig::default()).expect("engine");
    let component = engine
        .compile_component(
            br#"(component
                (import "torvyn:streaming/types@0.1.0" (instance
                    (export "buffer" (type (sub resource)))
                    (export "checksum" (func (result u64))))))"#,
        )
        .expect("compile");
    let refused = engine
        .instantiate(
            &component,
            engine.default_imports(),
            ComponentId::new(1),
            &torvyn_engine::WasiConfiguration::deny_all(),
            &torvyn_engine::ComponentLimits::inherit(),
        )
        .await;
    let error = match refused {
        Ok(_) => panic!("the host claims to provide `checksum`"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("torvyn:streaming/types"), "{error}");
}
