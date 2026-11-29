//! `torvyn check` and `torvyn link` on multi-branch flows.
//!
//! A flow may fan out — one output feeding several nodes, each of which
//! receives every element — and fan in, several nodes feeding one. Both must
//! pass `check` and `link`, since `run` executes them.
//!
//! A node that no edge touches is the opposite case. `link` rejects it and
//! `run` rejects it, so `check` must too: a check that passes what the next
//! command refuses sends the user to the wrong place. A source in that
//! position used to be worse than refused — `run` accepted it and then never
//! pulled it, so a declared stage silently did nothing.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::Path;
use tempfile::TempDir;

const HEADER: &str = r#"
[torvyn]
name = "topology-probe"
version = "0.1.0"
contract_version = "0.1.0"

[[component]]
name = "source"
path = "components/source"
language = "rust"

[[component]]
name = "sink"
path = "components/sink"
language = "rust"
"#;

/// One source broadcasting to two sinks.
const FAN_OUT: &str = r#"
[flow.main.nodes.source]
component = "source"
interface = "torvyn:streaming/source"

[flow.main.nodes.primary]
component = "sink"
interface = "torvyn:streaming/sink"

[flow.main.nodes.audit]
component = "sink"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "primary", port = "input" }

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "audit", port = "input" }
"#;

/// Two sources merging into one sink.
const FAN_IN: &str = r#"
[flow.main.nodes.east]
component = "source"
interface = "torvyn:streaming/source"

[flow.main.nodes.west]
component = "source"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "sink"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = { node = "east", port = "output" }
to = { node = "sink", port = "input" }

[[flow.main.edges]]
from = { node = "west", port = "output" }
to = { node = "sink", port = "input" }
"#;

/// A source and a sink, plus a second source that nothing connects.
const DANGLING_SOURCE: &str = r#"
[flow.main.nodes.source]
component = "source"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "sink"
interface = "torvyn:streaming/sink"

[flow.main.nodes.orphan]
component = "source"
interface = "torvyn:streaming/source"

[[flow.main.edges]]
from = { node = "source", port = "output" }
to = { node = "sink", port = "input" }
"#;

fn project_with(dir: &Path, flow: &str) -> std::path::PathBuf {
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).expect("create project dir");
    std::fs::write(project.join("Torvyn.toml"), format!("{HEADER}{flow}")).expect("write manifest");
    project
}

fn check(project: &Path) -> assert_cmd::assert::Assert {
    torvyn(project, "check")
}

/// `link` is a static check of the manifest, so no component needs building.
fn link(project: &Path) -> assert_cmd::assert::Assert {
    torvyn(project, "link")
}

fn torvyn(project: &Path, command: &str) -> assert_cmd::assert::Assert {
    Command::cargo_bin("torvyn")
        .unwrap()
        .args([command])
        .current_dir(project)
        .assert()
}

#[test]
fn a_fanned_out_flow_passes_check() {
    let dir = TempDir::new().unwrap();
    check(&project_with(dir.path(), FAN_OUT)).success();
}

#[test]
fn a_fanned_in_flow_passes_check() {
    let dir = TempDir::new().unwrap();
    check(&project_with(dir.path(), FAN_IN)).success();
}

#[test]
fn a_node_no_edge_touches_fails_check_and_is_named() {
    let dir = TempDir::new().unwrap();
    check(&project_with(dir.path(), DANGLING_SOURCE))
        .failure()
        .stderr(predicate::str::contains(
            "Node 'orphan' in flow 'main' is not connected by any edge",
        ))
        .stderr(predicate::str::contains("flow.main.nodes.orphan"))
        .stderr(predicate::str::contains(
            "Add a [[flow.main.edges]] entry from or to 'orphan'",
        ));
}

#[test]
fn a_node_no_edge_touches_fails_check_in_json_too() {
    let dir = TempDir::new().unwrap();
    let output = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["--format", "json", "check"])
        .current_dir(project_with(dir.path(), DANGLING_SOURCE))
        .assert()
        .failure();
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&output.get_output().stdout),
        String::from_utf8_lossy(&output.get_output().stderr)
    );
    assert!(
        rendered.contains("orphan"),
        "the JSON output does not name the unconnected node:\n{rendered}"
    );
}

#[test]
fn a_fanned_out_flow_links() {
    let dir = TempDir::new().unwrap();
    link(&project_with(dir.path(), FAN_OUT))
        .success()
        .stderr(predicate::str::contains("3 components").and(predicate::str::contains("2 edges")));
}

#[test]
fn a_fanned_in_flow_links() {
    let dir = TempDir::new().unwrap();
    link(&project_with(dir.path(), FAN_IN))
        .success()
        .stderr(predicate::str::contains("3 components").and(predicate::str::contains("2 edges")));
}

#[test]
fn a_node_no_edge_touches_fails_link_and_is_named() {
    let dir = TempDir::new().unwrap();
    link(&project_with(dir.path(), DANGLING_SOURCE))
        .failure()
        .stderr(predicate::str::contains("'orphan' is disconnected"));
}
