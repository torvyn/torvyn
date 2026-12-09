//! `torvyn check` and `torvyn link` validate capability grants.
//!
//! Neither looked at them. `torvyn check` printed "Capability declarations
//! consistent" for a grant of a capability that does not exist, and for a
//! network grant whose port could not be read — which the parser dropped,
//! leaving a grant to every port. `torvyn run` refused the first and enforced
//! the second as unrestricted network access. Both commands now validate
//! grants exactly as `run` builds sandboxes from them, so a grant they accept
//! is one `run` enforces as written.

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::Path;
use tempfile::TempDir;

/// A valid two-node pipeline whose sink is granted `grants`.
fn manifest_granting(grants: &[&str]) -> String {
    let list = grants
        .iter()
        .map(|g| format!("\"{g}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"
[torvyn]
name = "grant-probe"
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

[flow.main.nodes.source]
component = "source"
interface = "torvyn:streaming/source"

[flow.main.nodes.sink]
component = "sink"
interface = "torvyn:streaming/sink"

[[flow.main.edges]]
from = {{ node = "source", port = "output" }}
to = {{ node = "sink", port = "input" }}

[security.grants.sink]
capabilities = [{list}]
"#
    )
}

fn project_granting(dir: &Path, grants: &[&str]) -> std::path::PathBuf {
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).expect("create project dir");
    std::fs::write(project.join("Torvyn.toml"), manifest_granting(grants)).expect("write manifest");
    project
}

fn torvyn(project: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(args)
        .current_dir(project)
        .assert()
}

/// Grants that are well formed and enforceable, of every network shape.
const VALID: &[&str] = &[
    "stdio:stdout",
    "filesystem:read:/data/input",
    "environment:read",
    "network:tcp-connect",
    "network:tcp-connect:192.0.2.10:443",
    "network:tcp-connect:192.0.2.10,192.0.2.11:8000-8099",
    "network:tcp-connect:[2001:db8::10]:443",
    "network:tcp-listen:127.0.0.1:8080",
    "network:udp:*:53",
];

#[test]
fn valid_grants_pass_check_and_link() {
    let dir = TempDir::new().unwrap();
    let project = project_granting(dir.path(), VALID);

    torvyn(&project, &["check"])
        .success()
        .stderr(predicate::str::contains(
            "Capability declarations consistent",
        ));
    torvyn(&project, &["link"]).success();
}

/// Each grant `run` would refuse, and the code and words `check` must refuse
/// it with.
const INVALID: &[(&str, &str, &str)] = &[
    (
        "network:egress:*",
        "E0512",
        "Unknown capability 'network:egress:*'",
    ),
    (
        "wasi:filesystem/read:/data/input",
        "E0512",
        "Unknown capability 'wasi:filesystem/read:/data/input'",
    ),
    (
        "network:tcp-connect:192.0.2.10:99999",
        "E0513",
        "'99999' is not a port from 1 to 65535",
    ),
    (
        "network:tcp-connect:::1",
        "E0513",
        "more than one ':' outside brackets",
    ),
    (
        "network:tcp-connect:api.example.com:443",
        "E0532",
        "which the sandbox cannot enforce",
    ),
];

#[test]
fn check_refuses_each_grant_run_would_refuse() {
    for (grant, code, words) in INVALID {
        let dir = TempDir::new().unwrap();
        let project = project_granting(dir.path(), &["stdio:stdout", grant]);

        torvyn(&project, &["check"])
            .failure()
            .stderr(predicate::str::contains(*words))
            .stderr(predicate::str::contains("(security.grants.sink)"));

        // A JSON consumer gets the same finding, in one document.
        let output = torvyn(&project, &["--format", "json", "check"]).failure();
        let report: serde_json::Value =
            serde_json::from_slice(&output.get_output().stdout).expect("one JSON document");
        assert_eq!(report["error"], true, "{report}");
        let diagnostics = report["diagnostics"].to_string();
        assert!(
            diagnostics.contains(*words) && diagnostics.contains("security.grants.sink"),
            "{grant} ({code}) is missing from the JSON report: {report}"
        );
    }
}

#[test]
fn check_reports_every_bad_grant_not_only_the_first() {
    let dir = TempDir::new().unwrap();
    let grants: Vec<&str> = INVALID.iter().map(|(grant, _, _)| *grant).collect();
    let project = project_granting(dir.path(), &grants);

    let mut assert = torvyn(&project, &["check"])
        .failure()
        .stderr(predicate::str::contains(format!(
            "{} error(s) found during validation",
            INVALID.len()
        )));
    for (_, _, words) in INVALID {
        assert = assert.stderr(predicate::str::contains(*words));
    }
}

#[test]
fn link_refuses_a_flow_whose_node_has_a_grant_run_would_refuse() {
    let dir = TempDir::new().unwrap();
    let project = project_granting(
        dir.path(),
        &["stdio:stdout", "network:tcp-connect:api.example.com:443"],
    );

    torvyn(&project, &["link"])
        .failure()
        .stderr(predicate::str::contains("which the sandbox cannot enforce"))
        .stderr(predicate::str::contains("(security.grants.sink)"));
}
