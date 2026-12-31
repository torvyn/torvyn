//! Config-to-topology conversion.
//!
//! Converts a [`torvyn_config::FlowDef`] (parsed from TOML) into a
//! [`PipelineTopology`] (the validated in-memory topology model).

use torvyn_config::{
    parse_memory_size, BackpressureConfig, EdgeDef, FlowDef, NodeDef, SecurityConfig,
};
use torvyn_security::WasiConfiguration;
use torvyn_types::ComponentRole;

use crate::builder::PipelineTopologyBuilder;
use crate::error::PipelineError;
use crate::resolve::ComponentIndex;
use crate::topology::{EdgeConfig, NodeConfig, PipelineTopology};

/// Convert a `FlowDef` (from config) into a `PipelineTopology`.
///
/// `backpressure` is what the manifest's `[runtime.backpressure]` sets for
/// every flow. Each edge of the topology carries the queue depth and policy
/// that apply to it, resolved from the edge, the flow, and `backpressure`; see
/// [`FlowDef::edge_queue`].
///
/// # COLD PATH — called once per flow during pipeline loading.
///
/// # Errors
/// Returns `Err(Vec<PipelineError>)` if the flow definition is invalid.
///
/// # Preconditions
/// - `flow_def` has been parsed and syntactically validated by `torvyn-config`.
///
/// # Postconditions
/// - On success, the returned `PipelineTopology` satisfies all topology invariants.
pub fn flow_def_to_topology(
    flow_name: &str,
    flow_def: &FlowDef,
    security: &SecurityConfig,
    backpressure: &BackpressureConfig,
    components: &ComponentIndex,
) -> Result<PipelineTopology, Vec<PipelineError>> {
    let mut builder = PipelineTopologyBuilder::new(flow_name).description(&flow_def.description);

    // Add nodes
    for (node_name, node_def) in &flow_def.nodes {
        let role =
            infer_role_from_interface(&node_def.interface).unwrap_or(ComponentRole::Processor);

        let mut config = node_def_to_config(node_def).map_err(|reason| {
            vec![PipelineError::Subsystem {
                subsystem: "config",
                reason: format!("flow '{flow_name}', node '{node_name}': {reason}"),
            }]
        })?;

        // Resolve this component's capability grants into its WASI sandbox.
        // A component with no grants stays deny-all (fully sandboxed).
        if let Some(grant) = security.grants.get(node_name) {
            config.wasi =
                WasiConfiguration::from_grant_strings(&grant.capabilities).map_err(|e| {
                    vec![PipelineError::SandboxConfigFailed {
                        flow_name: flow_name.to_owned(),
                        node_name: node_name.clone(),
                        reason: e.to_string(),
                    }]
                })?;
        }

        // Join the node's `component` value to the manifest's `[[component]]`
        // declarations. A bare name becomes the artifact `torvyn build`
        // produced; a `file://` or `mock://` reference passes through.
        let component_ref = components.resolve(&node_def.component).map_err(|e| {
            vec![PipelineError::Subsystem {
                subsystem: "config",
                reason: format!("flow '{flow_name}', node '{node_name}': {e}"),
            }]
        })?;

        builder = builder.add_node_with_interface(
            node_name,
            role,
            &component_ref,
            &node_def.interface,
            config,
        );
    }

    // Add edges
    for edge_def in &flow_def.edges {
        let edge_config =
            edge_def_to_config(flow_def, edge_def, backpressure).map_err(|reason| {
                vec![PipelineError::Subsystem {
                    subsystem: "config",
                    reason: format!(
                        "flow '{flow_name}', edge from '{}' to '{}': {reason}",
                        edge_def.from.node, edge_def.to.node
                    ),
                }]
            })?;
        builder = builder.add_edge_with_config(
            &edge_def.from.node,
            &edge_def.from.port,
            &edge_def.to.node,
            &edge_def.to.port,
            edge_config,
        );
    }

    builder.build()
}

/// Infer a `ComponentRole` from a WIT interface string.
///
/// # COLD PATH
fn infer_role_from_interface(interface: &str) -> Option<ComponentRole> {
    if interface.contains("/source") {
        Some(ComponentRole::Source)
    } else if interface.contains("/processor") {
        Some(ComponentRole::Processor)
    } else if interface.contains("/sink") {
        Some(ComponentRole::Sink)
    } else if interface.contains("/filter") {
        Some(ComponentRole::Filter)
    } else if interface.contains("/router") {
        Some(ComponentRole::Router)
    } else {
        None
    }
}

/// Convert a `NodeDef` to a `NodeConfig`.
///
/// # COLD PATH
fn node_def_to_config(node_def: &NodeDef) -> Result<NodeConfig, String> {
    // A memory cap the runtime cannot read is a limit the operator believes is
    // in force. Report it rather than dropping it — `torvyn check` validates
    // the same field with the same parser, so this is the second line of
    // defence, not the first.
    let memory_limit = match &node_def.max_memory {
        Some(raw) => {
            let bytes = parse_memory_size(raw).map_err(|reason| format!("max_memory: {reason}"))?;
            // A cap wider than the address space cannot be applied, and
            // truncating it would silently install a *smaller* one.
            Some(usize::try_from(bytes).map_err(|_| {
                format!("max_memory: {bytes} bytes does not fit in this platform's address space")
            })?)
        }
        None => None,
    };

    Ok(NodeConfig {
        fuel_budget: node_def.fuel_budget,
        memory_limit,
        timeout: None, // Not exposed in NodeDef at config level (flow-level default)
        priority: node_def.priority.map(|p| p.min(10) as u8),
        error_policy: None, // Not exposed in NodeDef at config level
        init_config: node_def.config.clone(),
        // Deny-all by default; `flow_def_to_topology` overrides this from the
        // security configuration's per-component grants.
        wasi: WasiConfiguration::deny_all(),
    })
}

/// Convert an `EdgeDef` of `flow_def` to an `EdgeConfig`.
///
/// Both settings are filled in, whichever level they came from, so that
/// nothing further on has to know that there are levels — or can forget one.
/// The flow's and the runtime's used to be dropped here, and a policy that
/// does not exist used to be read as `block-producer`.
///
/// # COLD PATH
fn edge_def_to_config(
    flow_def: &FlowDef,
    edge_def: &EdgeDef,
    backpressure: &BackpressureConfig,
) -> Result<EdgeConfig, String> {
    let queue = flow_def.edge_queue(edge_def, backpressure)?;
    Ok(EdgeConfig {
        queue_depth: Some(queue.depth),
        backpressure_policy: Some(queue.policy),
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use torvyn_config::{BackpressureOverride, EdgeEndpoint};
    use torvyn_types::BackpressurePolicy;

    fn make_flow_def() -> FlowDef {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "source".to_owned(),
            NodeDef {
                component: "file://source.wasm".into(),
                interface: "torvyn:streaming/source".into(),
                ..Default::default()
            },
        );
        nodes.insert(
            "sink".to_owned(),
            NodeDef {
                component: "file://sink.wasm".into(),
                interface: "torvyn:streaming/sink".into(),
                ..Default::default()
            },
        );

        FlowDef {
            description: "test flow".into(),
            nodes,
            edges: vec![EdgeDef {
                from: EdgeEndpoint {
                    node: "source".into(),
                    port: "output".into(),
                },
                to: EdgeEndpoint {
                    node: "sink".into(),
                    port: "input".into(),
                },
                queue_depth: None,
                backpressure: None,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn test_flow_def_to_topology_basic() {
        let flow = make_flow_def();
        let topo = flow_def_to_topology(
            "test",
            &flow,
            &SecurityConfig::default(),
            &BackpressureConfig::default(),
            &ComponentIndex::empty(),
        )
        .unwrap();

        assert_eq!(topo.node_count(), 2);
        assert_eq!(topo.edge_count(), 1);
        // No grants declared -> every node is deny-all.
        for node in topo.nodes() {
            assert_eq!(node.config().wasi, WasiConfiguration::deny_all());
        }
    }

    #[test]
    fn test_flow_def_to_topology_resolves_capability_grants() {
        use std::collections::BTreeMap;
        use torvyn_config::CapabilityGrant;

        let flow = make_flow_def();
        // `make_flow_def` defines nodes "source" and "sink"; grant the source
        // filesystem read and environment access.
        let mut grants = BTreeMap::new();
        grants.insert(
            "source".to_owned(),
            CapabilityGrant {
                capabilities: vec![
                    "filesystem:read:/data".to_owned(),
                    "environment:read".to_owned(),
                ],
            },
        );
        let security = SecurityConfig {
            grants,
            ..SecurityConfig::default()
        };

        let topo = flow_def_to_topology(
            "test",
            &flow,
            &security,
            &BackpressureConfig::default(),
            &ComponentIndex::empty(),
        )
        .unwrap();
        let source = topo
            .nodes()
            .iter()
            .find(|n| n.name() == "source")
            .expect("source node exists");
        assert!(source.config().wasi.allow_environment);
        assert!(source
            .config()
            .wasi
            .preopened_dirs
            .iter()
            .any(|d| d.host_path == "/data" && d.read));

        // The sink declared no grants -> deny-all.
        let sink = topo
            .nodes()
            .iter()
            .find(|n| n.name() == "sink")
            .expect("sink node exists");
        assert_eq!(sink.config().wasi, WasiConfiguration::deny_all());
    }

    #[test]
    fn test_flow_def_to_topology_rejects_invalid_grant() {
        use std::collections::BTreeMap;
        use torvyn_config::CapabilityGrant;

        let flow = make_flow_def();
        let mut grants = BTreeMap::new();
        grants.insert(
            "source".to_owned(),
            CapabilityGrant {
                capabilities: vec!["network:egress:*".to_owned()],
            },
        );
        let security = SecurityConfig {
            grants,
            ..SecurityConfig::default()
        };

        let errors = flow_def_to_topology(
            "test",
            &flow,
            &security,
            &BackpressureConfig::default(),
            &ComponentIndex::empty(),
        )
        .unwrap_err();
        assert!(errors
            .iter()
            .any(|e| matches!(e, PipelineError::SandboxConfigFailed { .. })));
    }

    /// A network grant reaches the node's sandbox with its scope intact: the
    /// scope used to be dropped on the way, leaving "network on".
    #[test]
    fn a_scoped_network_grant_reaches_the_sandbox_with_its_scope() {
        use std::collections::BTreeMap;
        use torvyn_config::CapabilityGrant;
        use torvyn_security::SocketUse;

        let flow = make_flow_def();
        let mut grants = BTreeMap::new();
        grants.insert(
            "source".to_owned(),
            CapabilityGrant {
                capabilities: vec!["network:tcp-connect:192.0.2.10:443".to_owned()],
            },
        );
        let security = SecurityConfig {
            grants,
            ..SecurityConfig::default()
        };

        let topo = flow_def_to_topology(
            "test",
            &flow,
            &security,
            &BackpressureConfig::default(),
            &ComponentIndex::empty(),
        )
        .unwrap();
        let source = topo
            .nodes()
            .iter()
            .find(|n| n.name() == "source")
            .expect("source node exists");
        let network = &source.config().wasi.network;
        let inside = "192.0.2.10:443".parse().unwrap();
        let outside = "192.0.2.10:80".parse().unwrap();
        assert!(network.permits(inside, SocketUse::TcpConnect));
        assert!(!network.permits(outside, SocketUse::TcpConnect));
        assert!(!network.permits(inside, SocketUse::TcpBind));
    }

    /// `torvyn run` refuses a grant the sandbox cannot enforce, naming the
    /// node, rather than build a sandbox that ignores the grant's scope.
    #[test]
    fn a_grant_scoped_to_a_host_name_fails_the_pipeline() {
        use std::collections::BTreeMap;
        use torvyn_config::CapabilityGrant;

        let flow = make_flow_def();
        let mut grants = BTreeMap::new();
        grants.insert(
            "sink".to_owned(),
            CapabilityGrant {
                capabilities: vec!["network:tcp-connect:api.example.com:443".to_owned()],
            },
        );
        let security = SecurityConfig {
            grants,
            ..SecurityConfig::default()
        };

        let errors = flow_def_to_topology(
            "test",
            &flow,
            &security,
            &BackpressureConfig::default(),
            &ComponentIndex::empty(),
        )
        .unwrap_err();
        let reason = errors
            .iter()
            .find_map(|e| match e {
                PipelineError::SandboxConfigFailed {
                    node_name, reason, ..
                } if node_name == "sink" => Some(reason.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected the sink's grant to be refused: {errors:?}"));
        assert!(reason.contains("E0532"), "{reason}");
    }

    #[test]
    fn test_infer_role_from_interface() {
        assert_eq!(
            infer_role_from_interface("torvyn:streaming/source"),
            Some(ComponentRole::Source)
        );
        assert_eq!(
            infer_role_from_interface("torvyn:streaming/processor"),
            Some(ComponentRole::Processor)
        );
        assert_eq!(
            infer_role_from_interface("torvyn:streaming/sink"),
            Some(ComponentRole::Sink)
        );
        assert_eq!(
            infer_role_from_interface("torvyn:streaming/filter"),
            Some(ComponentRole::Filter)
        );
        assert_eq!(
            infer_role_from_interface("torvyn:streaming/router"),
            Some(ComponentRole::Router)
        );
        assert_eq!(infer_role_from_interface("unknown:thing/whatever"), None);
    }

    #[test]
    fn a_nodes_memory_cap_is_read_in_every_documented_unit() {
        for (written, expected) in [
            ("16MiB", 16 * 1024 * 1024),
            ("1GiB", 1024 * 1024 * 1024),
            ("512KiB", 512 * 1024),
            // The `B` suffix is documented and the pipeline's own parser, now
            // removed, could not read it — so `max_memory = "1024B"` was
            // silently dropped.
            ("1024B", 1024),
            ("65536", 65536),
        ] {
            let node = NodeDef {
                max_memory: Some(written.to_owned()),
                ..Default::default()
            };
            let config = node_def_to_config(&node).expect("a documented size must parse");
            assert_eq!(
                config.memory_limit,
                Some(expected),
                "max_memory = {written:?}"
            );
        }
    }

    /// A cap the runtime cannot read is a limit the operator believes is in
    /// force. It must be reported, not dropped.
    #[test]
    fn an_unreadable_memory_cap_is_reported() {
        let node = NodeDef {
            max_memory: Some("banana".to_owned()),
            ..Default::default()
        };
        let err = node_def_to_config(&node).expect_err("an unreadable size must be rejected");
        assert!(err.contains("max_memory"), "{err}");
    }

    /// A node that sets no limits inherits the engine's, which is what `None`
    /// means downstream.
    #[test]
    fn a_node_without_limits_inherits_them() {
        let config = node_def_to_config(&NodeDef::default()).expect("defaults are valid");
        assert!(config.memory_limit.is_none());
        assert!(config.fuel_budget.is_none());
    }

    /// A node's fuel budget must survive the conversion; it used to reach the
    /// reactor and be read by nothing.
    #[test]
    fn a_nodes_fuel_budget_is_carried_through() {
        let node = NodeDef {
            fuel_budget: Some(5_000_000),
            ..Default::default()
        };
        let config = node_def_to_config(&node).expect("valid");
        assert_eq!(config.fuel_budget, Some(5_000_000));
    }

    // -- Queues ---------------------------------------------------------------

    /// An edge's depth and policy, as the topology has them.
    type Queue = (Option<usize>, Option<BackpressurePolicy>);

    fn only_the_policy(policy: &str) -> BackpressureOverride {
        BackpressureOverride {
            default_queue_depth: None,
            backpressure_policy: Some(policy.to_owned()),
        }
    }

    /// Each edge's queue in the topology built from `flow`.
    fn queues(
        flow: &FlowDef,
        backpressure: &BackpressureConfig,
    ) -> Result<Vec<Queue>, Vec<PipelineError>> {
        let topology = flow_def_to_topology(
            "main",
            flow,
            &SecurityConfig::default(),
            backpressure,
            &ComponentIndex::empty(),
        )?;
        Ok(topology
            .edges()
            .iter()
            .map(|edge| {
                let config = edge.edge_config();
                (config.queue_depth, config.backpressure_policy)
            })
            .collect())
    }

    /// Only an edge's own `queue_depth` used to reach the topology. The flow's
    /// and the runtime's settings stopped here, and the reactor filled in
    /// defaults of its own.
    #[test]
    fn a_queue_set_anywhere_in_the_manifest_reaches_the_topology() {
        let runtime = BackpressureConfig {
            default_queue_depth: 100,
            backpressure_policy: "drop-newest".to_owned(),
        };
        let from_runtime = (Some(100), Some(BackpressurePolicy::DropNewest));
        let from_flow = (Some(20), Some(BackpressurePolicy::Error));
        let from_edge = (Some(3), Some(BackpressurePolicy::DropOldest));

        // A source with two sinks, so with two edges.
        let mut flow = make_flow_def();
        let sink = flow.nodes["sink"].clone();
        flow.nodes.insert("audit".to_owned(), sink);
        let mut to_audit = flow.edges[0].clone();
        to_audit.to.node = "audit".to_owned();
        flow.edges.push(to_audit);
        assert_eq!(
            queues(&flow, &runtime).unwrap(),
            [from_runtime, from_runtime]
        );

        flow.default_queue_depth = Some(20);
        flow.backpressure = Some(only_the_policy("error"));
        assert_eq!(queues(&flow, &runtime).unwrap(), [from_flow, from_flow]);

        flow.edges[1].queue_depth = Some(3);
        flow.edges[1].backpressure = Some(only_the_policy("drop-oldest"));
        assert_eq!(queues(&flow, &runtime).unwrap(), [from_flow, from_edge]);
    }

    /// A flow defined in code has not been validated. A policy that does not
    /// exist used to be taken for `block-producer`.
    #[test]
    fn a_queue_that_cannot_be_built_fails_the_pipeline_and_names_the_edge() {
        let mut flow = make_flow_def();
        flow.edges[0].backpressure = Some(only_the_policy("banana"));
        let (from, to) = (
            flow.edges[0].from.node.clone(),
            flow.edges[0].to.node.clone(),
        );
        let message = |flow: &FlowDef, runtime: &BackpressureConfig| {
            queues(flow, runtime)
                .unwrap_err()
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        };

        let unknown = message(&flow, &BackpressureConfig::default());
        for part in ["main", "banana", "drop-oldest", &from, &to] {
            assert!(
                unknown.contains(part),
                "{unknown:?} should mention {part:?}"
            );
        }

        flow.edges[0].queue_depth = None;
        flow.edges[0].backpressure = None;
        let zero = message(
            &flow,
            &BackpressureConfig {
                default_queue_depth: 0,
                ..BackpressureConfig::default()
            },
        );
        assert!(zero.contains("at least 1"), "{zero}");
    }
}
