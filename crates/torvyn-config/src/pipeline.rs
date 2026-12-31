//! Pipeline definition schema.
//!
//! This is the second of two configuration contexts in Torvyn's model:
//!
//! 1. **Component Manifest** (`manifest` module) — project metadata.
//! 2. **Pipeline Definition** (this module) — flow topology and runtime
//!    overrides.
//!
//! A pipeline definition may appear:
//! - Inline in a project-level `Torvyn.toml` as `[flow.*]` tables.
//! - As a standalone `pipeline.toml` file.
//!
//! Per Doc 02 Section 5.2 and Doc 10, C01-1: uses `[flow.*.nodes.*]`
//! format with `[[flow.*.edges]]` arrays.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::error::{ConfigErrors, ConfigParseError};
use crate::runtime::{
    BackpressureConfig, BackpressureOverride, ObservabilityConfig, RuntimeConfig, SecurityConfig,
};
use torvyn_types::BackpressurePolicy;

// ---------------------------------------------------------------------------
// EdgeEndpoint
// ---------------------------------------------------------------------------

/// One end of a stream edge (source or destination).
///
/// # Examples
/// ```
/// use torvyn_config::EdgeEndpoint;
///
/// let ep = EdgeEndpoint {
///     node: "source-1".into(),
///     port: "output".into(),
/// };
/// assert_eq!(ep.node, "source-1");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeEndpoint {
    /// Node name within the flow.
    pub node: String,

    /// Port name on the node.
    pub port: String,
}

// ---------------------------------------------------------------------------
// EdgeDef
// ---------------------------------------------------------------------------

/// A stream edge connecting two nodes in a flow.
///
/// # Invariants
/// - `from.node` and `to.node` must reference nodes defined in the same flow.
/// - `from.node` must differ from `to.node` (no self-loops).
///
/// # Examples
/// ```
/// use torvyn_config::{EdgeDef, EdgeEndpoint};
///
/// let edge = EdgeDef {
///     from: EdgeEndpoint { node: "a".into(), port: "output".into() },
///     to: EdgeEndpoint { node: "b".into(), port: "input".into() },
///     queue_depth: None,
///     backpressure: None,
/// };
/// assert_eq!(edge.from.node, "a");
/// ```
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeDef {
    /// Upstream endpoint (producer).
    pub from: EdgeEndpoint,

    /// Downstream endpoint (consumer).
    pub to: EdgeEndpoint,

    /// Per-edge queue depth override.
    /// Default: uses the flow-level or global default (64 per C02-2).
    #[serde(default)]
    pub queue_depth: Option<usize>,

    /// Per-edge backpressure policy override.
    /// Default: uses the flow-level or global default.
    ///
    /// A `default_queue_depth` here means what [`queue_depth`] does; an edge
    /// that sets both to different values is refused.
    ///
    /// [`queue_depth`]: Self::queue_depth
    #[serde(default)]
    pub backpressure: Option<BackpressureOverride>,
}

/// The queue an edge gets once every level that may set it has been
/// consulted. See [`FlowDef::edge_queue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeQueue {
    /// How many elements it holds. Never zero.
    pub depth: usize,
    /// What happens when it is full.
    pub policy: BackpressurePolicy,
}

// ---------------------------------------------------------------------------
// NodeDef
// ---------------------------------------------------------------------------

/// A component instance within a flow.
///
/// # Invariants
/// - `component` is a valid component reference (file path, OCI reference,
///   or local component name).
/// - `interface` is a valid WIT interface path.
///
/// # Examples
/// ```
/// use torvyn_config::NodeDef;
///
/// let node = NodeDef {
///     component: "file://./my-source.wasm".into(),
///     interface: "torvyn:streaming/source".into(),
///     ..Default::default()
/// };
/// assert_eq!(node.interface, "torvyn:streaming/source");
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeDef {
    /// Component reference. Can be:
    /// - `"file://./path/to/component.wasm"` — local file.
    /// - `"oci://registry.example.com/name:tag"` — OCI artifact.
    /// - A bare name referencing a `[[component]]` declaration in the manifest.
    #[serde(default)]
    pub component: String,

    /// WIT interface this node implements.
    /// E.g., `"torvyn:streaming/source"`, `"torvyn:streaming/processor"`.
    #[serde(default)]
    pub interface: String,

    /// Per-component configuration override (JSON string).
    /// Passed to `lifecycle.init()`. Overrides the component-level `config`.
    #[serde(default)]
    pub config: Option<String>,

    /// Per-component fuel budget override.
    /// Default: uses the global `default_fuel_per_invocation`.
    #[serde(default)]
    pub fuel_budget: Option<u64>,

    /// Per-component memory budget override (in bytes).
    /// Default: uses the global `max_memory_per_component`.
    #[serde(default)]
    pub max_memory: Option<String>,

    /// Per-component priority for scheduling.
    /// Default: uses the global `default_priority`.
    #[serde(default)]
    pub priority: Option<u32>,
}

// ---------------------------------------------------------------------------
// FlowDef
// ---------------------------------------------------------------------------

/// A complete flow (pipeline) definition.
///
/// A flow is a DAG of component nodes connected by typed stream edges.
///
/// # Invariants
/// - At least two nodes (a source and a sink).
/// - At least one edge connecting them.
/// - The graph is a DAG (no cycles).
/// - Every edge references nodes that exist in this flow.
///
/// # Examples
/// ```
/// use torvyn_config::FlowDef;
///
/// let toml_str = r#"
/// description = "test flow"
///
/// [nodes.source]
/// component = "file://./source.wasm"
/// interface = "torvyn:streaming/source"
///
/// [nodes.sink]
/// component = "file://./sink.wasm"
/// interface = "torvyn:streaming/sink"
///
/// [[edges]]
/// from = { node = "source", port = "output" }
/// to = { node = "sink", port = "input" }
/// "#;
///
/// let flow: FlowDef = toml::from_str(toml_str).unwrap();
/// assert_eq!(flow.nodes.len(), 2);
/// assert_eq!(flow.edges.len(), 1);
/// ```
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FlowDef {
    /// Human-readable description of this flow.
    #[serde(default)]
    pub description: String,

    /// Component nodes in this flow, keyed by node name.
    #[serde(default)]
    pub nodes: BTreeMap<String, NodeDef>,

    /// Stream edges connecting nodes.
    #[serde(default)]
    pub edges: Vec<EdgeDef>,

    /// Per-flow scheduling policy override.
    #[serde(default)]
    pub scheduling_policy: Option<String>,

    /// Per-flow default queue depth override.
    #[serde(default)]
    pub default_queue_depth: Option<usize>,

    /// Per-flow backpressure config override.
    ///
    /// A `default_queue_depth` here means what [`default_queue_depth`] does; a
    /// flow that sets both to different values is refused.
    ///
    /// [`default_queue_depth`]: Self::default_queue_depth
    #[serde(default)]
    pub backpressure: Option<BackpressureOverride>,
}

impl FlowDef {
    /// The queue `edge`, an edge of this flow, gets: its depth, and what
    /// happens when it is full.
    ///
    /// Each is taken, separately, from the narrowest level that sets it: the
    /// edge, then this flow, then `runtime`, the manifest's
    /// `[runtime.backpressure]`.
    ///
    /// # Errors
    /// Returns what is wrong with the setting that applies, if it is a depth
    /// of zero or a policy that does not exist. A definition read from a file
    /// has been checked for both, at every level; one built in code has not.
    ///
    /// # Examples
    /// ```
    /// use torvyn_config::{BackpressureConfig, FlowDef};
    /// use torvyn_types::BackpressurePolicy;
    ///
    /// let flow: FlowDef = toml::from_str(r#"
    /// default_queue_depth = 16
    ///
    /// [[edges]]
    /// from = { node = "sensor", port = "output" }
    /// to = { node = "display", port = "input" }
    /// backpressure = { backpressure_policy = "drop-oldest" }
    /// "#).unwrap();
    ///
    /// let queue = flow
    ///     .edge_queue(&flow.edges[0], &BackpressureConfig::default())
    ///     .unwrap();
    /// assert_eq!(queue.depth, 16);
    /// assert_eq!(queue.policy, BackpressurePolicy::DropOldest);
    /// ```
    ///
    /// # COLD PATH — called once per edge when a flow is built.
    pub fn edge_queue(
        &self,
        edge: &EdgeDef,
        runtime: &BackpressureConfig,
    ) -> Result<EdgeQueue, String> {
        let depth_of = |own: Option<usize>, nested: &Option<BackpressureOverride>| {
            own.or_else(|| nested.as_ref()?.default_queue_depth)
        };
        let depth = depth_of(edge.queue_depth, &edge.backpressure)
            .or_else(|| depth_of(self.default_queue_depth, &self.backpressure))
            .unwrap_or(runtime.default_queue_depth);
        if depth == 0 {
            return Err("a queue depth must be at least 1".to_owned());
        }

        let policy_of =
            |nested: &Option<BackpressureOverride>| nested.as_ref()?.backpressure_policy.clone();
        let policy = policy_of(&edge.backpressure)
            .or_else(|| policy_of(&self.backpressure))
            .unwrap_or_else(|| runtime.backpressure_policy.clone())
            .parse()
            .map_err(|unknown: torvyn_types::UnknownBackpressurePolicy| unknown.to_string())?;

        Ok(EdgeQueue { depth, policy })
    }
}

// ---------------------------------------------------------------------------
// PipelineDefinition
// ---------------------------------------------------------------------------

/// Top-level pipeline definition, containing one or more flows.
///
/// Can be loaded from:
/// - Inline `[flow.*]` tables in a `Torvyn.toml`.
/// - A standalone `pipeline.toml` file.
///
/// # Examples
/// ```
/// use torvyn_config::PipelineDefinition;
///
/// let toml_str = r#"
/// [flow.main]
/// description = "Main pipeline"
///
/// [flow.main.nodes.source]
/// component = "file://./source.wasm"
/// interface = "torvyn:streaming/source"
///
/// [flow.main.nodes.sink]
/// component = "file://./sink.wasm"
/// interface = "torvyn:streaming/sink"
///
/// [[flow.main.edges]]
/// from = { node = "source", port = "output" }
/// to = { node = "sink", port = "input" }
/// "#;
///
/// let pipeline = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml").unwrap();
/// assert!(pipeline.flows.contains_key("main"));
/// ```
/// Deliberately *not* `deny_unknown_fields`: this is a partial view of
/// `Torvyn.toml`, not a schema for it. Every real manifest carries `[torvyn]`,
/// `[build]`, `[test]`, and `[registry]` tables that this type does not model,
/// and rejecting them would make `torvyn run` refuse every valid project. The
/// tables it *does* model are closed, so a typo inside one is still caught.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PipelineDefinition {
    /// Named flows in this pipeline definition.
    #[serde(default, rename = "flow")]
    pub flows: BTreeMap<String, FlowDef>,

    /// Component declarations from the manifest's `[[component]]`
    /// array-of-tables.
    ///
    /// A flow node names the component it runs (`component = "source"`); this
    /// is where that name is declared and pointed at a source directory. The
    /// host resolves one to the other when it builds a topology, so the two
    /// halves of the manifest connect. Empty for manifests whose nodes
    /// reference components directly by `file://` URI.
    #[serde(default, rename = "component")]
    pub components: Vec<crate::manifest::ComponentDecl>,

    /// Runtime configuration overrides for this pipeline.
    #[serde(default)]
    pub runtime: Option<RuntimeConfig>,

    /// Observability overrides for this pipeline.
    #[serde(default)]
    pub observability: Option<ObservabilityConfig>,

    /// Security overrides for this pipeline.
    #[serde(default)]
    pub security: Option<SecurityConfig>,
}

impl PipelineDefinition {
    /// Parse a `PipelineDefinition` from a TOML string.
    ///
    /// # COLD PATH — called during pipeline loading.
    ///
    /// # Errors
    /// Returns `Err(Vec<ConfigParseError>)` if parsing or validation fails.
    pub fn from_toml_str(toml_str: &str, file_path: &str) -> Result<Self, Vec<ConfigParseError>> {
        let pipeline: Self = toml::from_str(toml_str).map_err(|e| {
            vec![ConfigParseError::unknown_field(file_path, &e)
                .unwrap_or_else(|| ConfigParseError::toml_syntax(file_path, &e))]
        })?;

        let mut errors = ConfigErrors::new();
        pipeline.validate(file_path, &mut errors);

        errors.into_result()?;
        Ok(pipeline)
    }

    /// Extract a `PipelineDefinition` from inline `[flow.*]` tables
    /// in a `ComponentManifest`.
    ///
    /// # COLD PATH — called when flows are defined inline in `Torvyn.toml`.
    ///
    /// # Errors
    /// Returns `Err(Vec<ConfigParseError>)` if any flow definition is invalid.
    pub fn from_manifest_flows(
        flow_map: &BTreeMap<String, toml::Value>,
        file_path: &str,
    ) -> Result<BTreeMap<String, FlowDef>, Vec<ConfigParseError>> {
        let mut flows = BTreeMap::new();
        let mut all_errors = ConfigErrors::new();

        for (name, value) in flow_map {
            match value.clone().try_into::<FlowDef>() {
                Ok(flow_def) => {
                    validate_flow(file_path, name, &flow_def, &mut all_errors);
                    flows.insert(name.clone(), flow_def);
                }
                Err(e) => {
                    all_errors.push(ConfigParseError::invalid_value(
                        file_path,
                        &format!("flow.{name}"),
                        &format!("{e}"),
                        "a valid flow definition",
                        "Check the flow table structure: [flow.<name>.nodes.*] and [[flow.<name>.edges]].",
                    ));
                }
            }
        }

        all_errors.into_result()?;
        Ok(flows)
    }

    /// Validate the entire pipeline definition.
    ///
    /// # COLD PATH — called during pipeline loading.
    fn validate(&self, file: &str, errors: &mut ConfigErrors) {
        if self.flows.is_empty() {
            errors.push(ConfigParseError::missing_field(
                file,
                "flow",
                "pipeline definition",
            ));
            return;
        }

        for (name, flow) in &self.flows {
            validate_flow(file, name, flow, errors);
        }
    }
}

/// Validate a single flow definition.
///
/// # COLD PATH — called during pipeline validation.
fn validate_flow(file: &str, name: &str, flow: &FlowDef, errors: &mut ConfigErrors) {
    let prefix = format!("flow.{name}");

    // Must have at least two nodes
    if flow.nodes.len() < 2 {
        errors.push(ConfigParseError::semantic(
            file,
            &prefix,
            &format!(
                "Flow '{name}' has {} node(s), but at least 2 are required (a source and a sink)",
                flow.nodes.len()
            ),
            "Add at least a source and a sink node.",
        ));
    }

    // Must have at least one edge
    if flow.edges.is_empty() {
        errors.push(ConfigParseError::semantic(
            file,
            &format!("{prefix}.edges"),
            &format!("Flow '{name}' has no edges"),
            "Add at least one edge connecting a source to a sink.",
        ));
    }

    // Validate node definitions
    for (node_name, node_def) in &flow.nodes {
        if node_def.component.is_empty() {
            errors.push(ConfigParseError::missing_field(
                file,
                &format!("{prefix}.nodes.{node_name}.component"),
                &format!("{prefix}.nodes.{node_name}"),
            ));
        }
        if node_def.interface.is_empty() {
            errors.push(ConfigParseError::missing_field(
                file,
                &format!("{prefix}.nodes.{node_name}.interface"),
                &format!("{prefix}.nodes.{node_name}"),
            ));
        }
        if let Some(priority) = node_def.priority {
            if !(1..=10).contains(&priority) {
                errors.push(ConfigParseError::invalid_value(
                    file,
                    &format!("{prefix}.nodes.{node_name}.priority"),
                    &priority.to_string(),
                    "an integer between 1 and 10",
                    "Set priority to a value from 1 (lowest) to 10 (highest).",
                ));
            }
        }
    }

    // Validate edge endpoints reference existing nodes
    for (i, edge) in flow.edges.iter().enumerate() {
        if !flow.nodes.contains_key(&edge.from.node) {
            errors.push(ConfigParseError::semantic(
                file,
                &format!("{prefix}.edges[{i}].from.node"),
                &format!("Edge references non-existent node '{}'", edge.from.node),
                &format!(
                    "Ensure '{}' is defined in [{prefix}.nodes].",
                    edge.from.node
                ),
            ));
        }
        if !flow.nodes.contains_key(&edge.to.node) {
            errors.push(ConfigParseError::semantic(
                file,
                &format!("{prefix}.edges[{i}].to.node"),
                &format!("Edge references non-existent node '{}'", edge.to.node),
                &format!("Ensure '{}' is defined in [{prefix}.nodes].", edge.to.node),
            ));
        }
        if edge.from.node == edge.to.node {
            errors.push(ConfigParseError::semantic(
                file,
                &format!("{prefix}.edges[{i}]"),
                &format!("Self-loop: edge from '{}' to itself", edge.from.node),
                "Remove the self-loop or use different nodes.",
            ));
        }
        validate_backpressure_override(
            file,
            &format!("{prefix}.edges[{i}]"),
            ("queue_depth", edge.queue_depth),
            edge.backpressure.as_ref(),
            errors,
        );
    }

    validate_backpressure_override(
        file,
        &prefix,
        ("default_queue_depth", flow.default_queue_depth),
        flow.backpressure.as_ref(),
        errors,
    );

    validate_connectivity(file, name, &prefix, flow, errors);
}

/// Validate the backpressure settings a flow or an edge, at `prefix`, makes
/// for itself.
///
/// Both have a key of their own for the queue depth — `own` is its name and
/// value — beside the `backpressure` table, which has one too. Setting both
/// is harmless if they agree. If they do not, one of them would be ignored,
/// and nothing says which the author meant.
///
/// # COLD PATH — called during pipeline validation.
fn validate_backpressure_override(
    file: &str,
    prefix: &str,
    own: (&str, Option<usize>),
    nested: Option<&BackpressureOverride>,
    errors: &mut ConfigErrors,
) {
    let (own_key, own_depth) = own;
    let nested_depth = nested.and_then(|nested| nested.default_queue_depth);
    let nested_key = "backpressure.default_queue_depth";

    for (key, depth) in [(own_key, own_depth), (nested_key, nested_depth)] {
        if depth == Some(0) {
            errors.push(ConfigParseError::invalid_value(
                file,
                &format!("{prefix}.{key}"),
                "0",
                "a positive integer",
                "Queue depth must be at least 1.",
            ));
        }
    }
    if let (Some(own_depth), Some(nested_depth)) = (own_depth, nested_depth) {
        if own_depth != nested_depth {
            errors.push(ConfigParseError::semantic(
                file,
                &format!("{prefix}.{nested_key}"),
                &format!(
                    "The queue depth is set twice: {own_key} = {own_depth} and \
                     {nested_key} = {nested_depth}"
                ),
                &format!("Keep {own_key} and remove the other."),
            ));
        }
    }

    if let Some(policy) = nested.and_then(|nested| nested.backpressure_policy.as_ref()) {
        validate_backpressure_policy(
            file,
            &format!("{prefix}.backpressure.backpressure_policy"),
            policy,
            errors,
        );
    }
}

/// Report `policy`, the value of `key`, if no backpressure policy goes by it.
///
/// # COLD PATH — called during validation.
pub(crate) fn validate_backpressure_policy(
    file: &str,
    key: &str,
    policy: &str,
    errors: &mut ConfigErrors,
) {
    if policy.parse::<BackpressurePolicy>().is_err() {
        let known = BackpressurePolicy::ALL.map(|policy| policy.name());
        errors.push(ConfigParseError::invalid_value(
            file,
            key,
            policy,
            &format!("one of: {}", known.join(", ")),
            "Use a supported backpressure policy.",
        ));
    }
}

/// Report every node of a flow that no edge touches.
///
/// Such a node can do nothing in any role: a source would feed nothing, and
/// a processor or a sink would receive nothing. `torvyn link` and `torvyn run`
/// both reject one; checking here is what lets `torvyn check` report it
/// first, rather than pass a manifest the commands after it refuse.
///
/// A flow with no edges at all is reported once, by `validate_flow`, rather
/// than once per node.
///
/// # COLD PATH — called during pipeline validation.
fn validate_connectivity(
    file: &str,
    name: &str,
    prefix: &str,
    flow: &FlowDef,
    errors: &mut ConfigErrors,
) {
    if flow.edges.is_empty() {
        return;
    }

    let connected: BTreeSet<&str> = flow
        .edges
        .iter()
        .flat_map(|edge| [edge.from.node.as_str(), edge.to.node.as_str()])
        .collect();
    for node_name in flow.nodes.keys() {
        if !connected.contains(node_name.as_str()) {
            errors.push(ConfigParseError::semantic(
                file,
                &format!("{prefix}.nodes.{node_name}"),
                &format!("Node '{node_name}' in flow '{name}' is not connected by any edge"),
                &format!(
                    "Add a [[{prefix}.edges]] entry from or to '{node_name}', or remove the node."
                ),
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL_PIPELINE: &str = r#"
[flow.main]
description = "test"

[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "sink", port = "input" }
"#;

    #[test]
    fn test_pipeline_parse_minimal() {
        let pipeline =
            PipelineDefinition::from_toml_str(MINIMAL_PIPELINE, "pipeline.toml").unwrap();
        assert!(pipeline.flows.contains_key("main"));
        let flow = &pipeline.flows["main"];
        assert_eq!(flow.nodes.len(), 2);
        assert_eq!(flow.edges.len(), 1);
        assert_eq!(flow.edges[0].from.node, "source");
        assert_eq!(flow.edges[0].to.node, "sink");
    }

    #[test]
    fn test_pipeline_parse_three_stage() {
        let toml_str = r#"
[flow.main]
description = "Three-stage pipeline"

[flow.main.nodes.source-1]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[flow.main.nodes.transform-1]
component = "file://./transform.wasm"
interface = "torvyn:streaming/processor"
priority = 8

[flow.main.nodes.sink-1]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source-1", port = "output" }
to = { node = "transform-1", port = "input" }
queue_depth = 128

[[flow.main.edges]]
from = { node = "transform-1", port = "output" }
to = { node = "sink-1", port = "input" }
"#;
        let pipeline = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml").unwrap();
        let flow = &pipeline.flows["main"];
        assert_eq!(flow.nodes.len(), 3);
        assert_eq!(flow.edges.len(), 2);
        assert_eq!(flow.nodes["transform-1"].priority, Some(8));
        assert_eq!(flow.edges[0].queue_depth, Some(128));
    }

    #[test]
    fn test_pipeline_no_flows_returns_error() {
        let toml_str = "";
        let result = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml");
        assert!(result.is_err());
    }

    #[test]
    fn test_pipeline_flow_with_one_node_returns_error() {
        let toml_str = r#"
[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"
"#;
        let result = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml");
        assert!(result.is_err());
    }

    #[test]
    fn a_node_no_edge_touches_is_reported() {
        let toml_str = r#"
[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[flow.main.nodes.orphan]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "sink", port = "input" }
"#;
        let errors = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml")
            .expect_err("an unconnected node must be reported");
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].key_path, "flow.main.nodes.orphan");
        assert_eq!(
            errors[0].message,
            "Node 'orphan' in flow 'main' is not connected by any edge"
        );
    }

    #[test]
    fn a_fanned_out_flow_passes_validation() {
        // One output feeding two sinks is a broadcast, and a valid flow.
        let toml_str = r#"
[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[flow.main.nodes.primary]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[flow.main.nodes.audit]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "primary", port = "input" }

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "audit", port = "input" }
"#;
        let def = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml")
            .expect("a fanned-out flow is valid");
        assert_eq!(def.flows["main"].edges.len(), 2);
    }

    #[test]
    fn test_pipeline_edge_references_nonexistent_node() {
        let toml_str = r#"
[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "ghost", port = "input" }
"#;
        let result = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.message.contains("ghost")));
    }

    #[test]
    fn test_pipeline_self_loop_returns_error() {
        let toml_str = r#"
[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "source", port = "input" }
"#;
        let result = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml");
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.message.contains("Self-loop")));
    }

    #[test]
    fn test_pipeline_invalid_priority_returns_error() {
        let toml_str = r#"
[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"
priority = 99

[flow.main.nodes.sink]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "sink", port = "input" }
"#;
        let result = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml");
        assert!(result.is_err());
    }

    #[test]
    fn test_pipeline_zero_queue_depth_returns_error() {
        let toml_str = r#"
[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "sink", port = "input" }
queue_depth = 0
"#;
        let result = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml");
        assert!(result.is_err());
    }

    #[test]
    fn test_pipeline_missing_component_field() {
        let toml_str = r#"
[flow.main.nodes.source]
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "sink", port = "input" }
"#;
        let result = PipelineDefinition::from_toml_str(toml_str, "pipeline.toml");
        assert!(result.is_err());
    }

    #[test]
    fn test_pipeline_round_trip() {
        let original = PipelineDefinition::from_toml_str(MINIMAL_PIPELINE, "p.toml").unwrap();
        let serialized = toml::to_string_pretty(&original).unwrap();
        let reparsed = PipelineDefinition::from_toml_str(&serialized, "p.toml").unwrap();
        assert_eq!(original.flows.len(), reparsed.flows.len());
        assert_eq!(
            original.flows["main"].nodes.len(),
            reparsed.flows["main"].nodes.len()
        );
    }

    #[test]
    fn test_pipeline_multiple_flows() {
        let toml_str = r#"
[flow.ingest]
[flow.ingest.nodes.src]
component = "a.wasm"
interface = "torvyn:streaming/source"
[flow.ingest.nodes.sink]
component = "b.wasm"
interface = "torvyn:streaming/sink"
[[flow.ingest.edges]]
from = { node = "src", port = "output" }
to = { node = "sink", port = "input" }

[flow.process]
[flow.process.nodes.src]
component = "c.wasm"
interface = "torvyn:streaming/source"
[flow.process.nodes.sink]
component = "d.wasm"
interface = "torvyn:streaming/sink"
[[flow.process.edges]]
from = { node = "src", port = "output" }
to = { node = "sink", port = "input" }
"#;
        let pipeline = PipelineDefinition::from_toml_str(toml_str, "p.toml").unwrap();
        assert_eq!(pipeline.flows.len(), 2);
        assert!(pipeline.flows.contains_key("ingest"));
        assert!(pipeline.flows.contains_key("process"));
    }

    // -- What an edge's queue is, and who may say so --------------------------

    /// A two-node flow whose flow table and one edge get the lines given.
    fn flow_with(flow_lines: &str, edge_lines: &str) -> String {
        format!(
            r#"
[flow.main]
{flow_lines}

[flow.main.nodes.source]
component = "file://./source.wasm"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "file://./sink.wasm"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = {{ node = "source", port = "output" }}
to = {{ node = "sink", port = "input" }}
{edge_lines}
"#
        )
    }

    fn queue_of(flow_lines: &str, edge_lines: &str, runtime: &BackpressureConfig) -> EdgeQueue {
        let toml = flow_with(flow_lines, edge_lines);
        let pipeline = PipelineDefinition::from_toml_str(&toml, "Torvyn.toml")
            .unwrap_or_else(|errors| panic!("{errors:?}\n{toml}"));
        let flow = &pipeline.flows["main"];
        flow.edge_queue(&flow.edges[0], runtime).unwrap()
    }

    fn runtime(depth: usize, policy: &str) -> BackpressureConfig {
        BackpressureConfig {
            default_queue_depth: depth,
            backpressure_policy: policy.to_owned(),
        }
    }

    #[test]
    fn an_edge_that_nothing_is_said_about_blocks_at_the_default_depth() {
        assert_eq!(
            queue_of("", "", &BackpressureConfig::default()),
            EdgeQueue {
                depth: torvyn_types::DEFAULT_QUEUE_DEPTH,
                policy: BackpressurePolicy::BlockProducer,
            }
        );
    }

    /// The narrowest level that sets the depth decides it, whichever of its
    /// two keys that level uses.
    #[test]
    fn the_narrowest_level_that_sets_the_depth_decides_it() {
        let runtime = runtime(100, "block-producer");
        let flow_keys = [
            "default_queue_depth = 20",
            "backpressure = { default_queue_depth = 20 }",
        ];
        let edge_keys = [
            "queue_depth = 3",
            "backpressure = { default_queue_depth = 3 }",
        ];

        assert_eq!(queue_of("", "", &runtime).depth, 100);
        for flow in flow_keys {
            assert_eq!(queue_of(flow, "", &runtime).depth, 20, "{flow}");
        }
        for edge in edge_keys {
            assert_eq!(queue_of("", edge, &runtime).depth, 3, "{edge}");
            for flow in flow_keys {
                assert_eq!(queue_of(flow, edge, &runtime).depth, 3, "{flow} / {edge}");
            }
        }
    }

    #[test]
    fn the_narrowest_level_that_sets_the_policy_decides_it() {
        let runtime = runtime(64, "error");
        let flow = r#"backpressure = { backpressure_policy = "drop-newest" }"#;
        let edge = r#"backpressure = { backpressure_policy = "drop-oldest" }"#;

        assert_eq!(queue_of("", "", &runtime).policy, BackpressurePolicy::Error);
        assert_eq!(
            queue_of(flow, "", &runtime).policy,
            BackpressurePolicy::DropNewest
        );
        assert_eq!(
            queue_of("", edge, &runtime).policy,
            BackpressurePolicy::DropOldest
        );
        assert_eq!(
            queue_of(flow, edge, &runtime).policy,
            BackpressurePolicy::DropOldest
        );
        // An edge can go back to the default that a wider level has changed.
        assert_eq!(
            queue_of(
                flow,
                r#"backpressure = { backpressure_policy = "block-producer" }"#,
                &runtime
            )
            .policy,
            BackpressurePolicy::BlockProducer
        );
    }

    /// A level that sets one of the two says nothing about the other. The
    /// table used to be read with its defaults filled in, so an edge that
    /// asked only to drop the oldest also asked, unawares, for 64 elements.
    #[test]
    fn depth_and_policy_are_inherited_separately() {
        let runtime = runtime(100, "drop-newest");
        assert_eq!(
            queue_of(
                "default_queue_depth = 20",
                r#"backpressure = { backpressure_policy = "drop-oldest" }"#,
                &runtime
            ),
            EdgeQueue {
                depth: 20,
                policy: BackpressurePolicy::DropOldest
            }
        );
        assert_eq!(
            queue_of(
                r#"backpressure = { backpressure_policy = "error" }"#,
                "queue_depth = 3",
                &runtime
            ),
            EdgeQueue {
                depth: 3,
                policy: BackpressurePolicy::Error
            }
        );
        assert_eq!(
            queue_of(
                r#"backpressure = { backpressure_policy = "error" }"#,
                "",
                &runtime
            )
            .depth,
            100
        );
        assert_eq!(
            queue_of("default_queue_depth = 20", "", &runtime).policy,
            BackpressurePolicy::DropNewest
        );
    }

    /// Every edge is resolved for itself.
    #[test]
    fn edges_of_one_flow_can_differ() {
        let mut flow = PipelineDefinition::from_toml_str(
            &flow_with("default_queue_depth = 20", "queue_depth = 3"),
            "Torvyn.toml",
        )
        .unwrap()
        .flows["main"]
            .clone();
        flow.edges.push(EdgeDef {
            queue_depth: None,
            ..flow.edges[0].clone()
        });
        let depths: Vec<usize> = flow
            .edges
            .iter()
            .map(|edge| {
                flow.edge_queue(edge, &BackpressureConfig::default())
                    .unwrap()
                    .depth
            })
            .collect();
        assert_eq!(depths, [3, 20]);
    }

    /// Definitions built in code are not validated, so the resolver does not
    /// assume that they were.
    #[test]
    fn a_setting_that_makes_no_sense_is_reported_by_the_resolver_too() {
        let pipeline =
            PipelineDefinition::from_toml_str(MINIMAL_PIPELINE, "pipeline.toml").unwrap();
        let flow = &pipeline.flows["main"];
        let edge = &flow.edges[0];

        let zero = flow.edge_queue(edge, &runtime(0, "block-producer"));
        assert!(zero.unwrap_err().contains("at least 1"));
        let unknown = flow.edge_queue(edge, &runtime(64, "banana")).unwrap_err();
        assert!(unknown.contains("banana"), "{unknown}");
        assert!(unknown.contains("drop-oldest"), "{unknown}");
        // One that a narrower level overrides does not apply.
        let own = EdgeDef {
            queue_depth: Some(8),
            backpressure: Some(BackpressureOverride {
                backpressure_policy: Some("drop-newest".to_owned()),
                default_queue_depth: None,
            }),
            ..edge.clone()
        };
        assert_eq!(
            flow.edge_queue(&own, &runtime(0, "banana")).unwrap(),
            EdgeQueue {
                depth: 8,
                policy: BackpressurePolicy::DropNewest
            }
        );
    }

    /// Validate a flow both ways a manifest's flows are read — as `torvyn
    /// run` reads them, and as `torvyn check` does — and return what was
    /// wrong, having checked that they agree.
    fn problems(flow_lines: &str, edge_lines: &str) -> Vec<String> {
        let toml = flow_with(flow_lines, edge_lines);
        let as_text = |result: Result<(), Vec<ConfigParseError>>| -> Vec<String> {
            result
                .err()
                .unwrap_or_default()
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        let whole = as_text(PipelineDefinition::from_toml_str(&toml, "Torvyn.toml").map(|_| ()));

        let table: toml::Value = toml::from_str(&toml).unwrap();
        let flows: BTreeMap<String, toml::Value> = table["flow"].clone().try_into().unwrap();
        let inline =
            as_text(PipelineDefinition::from_manifest_flows(&flows, "Torvyn.toml").map(|_| ()));
        assert_eq!(whole, inline);
        whole
    }

    #[test]
    fn a_queue_of_no_elements_is_refused_at_every_level() {
        for (flow, edge, key) in [
            (
                "default_queue_depth = 0",
                "",
                "flow.main.default_queue_depth",
            ),
            (
                "backpressure = { default_queue_depth = 0 }",
                "",
                "flow.main.backpressure.default_queue_depth",
            ),
            ("", "queue_depth = 0", "flow.main.edges[0].queue_depth"),
            (
                "",
                "backpressure = { default_queue_depth = 0 }",
                "flow.main.edges[0].backpressure.default_queue_depth",
            ),
        ] {
            let problems = problems(flow, edge);
            assert_eq!(problems.len(), 1, "{flow}{edge}: {problems:?}");
            assert!(problems[0].contains(key), "{problems:?} should name {key}");
        }
    }

    /// A policy that does not exist used to be read as `block-producer`, on
    /// an edge or a flow, without a word.
    #[test]
    fn a_policy_that_does_not_exist_is_refused_at_every_level() {
        let banana = r#"backpressure = { backpressure_policy = "banana" }"#;
        for (flow, edge, key) in [
            (banana, "", "flow.main.backpressure.backpressure_policy"),
            (
                "",
                banana,
                "flow.main.edges[0].backpressure.backpressure_policy",
            ),
        ] {
            let problems = problems(flow, edge);
            assert_eq!(problems.len(), 1, "{problems:?}");
            for part in [
                key,
                "banana",
                "block-producer, drop-oldest, drop-newest, error",
            ] {
                assert!(
                    problems[0].contains(part),
                    "{problems:?} should say {part:?}"
                );
            }
        }
        for policy in BackpressurePolicy::ALL {
            let named = format!(
                r#"backpressure = {{ backpressure_policy = "{}" }}"#,
                policy.name()
            );
            assert_eq!(problems(&named, &named), Vec::<String>::new());
        }
    }

    #[test]
    fn a_level_that_sets_two_different_depths_is_refused() {
        for (flow, edge, key, own) in [
            (
                "default_queue_depth = 8\nbackpressure = { default_queue_depth = 9 }",
                "",
                "flow.main.backpressure.default_queue_depth",
                "default_queue_depth = 8",
            ),
            (
                "",
                "queue_depth = 8\nbackpressure = { default_queue_depth = 9 }",
                "flow.main.edges[0].backpressure.default_queue_depth",
                "queue_depth = 8",
            ),
        ] {
            let problems = problems(flow, edge);
            assert_eq!(problems.len(), 1, "{problems:?}");
            for part in [key, own, "backpressure.default_queue_depth = 9"] {
                assert!(
                    problems[0].contains(part),
                    "{problems:?} should say {part:?}"
                );
            }
        }

        // The same depth twice is only a repetition, and different depths at
        // different levels are what the levels are for.
        assert_eq!(
            problems(
                "default_queue_depth = 8\nbackpressure = { default_queue_depth = 8 }",
                "queue_depth = 9\nbackpressure = { default_queue_depth = 9 }",
            ),
            Vec::<String>::new()
        );
    }

    /// What a flow leaves unset stays unset when its definition is written
    /// out and read back, rather than turning into a default.
    #[test]
    fn an_override_survives_being_written_out() {
        let edge = r#"backpressure = { backpressure_policy = "drop-oldest" }"#;
        let original =
            PipelineDefinition::from_toml_str(&flow_with("", edge), "Torvyn.toml").unwrap();
        let written = toml::to_string(&original).unwrap();
        let restored = PipelineDefinition::from_toml_str(&written, "Torvyn.toml").unwrap();
        assert_eq!(original, restored);
        assert_eq!(
            restored.flows["main"].edges[0]
                .backpressure
                .as_ref()
                .unwrap()
                .default_queue_depth,
            None
        );
    }
}
