//! The toolchain the project claims to use must be the toolchain it is built
//! with — in CI, locally, and in the versions the manifests advertise.
//!
//! This is a test rather than a convention because the convention failed. CI
//! installed Rust with `dtolnay/rust-toolchain@stable` in nine of eleven jobs
//! while `RUSTFLAGS: -D warnings` was set workspace-wide. When 1.98 split
//! `clippy::unused_async` into `clippy::unused_async_trait_impl`, the new lint
//! became a build failure on a commit that had not touched the code, and no
//! local check could reproduce it: a contributor on an earlier release did not
//! have the lint to begin with. CI stayed red across five commits.
//!
//! Pinning fixes that only while the pin is actually in force everywhere, so
//! each assertion here is a way the pin was found to leak:
//!
//!   * a job installing its own floating toolchain,
//!   * a job running cargo without installing a toolchain at all,
//!   * `rust-toolchain.toml` silently overriding a job whose purpose is a
//!     *different* version — the MSRV check would have re-tested the pin,
//!   * the advertised MSRV drifting away from the version CI proves,
//!   * the look-ahead job becoming able to block a merge, which would make the
//!     floating toolchain load-bearing again.
//!
//! These read the real files, so they fail when the workflow changes rather
//! than when someone forgets to update a list.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The workspace root. This crate lives at `<root>/tests/integration`.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the crate is two directories below the workspace root")
        .to_path_buf()
}

fn read(relative: &str) -> String {
    let path = repo_root().join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {relative}: {e}"))
}

/// The path, relative to the repository root, of the composite action every
/// job must install its toolchain through.
const TOOLCHAIN_ACTION: &str = "./.github/actions/rust-toolchain";

/// Workflows that run cargo. Named explicitly so a new workflow is a
/// deliberate addition here rather than something the test quietly skips.
const WORKFLOWS: &[&str] = &[
    ".github/workflows/ci.yml",
    ".github/workflows/docs.yml",
    ".github/workflows/publish.yml",
];

/// Every `.yml` under `.github/workflows`, so `WORKFLOWS` cannot fall behind.
fn workflow_files() -> Vec<String> {
    let dir = repo_root().join(".github/workflows");
    let mut found: Vec<String> = std::fs::read_dir(&dir)
        .expect("read .github/workflows")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".yml") || n.ends_with(".yaml"))
        .map(|n| format!(".github/workflows/{n}"))
        .collect();
    found.sort();
    found
}

/// Read one key out of the flat `[toolchain]` table, with the TOML quoting and
/// any inline comment removed.
fn pin_value(key: &str) -> Option<String> {
    let text = read("rust-toolchain.toml");
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some(rest) = line.strip_prefix(key) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(value) = rest.strip_prefix('=') else {
            continue;
        };
        let value = match value.find('#') {
            // Only a comment *after* the value; the values here never contain `#`.
            Some(at) if !value[..at].contains('"') || value[..at].matches('"').count() % 2 == 0 => {
                &value[..at]
            }
            _ => value,
        };
        return Some(value.trim().to_owned());
    }
    None
}

/// A TOML array of strings as a list of its elements.
fn pin_list(key: &str) -> Vec<String> {
    pin_value(key)
        .map(|raw| {
            raw.trim_matches(|c| c == '[' || c == ']')
                .split(',')
                .map(|item| item.trim().trim_matches('"').to_owned())
                .filter(|item| !item.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// `x.y.z` as a comparable triple.
fn version_parts(version: &str) -> Vec<u32> {
    version
        .split('.')
        .map(|part| {
            part.parse()
                .unwrap_or_else(|_| panic!("`{version}` is not a numeric Rust version"))
        })
        .collect()
}

/// The jobs of a workflow, as a map of job name to the lines of its body.
///
/// A job is a two-space-indented key under the top-level `jobs:`. That is
/// enough structure for the questions below, and reading the file as text
/// means the test needs no YAML dependency in a crate that otherwise has none.
fn jobs(workflow: &str) -> BTreeMap<String, Vec<String>> {
    let text = read(workflow);
    let mut jobs = BTreeMap::new();
    let mut current: Option<(String, Vec<String>)> = None;
    let mut in_jobs = false;

    for line in text.lines() {
        if !in_jobs {
            in_jobs = line.trim_end() == "jobs:";
            continue;
        }
        // A new top-level key ends the `jobs:` block.
        if !line.starts_with(char::is_whitespace) && !line.trim().is_empty() {
            break;
        }
        let is_job_header = line.starts_with("  ")
            && !line.starts_with("   ")
            && line.trim_end().ends_with(':')
            && !line.trim_start().starts_with('#');
        if is_job_header {
            if let Some((name, body)) = current.take() {
                jobs.insert(name, body);
            }
            let name = line.trim().trim_end_matches(':').to_owned();
            current = Some((name, Vec::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push(line.to_owned());
        }
    }
    if let Some((name, body)) = current.take() {
        jobs.insert(name, body);
    }

    assert!(
        !jobs.is_empty(),
        "{workflow}: no jobs were found, so the parsing below proves nothing"
    );
    jobs
}

/// The value of every `uses:` in these lines.
fn uses(lines: &[String]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let line = line.strip_prefix("- ").unwrap_or(line);
            line.strip_prefix("uses:").map(|v| v.trim().to_owned())
        })
        .collect()
}

/// Whether these lines invoke cargo.
fn runs_cargo(lines: &[String]) -> bool {
    lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.starts_with('#'))
        .any(|line| line.contains("cargo "))
}

/// The pin must name an exact release. `stable`, or a two-component `1.98`,
/// would leave the compiler free to change under a commit that did not.
#[test]
fn the_pin_names_an_exact_release() {
    let channel = pin_value("channel")
        .map(|v| v.trim_matches('"').to_owned())
        .expect("rust-toolchain.toml declares no [toolchain] channel");

    let parts = channel.split('.').count();
    assert_eq!(
        parts, 3,
        "rust-toolchain.toml pins `{channel}`, which is not an exact release. \
         A floating channel is what this pin exists to remove: `-D warnings` \
         turns a lint that is new in a release into a build failure on a commit \
         that did not change."
    );
    version_parts(&channel);
}

/// The components and target CI relies on belong to the pin, so that CI and a
/// contributor install the same thing. When clippy came from a job's
/// `components:` input instead, the job could lint with a toolchain no
/// contributor had.
#[test]
fn the_pin_carries_what_ci_needs() {
    let components = pin_list("components");
    for required in ["clippy", "rustfmt"] {
        assert!(
            components.iter().any(|c| c == required),
            "rust-toolchain.toml does not pin `{required}`, so CI would install it \
             separately and could lint with a toolchain contributors do not have. \
             Pinned components: {components:?}"
        );
    }

    let targets = pin_list("targets");
    assert!(
        targets.iter().any(|t| t == "wasm32-wasip2"),
        "rust-toolchain.toml does not pin `wasm32-wasip2`. Components are built for \
         that target, and a missing target makes the Wasm fixtures unbuildable. \
         Pinned targets: {targets:?}"
    );
}

/// `WORKFLOWS` must list every workflow, or the assertions that iterate it
/// silently stop covering a new one.
#[test]
fn every_workflow_is_covered() {
    let on_disk = workflow_files();
    let listed: Vec<String> = WORKFLOWS.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(
        on_disk, listed,
        "the workflows on disk and the ones this test checks have diverged. \
         Add the new workflow to `WORKFLOWS`, and make sure it installs its \
         toolchain through `{TOOLCHAIN_ACTION}`."
    );
}

/// No job may install a toolchain by itself. `dtolnay/rust-toolchain@stable`
/// floats, and a single job using it is enough to put CI back where it was.
#[test]
fn no_workflow_installs_its_own_toolchain() {
    for workflow in WORKFLOWS {
        for (job, lines) in jobs(workflow) {
            for used in uses(&lines) {
                assert!(
                    !used.starts_with("dtolnay/rust-toolchain"),
                    "{workflow}: job `{job}` installs `{used}` directly. That channel floats, \
                     so a Rust release can turn this job red with no change to the repository. \
                     Use `{TOOLCHAIN_ACTION}` instead, which reads rust-toolchain.toml; pass \
                     `toolchain:` to it if the job genuinely needs another version."
                );
            }
        }
    }
}

/// A job that runs cargo without installing a toolchain gets the runner's
/// preinstalled one, which floats just as `@stable` did.
#[test]
fn every_job_that_runs_cargo_installs_the_pinned_toolchain() {
    let mut checked = 0;
    for workflow in WORKFLOWS {
        for (job, lines) in jobs(workflow) {
            if !runs_cargo(&lines) {
                continue;
            }
            checked += 1;
            assert!(
                uses(&lines).iter().any(|u| u == TOOLCHAIN_ACTION),
                "{workflow}: job `{job}` runs cargo but does not install a toolchain through \
                 `{TOOLCHAIN_ACTION}`. It would use whichever Rust the runner image ships, \
                 which changes without notice."
            );
        }
    }
    assert!(
        checked >= 8,
        "only {checked} cargo-running jobs were found, which is fewer than this repository \
         has — the job parsing is not seeing what it should"
    );
}

/// The two jobs that deliberately use another version must say so explicitly.
/// `rust-toolchain.toml` is in the checkout and outranks the installed
/// default, so without an override the MSRV job would re-test the pin and
/// report a pass that proved nothing about the MSRV.
#[test]
fn jobs_that_need_another_version_override_the_pin() {
    let ci = jobs(".github/workflows/ci.yml");

    let msrv = ci.get("msrv").expect("ci.yml has no `msrv` job");
    let msrv_body = msrv.join("\n");
    assert!(
        msrv_body.contains("toolchain: ${{ env.MSRV }}"),
        "ci.yml: the `msrv` job does not override the pin with `toolchain: ${{{{ env.MSRV }}}}`. \
         rust-toolchain.toml would win, and the job would re-test the pinned toolchain while \
         still reporting an MSRV pass."
    );

    let future = ci
        .get("future-rust")
        .expect("ci.yml has no `future-rust` job — the early warning for the next release");
    let future_body = future.join("\n");
    assert!(
        future_body.contains("toolchain: ${{ matrix.channel }}"),
        "ci.yml: the `future-rust` job does not override the pin, so it would check the pinned \
         toolchain twice and warn about nothing."
    );
    assert!(
        future_body.contains("continue-on-error: true"),
        "ci.yml: the `future-rust` job is not `continue-on-error: true`. It tracks floating \
         channels, so allowing it to block a merge would make a Rust release able to stop work \
         again — the exact failure the pin removes."
    );
    assert!(
        future_body.contains("clippy"),
        "ci.yml: the `future-rust` job does not run clippy, which is what a new release breaks"
    );
}

/// The MSRV CI enforces and the MSRV the manifests advertise must be the same
/// number. They were not: `CONTRIBUTING.md` claimed 1.78 while `Cargo.toml`
/// said 1.91.
#[test]
fn the_enforced_msrv_matches_what_the_workspace_claims() {
    let ci = read(".github/workflows/ci.yml");
    let enforced = ci
        .lines()
        .find_map(|line| line.trim().strip_prefix("MSRV:"))
        .map(|v| v.trim().trim_matches('"').to_owned())
        .expect("ci.yml declares no MSRV");

    let root = read("Cargo.toml");
    let claimed = root
        .lines()
        .find_map(|line| line.trim().strip_prefix("rust-version ="))
        .map(|v| v.trim().trim_matches('"').to_owned())
        .expect("Cargo.toml declares no [workspace.package] rust-version");

    assert!(
        enforced == claimed || enforced.starts_with(&format!("{claimed}.")),
        "ci.yml enforces MSRV {enforced} but Cargo.toml claims {claimed}. One of them is \
         telling users something CI does not prove."
    );
    version_parts(&enforced);
}

/// A crate that spells its own `rust-version` instead of inheriting it can
/// drift from the workspace, and then one crate advertises an MSRV CI never
/// checks.
#[test]
fn no_crate_advertises_a_different_msrv() {
    let root = read("Cargo.toml");
    let workspace = root
        .lines()
        .find_map(|line| line.trim().strip_prefix("rust-version ="))
        .map(|v| v.trim().trim_matches('"').to_owned())
        .expect("Cargo.toml declares no [workspace.package] rust-version");

    let crates_dir = repo_root().join("crates");
    let mut inspected = 0;
    for entry in std::fs::read_dir(&crates_dir).expect("read crates/") {
        let manifest = entry.expect("dir entry").path().join("Cargo.toml");
        if !manifest.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&manifest).expect("read crate manifest");
        inspected += 1;
        for line in text.lines() {
            let line = line.trim();
            if let Some(value) = line.strip_prefix("rust-version =") {
                let declared = value.trim().trim_matches('"');
                assert_eq!(
                    declared,
                    workspace,
                    "{} advertises rust-version {declared} while the workspace claims {workspace}. \
                     Use `rust-version.workspace = true` so there is one answer.",
                    manifest.display()
                );
            }
        }
    }
    assert!(
        inspected >= 10,
        "only {inspected} crate manifests were inspected, which is fewer than this workspace has"
    );
}

/// Pinning to a release older than the MSRV would mean CI never builds with
/// anything newer than the floor, which makes the MSRV job meaningless.
#[test]
fn the_pin_is_at_least_the_msrv() {
    let channel = pin_value("channel")
        .map(|v| v.trim_matches('"').to_owned())
        .expect("no pinned channel");
    let ci = read(".github/workflows/ci.yml");
    let msrv = ci
        .lines()
        .find_map(|line| line.trim().strip_prefix("MSRV:"))
        .map(|v| v.trim().trim_matches('"').to_owned())
        .expect("ci.yml declares no MSRV");

    assert!(
        version_parts(&channel) >= version_parts(&msrv),
        "rust-toolchain.toml pins {channel}, which is older than the MSRV {msrv}"
    );
}
