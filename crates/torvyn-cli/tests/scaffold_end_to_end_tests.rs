//! End-to-end test for the path a new user actually takes.
//!
//! `torvyn init` prints three next steps. This runs all of them, on a project
//! it scaffolds from scratch, and asserts the pipeline produces the output the
//! template promises.
//!
//! It exists because every one of those steps used to fail. `torvyn build` was
//! advertised in seventeen places and did not exist; a flow node naming a
//! component never resolved to an artifact, so `run` reported "unsupported
//! component reference scheme" naming the component as though it were a
//! malformed URI; the scaffolded WIT had drifted from the contract crate until
//! its `data-source` world no longer exported `lifecycle`, which made the host
//! refuse every generated source. `first_ten_minutes_tests.rs` covers
//! init → check → doctor → pack and stops immediately before the steps that
//! were broken.
//!
//! It now continues past `run` into the packaging path — `pack`, `inspect`,
//! `publish` — which had the same defect in a different place: `pack` wrote
//! 57 bytes of JSON with a `.tar` extension and reported success, `inspect`
//! reported every component as having no exports and no imports, and `publish`
//! printed a `sha256:` digest computed by hashing the artifact's *path*.
//!
//! Requires the component toolchain (`cargo component`, `wasm32-wasip2`),
//! which is why it is behind the `scaffold-e2e` feature rather than in the
//! default test set.

#![cfg(feature = "scaffold-e2e")]

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

/// Building three Wasm components from a cold cargo cache is slow.
const BUILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(900);

#[test]
fn scaffolded_pipeline_builds_and_runs() {
    let workspace = TempDir::new().expect("temp workspace");

    // 1. Scaffold, exactly as the README's quick start does.
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "my-pipeline", "--template", "full-pipeline"])
        .current_dir(workspace.path())
        .assert()
        .success();

    let project = workspace.path().join("my-pipeline");

    // 2. `torvyn check` must actually read the project's contracts. It used to
    //    look only at `<project>/wit`, miss the per-component directories a
    //    multi-component project uses, and report "0 file(s)" as a pass.
    let check = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["check"])
        .current_dir(&project)
        .assert()
        .success();
    let check_output = String::from_utf8_lossy(&check.get_output().stderr).into_owned();
    let parsed = wit_files_reported(&check_output)
        .unwrap_or_else(|| panic!("check did not report a WIT file count:\n{check_output}"));
    assert!(
        parsed > 0,
        "check reported {parsed} WIT files for a project that ships contracts for three \
         components:\n{check_output}"
    );

    // 3. `torvyn build` — the command `init` tells the user to run.
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["build"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    // Artifacts land where `run` looks for them. This is the contract between
    // the two commands; if it drifts, the pipeline stops resolving.
    for component in ["source", "transform", "sink"] {
        let artifact = project
            .join(".torvyn/build")
            .join(format!("{component}.wasm"));
        assert!(
            artifact.is_file(),
            "torvyn build did not produce {}",
            artifact.display()
        );
    }

    // 4. `torvyn run` — resolves each node's component name to its artifact,
    //    instantiates all three, and drives the pipeline to completion.
    let run = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&run.get_output().stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.get_output().stderr).into_owned();

    // The template's transform uppercases what the source emits, and the sink
    // prints it — which also proves the sink's `stdio:stdout` capability grant
    // reached the sandbox. A component that prints without the grant produces
    // no output at all.
    assert!(
        stdout.contains("HELLO, TORVYN!"),
        "the pipeline produced no transformed output.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // And the run must be clean: a pipeline that errors on every element still
    // "succeeds" as a process.
    assert!(
        stderr.contains("Errors:  0") || stderr.contains("Errors: 0"),
        "the run reported errors.\nstderr:\n{stderr}"
    );

    // The summary counts each element once. It used to count invocations —
    // three per element here, plus the source's final empty pull — and report
    // 3 001 elements, and three times the throughput, for 1 000.
    let printed = stdout
        .lines()
        .filter(|line| line.contains("HELLO, TORVYN!"))
        .count() as u64;
    assert_eq!(
        reported_counts(&project),
        (printed, printed),
        "the summary must report each of the {printed} elements once, entering and delivered"
    );

    // 4b. `torvyn bench` reports what it measured, under the names the
    //     manifest uses, and nothing it did not measure.
    let bench = Command::cargo_bin("torvyn")
        .unwrap()
        .args([
            "--format",
            "json",
            "bench",
            "--warmup",
            "0s",
            "--duration",
            "1s",
        ])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();
    let report = json_document(&String::from_utf8_lossy(&bench.get_output().stdout));
    let data = &report["data"];
    assert!(
        data["throughput"]["elements_per_sec"].as_f64().unwrap() > 0.0,
        "{data}"
    );
    let mut components: Vec<&str> = data["per_component"]
        .as_array()
        .expect("per-component rows")
        .iter()
        .map(|row| row["component"].as_str().unwrap())
        .collect();
    components.sort_unstable();
    assert_eq!(components, ["sink", "source", "transform"], "{data}");
    assert!(
        data["resources"]["buffer_allocs"].as_u64().unwrap() > 0,
        "{data}"
    );
    let reuse = data["resources"]["pool_reuse_pct"]
        .as_f64()
        .expect("a reuse rate");
    assert!((0.0..=100.0).contains(&reuse), "{data}");
    let queues: Vec<(&str, &str, u64)> = data["scheduling"]["queues"]
        .as_array()
        .expect("queue rows")
        .iter()
        .map(|q| {
            (
                q["from"].as_str().unwrap(),
                q["to"].as_str().unwrap(),
                q["capacity"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        queues,
        [("source", "transform", 64), ("transform", "sink", 64)],
        "{data}"
    );
    for unmeasured in ["peak_memory_bytes", "total_wakeups"] {
        assert!(
            !data.to_string().contains(unmeasured),
            "bench reports {unmeasured}, which nothing measures: {data}"
        );
    }

    // 5. `torvyn pack` — one artifact per declared component, each a real
    //    gzipped tar rather than a JSON stub with a `.tar` extension.
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["pack"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    let artifacts_dir = project.join(".torvyn/artifacts");
    for component in ["source", "transform", "sink"] {
        let artifact = artifacts_dir.join(format!("{component}-0.1.0.torvyn"));
        assert!(
            artifact.is_file(),
            "torvyn pack did not produce {}",
            artifact.display()
        );

        // A gzip member starts with 0x1f 0x8b. The stub that used to be written
        // here began with `{`, and `tar -tf` called it an unrecognized format.
        let head = std::fs::read(&artifact).expect("read artifact");
        assert_eq!(
            &head[..2],
            &[0x1f, 0x8b],
            "{} is not gzip-compressed",
            artifact.display()
        );

        // The Wasm binary alone is ~80 KiB, so anything near-empty means the
        // artifact does not carry what it claims to.
        assert!(
            head.len() > 4096,
            "{} is {} bytes — too small to contain a component",
            artifact.display(),
            head.len()
        );
    }

    // 6. `torvyn inspect` — the artifact must round-trip, and the interfaces
    //    must come from the binary. Every component reported `exports: []`
    //    and `imports: []` before, which for a contract-first runtime is the
    //    one thing inspection exists to show.
    let inspect = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["inspect", ".torvyn/artifacts/source-0.1.0.torvyn"])
        .current_dir(&project)
        .assert()
        .success();
    let inspected = String::from_utf8_lossy(&inspect.get_output().stderr).into_owned();

    // A source exports the `source` interface and the `lifecycle` the host
    // requires of it, and imports the contract's shared `types`.
    for expected in [
        "torvyn:streaming/source",
        "torvyn:streaming/lifecycle",
        "torvyn:streaming/types",
    ] {
        assert!(
            inspected.contains(expected),
            "inspect did not report {expected}:\n{inspected}"
        );
    }
    assert!(
        inspected.contains("Exports:") && inspected.contains("Imports:"),
        "inspect reported no interfaces at all:\n{inspected}"
    );

    // 7. `torvyn publish` to a local registry, then verify the digest it
    //    printed is the artifact's real SHA-256 rather than a hash of its path.
    let publish = Command::cargo_bin("torvyn")
        .unwrap()
        .args([
            "publish",
            "--artifact",
            ".torvyn/artifacts/source-0.1.0.torvyn",
        ])
        .current_dir(&project)
        .assert()
        .success();
    let published = String::from_utf8_lossy(&publish.get_output().stderr).into_owned();

    let digest = digest_reported(&published)
        .unwrap_or_else(|| panic!("publish reported no digest:\n{published}"));
    let expected = sha256_hex(&std::fs::read(artifacts_dir.join("source-0.1.0.torvyn")).unwrap());
    assert_eq!(
        digest, expected,
        "publish reported a digest that is not the artifact's SHA-256:\n{published}"
    );

    // The copy in the registry must be byte-identical to what was published.
    let registered = project.join(".torvyn/registry/source-0.1.0.torvyn");
    assert!(
        registered.is_file(),
        "publish did not copy the artifact into the local registry"
    );
    assert_eq!(
        sha256_hex(&std::fs::read(&registered).unwrap()),
        expected,
        "the registry copy does not match the artifact that was published"
    );
}

/// Every template that scaffolds a flow must survive its own printed next
/// steps: `check`, then `build`, then `run`.
///
/// `full-pipeline` is covered above in more depth. This covers the templates
/// that scaffold the component the user is building at the project root, with
/// example components filling the ends of the pipeline it lacks — the shape
/// that made `torvyn run` fail with "No flow defined in manifest" for seven of
/// the eight templates that once shipped.
///
/// Nothing here was reachable by any test before, and all three templates were
/// broken in a different way each: the `source` and `sink` templates imported
/// `LifecycleGuest` and never implemented it, and the `transform` template's
/// pass-through body returned the borrowed input where the contract requires
/// an owned `OutputElement`. All three failed to compile.
#[test]
fn every_scaffolded_template_builds_and_runs() {
    for template in ["source", "sink", "transform"] {
        let workspace = TempDir::new().expect("temp workspace");
        let name = format!("p-{template}");

        Command::cargo_bin("torvyn")
            .unwrap()
            .args(["init", &name, "--template", template])
            .current_dir(workspace.path())
            .assert()
            .success();

        let project = workspace.path().join(&name);

        Command::cargo_bin("torvyn")
            .unwrap()
            .args(["check"])
            .current_dir(&project)
            .assert()
            .success();

        Command::cargo_bin("torvyn")
            .unwrap()
            .args(["build"])
            .current_dir(&project)
            .timeout(BUILD_TIMEOUT)
            .assert()
            .success();

        // Every component the manifest declares must land where `run` looks.
        let manifest = std::fs::read_to_string(project.join("Torvyn.toml")).expect("read manifest");
        let declared = declared_components(&manifest);
        assert!(
            declared.len() >= 2,
            "{template} scaffolds {declared:?}; a pipeline needs a source and a sink"
        );
        for component in &declared {
            let artifact = project
                .join(".torvyn/build")
                .join(format!("{component}.wasm"));
            assert!(
                artifact.is_file(),
                "{template}: torvyn build did not produce {}",
                artifact.display()
            );
        }

        let run = Command::cargo_bin("torvyn")
            .unwrap()
            .args(["run"])
            .current_dir(&project)
            .timeout(BUILD_TIMEOUT)
            .assert()
            .success();

        let stdout = String::from_utf8_lossy(&run.get_output().stdout).into_owned();
        let stderr = String::from_utf8_lossy(&run.get_output().stderr).into_owned();

        // The example source emits numbered greetings and the sink prints
        // them, which also proves the sink's `stdio:stdout` grant reached the
        // sandbox — a component that prints without it produces nothing.
        assert!(
            stdout.contains("Hello, Torvyn!"),
            "{template}: the pipeline produced no output.\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("Errors:  0") || stderr.contains("Errors: 0"),
            "{template}: the run reported errors.\nstderr:\n{stderr}"
        );
    }
}

/// The `[[component]]` names a manifest declares, in order.
fn declared_components(manifest: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_component = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_component = line == "[[component]]";
            continue;
        }
        if in_component {
            if let Some(value) = line.strip_prefix("name") {
                if let Some(name) = value.split('=').nth(1) {
                    names.push(name.trim().trim_matches('"').to_owned());
                    in_component = false;
                }
            }
        }
    }
    names
}

/// A pipeline whose component fails must say so, name the component, and exit
/// non-zero.
///
/// This is the case the runtime handled worst. A component returning an error
/// aborted the flow, the sink printed nothing, and `torvyn run` exited 0 with a
/// summary whose only hint was `Errors: 1` between throughput and peak memory.
/// The diagnosis existed the whole time — the driver logs it, and the reactor
/// records the component and the error in the flow's cancellation reason — but
/// the CLI installs no log subscriber, the reactor deleted the reason when it
/// reaped the flow, and `run` never asked.
#[test]
fn a_failing_pipeline_reports_which_component_failed() {
    let workspace = TempDir::new().expect("temp workspace");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "failing", "--template", "transform"])
        .current_dir(workspace.path())
        .assert()
        .success();

    let project = workspace.path().join("failing");

    // Make the transform reject every element with a *non-fatal* error, which
    // is the variant the documentation is most explicit about.
    let lib_rs = project.join("src/lib.rs");
    let source = std::fs::read_to_string(&lib_rs).expect("read lib.rs");
    let marker = "        let data = input.payload.read_all();";
    assert!(
        source.contains(marker),
        "the transform template no longer reads its payload the way this test patches:\n{source}"
    );
    std::fs::write(
        &lib_rs,
        source.replacen(
            marker,
            "        return Err(ProcessError::InvalidInput(format!(\n\
             \x20           \"payload rejected by test at sequence {}\",\n\
             \x20           input.meta.sequence\n\
             \x20       )));\n\
             \x20       #[allow(unreachable_code)]\n\
             \x20       let data = input.payload.read_all();",
            1,
        ),
    )
    .expect("write lib.rs");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["build"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    let run = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        // Exit code first: a pipeline that produced nothing must not report
        // success, whatever it printed.
        .failure();

    let stdout = String::from_utf8_lossy(&run.get_output().stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.get_output().stderr).into_owned();

    assert!(
        !stdout.contains("Hello, Torvyn!"),
        "the transform rejected every element, so the sink should have printed \
         nothing:\n{stdout}"
    );

    // The summary still renders — how far the flow got is the first thing
    // worth knowing — and it now says the flow failed.
    assert!(
        stderr.contains("Flow state") && stderr.contains("Failed"),
        "the summary does not report the terminal state:\n{stderr}"
    );

    // And the failure names the flow, the node the manifest declares, the
    // error's category, and the message the component returned — rather than
    // the bare count that used to be the only signal. The flow is `main`; the
    // project is `failing`.
    for expected in [
        "flow \"main\" failed",
        "component \"transform\"",
        "invalid input",
        "payload rejected by test",
    ] {
        assert!(
            stderr.contains(expected),
            "the failure does not mention {expected:?}:\n{stderr}"
        );
    }
}

/// The machine-readable output must carry the same verdict, as one document.
///
/// A JSON consumer has no error line to read, so `success` and the `failure`
/// object are how the failure reaches it — and two JSON values on stdout would
/// break the parse.
#[test]
fn a_failing_pipeline_reports_failure_in_json() {
    let workspace = TempDir::new().expect("temp workspace");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "failing-json", "--template", "transform"])
        .current_dir(workspace.path())
        .assert()
        .success();

    let project = workspace.path().join("failing-json");
    let lib_rs = project.join("src/lib.rs");
    let source = std::fs::read_to_string(&lib_rs).expect("read lib.rs");
    std::fs::write(
        &lib_rs,
        source.replacen(
            "        let data = input.payload.read_all();",
            "        return Err(ProcessError::Fatal(format!(\n\
             \x20           \"unrecoverable at sequence {}\",\n\
             \x20           input.meta.sequence\n\
             \x20       )));\n\
             \x20       #[allow(unreachable_code)]\n\
             \x20       let data = input.payload.read_all();",
            1,
        ),
    )
    .expect("write lib.rs");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["build"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    let output = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["--format", "json", "run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .output()
        .expect("run");

    assert!(!output.status.success(), "a failed flow must exit non-zero");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("stdout is not a single JSON document ({e}):\n{stdout}"));

    assert_eq!(parsed["success"], serde_json::Value::Bool(false));
    assert_eq!(parsed["data"]["flow_state"], "Failed");
    assert_eq!(parsed["data"]["failed"], serde_json::Value::Bool(true));

    let detail = parsed["failure"]["detail"]
        .as_str()
        .expect("the failure must carry a detail");
    assert!(detail.contains("transform"), "{detail}");
    assert!(detail.contains("unrecoverable"), "{detail}");

    // The reason is carried structurally too, so a consumer need not parse
    // the sentence.
    assert!(parsed["data"]["flow_stopped_because"].is_string());
}

/// A sink is told when its stream is over — once, after the last element — so
/// that it can flush what it buffered, and every component is then torn down.
/// A sink that cannot flush fails the run, naming itself.
///
/// The runtime used to call neither `complete` nor `teardown`. A sink that
/// buffered its output lost whatever it had not yet written, and the run still
/// reported `Completed`.
///
/// The scaffolded sink is patched to print a marker from each, and to refuse
/// to flush when its node is configured with `fail-complete` — so one build
/// serves both runs, and only the manifest changes between them.
#[test]
fn a_sink_is_completed_then_torn_down_and_a_failed_flush_fails_the_run() {
    let workspace = TempDir::new().expect("temp workspace");
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "ending", "--template", "full-pipeline"])
        .current_dir(workspace.path())
        .assert()
        .success();
    let project = workspace.path().join("ending");

    let lib_rs = project.join("components/sink/src/lib.rs");
    let source = std::fs::read_to_string(&lib_rs).expect("read the sink");
    let declaration = "struct Sink;";
    let lifecycle = "    fn init(_config: String) -> Result<(), ProcessError> {\n\
                     \x20       Ok(())\n\
                     \x20   }\n\
                     \n\
                     \x20   fn teardown() {}";
    let complete = "    fn complete() -> Result<(), ProcessError> {";
    for marker in [declaration, lifecycle, complete] {
        assert_eq!(
            source.matches(marker).count(),
            1,
            "the sink template no longer contains what this test patches ({marker:?}):\n{source}"
        );
    }
    let patched = source
        .replacen(
            declaration,
            "static FAIL_COMPLETE: std::sync::atomic::AtomicBool =\n\
             \x20   std::sync::atomic::AtomicBool::new(false);\n\
             \n\
             struct Sink;",
            1,
        )
        .replacen(
            lifecycle,
            "    fn init(config: String) -> Result<(), ProcessError> {\n\
             \x20       FAIL_COMPLETE.store(\n\
             \x20           config == \"fail-complete\",\n\
             \x20           std::sync::atomic::Ordering::Relaxed,\n\
             \x20       );\n\
             \x20       Ok(())\n\
             \x20   }\n\
             \n\
             \x20   fn teardown() {\n\
             \x20       println!(\"[test] teardown\");\n\
             \x20   }",
            1,
        )
        .replacen(
            complete,
            "    fn complete() -> Result<(), ProcessError> {\n\
             \x20       println!(\"[test] complete\");\n\
             \x20       if FAIL_COMPLETE.load(std::sync::atomic::Ordering::Relaxed) {\n\
             \x20           return Err(ProcessError::Internal(\"flush refused by test\".into()));\n\
             \x20       }",
            1,
        );
    std::fs::write(&lib_rs, patched).expect("write the sink");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["build"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    // A flow that runs to completion: the sink prints every element, then is
    // completed, then torn down — each exactly once, in that order.
    let run = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&run.get_output().stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.get_output().stderr).into_owned();
    assert!(
        stderr.contains("Completed")
            && (stderr.contains("Errors:  0") || stderr.contains("Errors: 0")),
        "the run did not complete cleanly:\n{stderr}"
    );
    let elements = stdout
        .lines()
        .filter(|line| line.contains("HELLO, TORVYN!"))
        .count();
    assert!(elements > 0, "the sink printed no elements:\n{stdout}");
    let markers: Vec<&str> = stdout
        .lines()
        .skip_while(|line| !line.starts_with("[test]"))
        .collect();
    assert_eq!(
        markers,
        ["[test] complete", "[test] teardown"],
        "the sink must be completed after its last element, then torn down:\n{stdout}"
    );

    // The same pipeline with a sink that cannot flush. Everything was
    // delivered, but the stream did not end well, and the run must say so.
    let manifest_path = project.join("Torvyn.toml");
    let manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");
    let sink_node =
        "[flow.main.nodes.sink]\ncomponent = \"sink\"\ninterface = \"torvyn:streaming/sink\"";
    assert!(
        manifest.contains(sink_node),
        "the template no longer declares its sink the way this test edits:\n{manifest}"
    );
    std::fs::write(
        &manifest_path,
        manifest.replacen(
            sink_node,
            &format!("{sink_node}\nconfig = \"fail-complete\""),
            1,
        ),
    )
    .expect("write manifest");

    let run = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .failure();
    let stdout = String::from_utf8_lossy(&run.get_output().stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.get_output().stderr).into_owned();
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.contains("HELLO, TORVYN!"))
            .count(),
        elements,
        "every element is still delivered before the sink is completed:\n{stdout}"
    );
    let markers: Vec<&str> = stdout
        .lines()
        .skip_while(|line| !line.starts_with("[test]"))
        .collect();
    assert_eq!(
        markers,
        ["[test] complete", "[test] teardown"],
        "a sink that failed to flush is still torn down:\n{stdout}"
    );
    for expected in [
        "Failed",
        "flow \"main\" failed",
        "component \"sink\"",
        "flush refused by test",
    ] {
        assert!(
            stderr.contains(expected),
            "the failure does not mention {expected:?}:\n{stderr}"
        );
    }
}

/// A pipeline whose source never finishes ends only by being stopped, and
/// stopping it must do what finishing does: deliver what is in flight, let the
/// sink flush, and report a sink that could not.
///
/// None of that was so. `run` asked how the flow had ended just before it
/// stopped it, so it always answered `Instantiated` and exited 0, and a sink
/// that then failed to flush was reported as a success. SIGTERM, which the
/// deployment guide says drains the flow, killed the process with nothing
/// flushed. And Ctrl+C exited 0, where the CLI reference says 130.
///
/// The scaffolded source is patched never to finish, and the sink to hold what
/// it receives until it is completed and then to flush it: at once, slowly, or
/// not at all, as its node is configured. One build serves every case, and
/// each has a manifest of its own.
#[cfg(unix)]
#[test]
fn an_endless_pipeline_is_drained_when_stopped_and_reports_how_that_went() {
    let workspace = TempDir::new().expect("temp workspace");
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "endless", "--template", "full-pipeline"])
        .current_dir(workspace.path())
        .assert()
        .success();
    let project = workspace.path().join("endless");

    patch(
        &project.join("components/source/src/lib.rs"),
        &[("if count > 1000 {", "if count == u64::MAX {")],
    );
    patch(
        &project.join("components/sink/src/lib.rs"),
        &[
            (
                "struct Sink;",
                "static FLUSH: std::sync::OnceLock<String> = std::sync::OnceLock::new();\n\
                 static HELD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);\n\
                 \n\
                 struct Sink;",
            ),
            (
                "    fn init(_config: String) -> Result<(), ProcessError> {",
                "    fn init(config: String) -> Result<(), ProcessError> {\n\
                 \x20       let _ = FLUSH.set(config);",
            ),
            (
                "        println!(\"{text}\");",
                "        assert!(!text.is_empty());\n\
                 \x20       if HELD.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 100 {\n\
                 \x20           println!(\"[test] streaming\");\n\
                 \x20       }",
            ),
            (
                "    fn complete() -> Result<(), ProcessError> {",
                "    fn complete() -> Result<(), ProcessError> {\n\
                 \x20       println!(\"[test] flushing\");\n\
                 \x20       match FLUSH.get().map(String::as_str) {\n\
                 \x20           Some(\"fails\") => return Err(ProcessError::Internal(\"disk full\".into())),\n\
                 \x20           Some(\"slow\") => std::thread::sleep(std::time::Duration::from_secs(4)),\n\
                 \x20           _ => {}\n\
                 \x20       }\n\
                 \x20       let held = HELD.load(std::sync::atomic::Ordering::Relaxed);\n\
                 \x20       println!(\"[test] flushed {held}\");",
            ),
        ],
    );
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["build"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    let manifest = std::fs::read_to_string(project.join("Torvyn.toml")).expect("read manifest");
    let sink_node =
        "[flow.main.nodes.sink]\ncomponent = \"sink\"\ninterface = \"torvyn:streaming/sink\"";
    assert_eq!(
        manifest.matches(sink_node).count(),
        1,
        "the template no longer declares its sink the way this test edits:\n{manifest}"
    );
    for flush in ["fails", "slow"] {
        std::fs::write(
            project.join(format!("{flush}.toml")),
            manifest.replacen(sink_node, &format!("{sink_node}\nconfig = \"{flush}\""), 1),
        )
        .expect("write manifest");
    }
    const FLUSHES: &str = "Torvyn.toml";
    const FAILS: &str = "fails.toml";
    const SLOW: &str = "slow.toml";

    // Each case waits on a pipeline of its own, so they are run together.
    std::thread::scope(|cases| {
        // Stopped by its time limit, a run did what it was asked to. Every
        // element the source produced reached the sink, which flushed them.
        cases.spawn(|| {
            let run = Stopped::run(
                &project,
                &[
                    "--format",
                    "json",
                    "run",
                    "--manifest",
                    FLUSHES,
                    "--timeout",
                    "1s",
                ],
                &[],
            );
            run.drained_with("timeout");
            assert_eq!(run.code, Some(0), "{run:?}");
        });
        // So did one that a service manager stopped.
        cases.spawn(|| {
            let run = Stopped::run(
                &project,
                &["--format", "json", "run", "--manifest", FLUSHES],
                &[("[test] streaming", "TERM")],
            );
            run.drained_with("sigterm");
            assert_eq!(run.code, Some(0), "{run:?}");
        });
        // Ctrl+C drains it just the same, and exits as an interrupted command
        // does, so that a script does not carry on after it.
        cases.spawn(|| {
            let run = Stopped::run(
                &project,
                &["--format", "json", "run", "--manifest", FLUSHES],
                &[("[test] streaming", "INT")],
            );
            run.drained_with("sigint");
            assert_eq!(run.code, Some(130), "{run:?}");
        });
        cases.spawn(|| {
            let run = Stopped::run(
                &project,
                &["run", "--manifest", FLUSHES],
                &[("[test] streaming", "INT")],
            );
            assert_eq!(run.code, Some(130), "{run:?}");
            for expected in [
                "Flow state:  Cancelled",
                "Stopped by:  Ctrl+C",
                "Errors:  0",
            ] {
                assert!(run.stderr.contains(expected), "no {expected:?}: {run:?}");
            }
            assert!(!run.stderr.contains("error:"), "{run:?}");
        });

        // However it is stopped, a sink that cannot flush fails the run.
        for (args, signals) in [
            (&["--timeout", "1s"][..], &[][..]),
            (&[], &[("[test] streaming", "INT")]),
            (&[], &[("[test] streaming", "TERM")]),
        ] {
            let project = &project;
            cases.spawn(move || {
                let run = Stopped::run(
                    project,
                    &[&["run", "--manifest", FAILS], args].concat(),
                    signals,
                );
                assert_eq!(run.code, Some(1), "{run:?}");
                for expected in [
                    "Flow state:  Failed",
                    "flow \"main\" failed",
                    "component \"sink\"",
                    "disk full",
                ] {
                    assert!(run.stderr.contains(expected), "no {expected:?}: {run:?}");
                }
            });
        }
        cases.spawn(|| {
            let run = Stopped::run(
                &project,
                &[
                    "--format",
                    "json",
                    "run",
                    "--manifest",
                    FAILS,
                    "--timeout",
                    "1s",
                ],
                &[],
            );
            assert_eq!(run.code, Some(1), "{run:?}");
            let report = json_document(&run.stdout);
            assert_eq!(report["success"], false, "{report}");
            assert_eq!(report["data"]["flow_state"], "Failed", "{report}");
            assert_eq!(report["data"]["stopped_by"], "timeout", "{report}");
            let detail = report["failure"]["detail"].as_str().unwrap_or_default();
            assert!(detail.contains("disk full"), "{report}");
        });
        // A benchmark stops the flow too, once it has measured it.
        cases.spawn(|| {
            let bench = Stopped::run(
                &project,
                &[
                    "bench",
                    "--manifest",
                    FAILS,
                    "--warmup",
                    "0s",
                    "--duration",
                    "1s",
                ],
                &[],
            );
            assert_eq!(bench.code, Some(1), "{bench:?}");
            for expected in ["component \"sink\"", "disk full", "failed afterwards"] {
                assert!(
                    bench.stderr.contains(expected),
                    "no {expected:?}: {bench:?}"
                );
            }
        });

        // The time a sink takes to flush is not time the flow was streaming.
        cases.spawn(|| {
            let run = Stopped::run(
                &project,
                &[
                    "--format",
                    "json",
                    "run",
                    "--manifest",
                    SLOW,
                    "--timeout",
                    "1s",
                ],
                &[],
            );
            run.drained_with("timeout");
            assert_eq!(run.code, Some(0), "{run:?}");
            let duration = json_document(&run.stdout)["data"]["duration_secs"]
                .as_f64()
                .expect("a duration");
            assert!(
                (1.0..4.0).contains(&duration),
                "stopped after 1 s and flushed for 4 s, yet reported {duration} s"
            );
        });
        // A second Ctrl+C gives up on a flush that is taking too long, and
        // says what that may have cost.
        cases.spawn(|| {
            let run = Stopped::run(
                &project,
                &["run", "--manifest", SLOW],
                &[("[test] streaming", "INT"), ("[test] flushing", "INT")],
            );
            assert_eq!(run.code, Some(130), "{run:?}");
            assert!(!run.stdout.contains("[test] flushed"), "{run:?}");
            assert!(
                run.stderr.contains("stopped before it had drained"),
                "{run:?}"
            );
        });
    });
}

/// Replace each of `edits` in a scaffolded source file, each of which must be
/// there exactly once.
#[cfg(unix)]
fn patch(file: &std::path::Path, edits: &[(&str, &str)]) {
    let mut source = std::fs::read_to_string(file).expect("read the component");
    for (from, to) in edits {
        assert_eq!(
            source.matches(from).count(),
            1,
            "the template no longer contains what this test patches ({from:?}):\n{source}"
        );
        source = source.replacen(from, to, 1);
    }
    std::fs::write(file, source).expect("write the component");
}

/// How a `torvyn` command that something stopped came to end.
#[cfg(unix)]
struct Stopped {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

#[cfg(unix)]
impl std::fmt::Debug for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exit code {:?}\nstdout:\n{}\nstderr:\n{}",
            self.code, self.stdout, self.stderr
        )
    }
}

#[cfg(unix)]
impl Stopped {
    /// Run `torvyn` with `args`, sending it each of `signals` in turn once its
    /// pipeline has printed the line that signal waits for.
    fn run(project: &std::path::Path, args: &[&str], signals: &[(&str, &str)]) -> Self {
        use std::io::{BufRead, BufReader, Read};
        use std::process::{Command, Stdio};

        /// No case here takes a tenth of this; one that hangs must not hang
        /// the test.
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(120);

        let mut child = Command::new(assert_cmd::cargo::cargo_bin("torvyn"))
            .args(args)
            .current_dir(project)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start torvyn");
        let pid = child.id().to_string();

        let mut stderr = child.stderr.take().expect("piped");
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            stderr.read_to_string(&mut text).expect("read stderr");
            text
        });

        // Killing it when time is up ends its output, which ends the reading.
        let (finished, wait) = std::sync::mpsc::channel::<()>();
        let watchdog = {
            let pid = pid.clone();
            std::thread::spawn(move || {
                let timed_out = wait.recv_timeout(PATIENCE).is_err();
                if timed_out {
                    let _ = Command::new("kill").args(["-KILL", &pid]).status();
                }
                timed_out
            })
        };

        let mut signals = signals.iter().peekable();
        let mut stdout = String::new();
        for line in BufReader::new(child.stdout.take().expect("piped")).lines() {
            let line = line.expect("read stdout");
            if let Some((_, signal)) = signals.next_if(|(after, _)| *after == line) {
                let sent = Command::new("kill")
                    .args([&format!("-{signal}"), &pid])
                    .status()
                    .expect("run kill");
                assert!(sent.success(), "could not send SIG{signal}");
            }
            stdout.push_str(&line);
            stdout.push('\n');
        }
        let status = child.wait().expect("wait for torvyn");
        let _ = finished.send(());

        let stopped = Self {
            code: status.code(),
            stdout,
            stderr: stderr.join().expect("read stderr"),
        };
        assert!(
            !watchdog.join().expect("watchdog"),
            "torvyn {args:?} did not stop within {PATIENCE:?}: {stopped:?}"
        );
        assert!(
            signals.next().is_none(),
            "torvyn {args:?} ended before it was sent every signal: {stopped:?}"
        );
        stopped
    }

    /// Assert that the flow was stopped by `cause` in good order: every
    /// element that entered it was delivered, and the sink flushed them all.
    fn drained_with(&self, cause: &str) {
        let report = json_document(&self.stdout);
        let data = &report["data"];
        assert_eq!(report["success"], true, "{self:?}");
        assert_eq!(data["flow_state"], "Cancelled", "{self:?}");
        assert_eq!(data["stopped_by"], cause, "{self:?}");
        assert_eq!(data["failed"], false, "{self:?}");

        let produced = data["elements_processed"].as_u64().expect("a count");
        assert!(produced > 100, "{self:?}");
        assert_eq!(data["elements_delivered"], produced, "{self:?}");
        assert!(
            self.stdout
                .contains(&format!("[test] flushed {produced}\n")),
            "the sink did not flush the {produced} elements it was sent: {self:?}"
        );
    }
}

/// A sink answering `pause` holds its pipeline back, as the contract says.
///
/// `pause` means "accepted, but pause upstream delivery", and the runtime
/// used to discard it: the next element followed at once, the queue in front
/// of the sink never held more than one element, and backpressure never
/// engaged however the sink answered.
///
/// The scaffolded sink is patched to ask for a pause after each of its first
/// six elements when its node is configured with `pause`, so one build serves
/// a control run and a pausing one, and only the manifest changes between
/// them. Its queue holds two elements; `bench` reports how full it got.
#[test]
fn a_sink_that_answers_pause_holds_its_pipeline_back() {
    let workspace = TempDir::new().expect("temp workspace");
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "pausing", "--template", "full-pipeline"])
        .current_dir(workspace.path())
        .assert()
        .success();
    let project = workspace.path().join("pausing");

    let lib_rs = project.join("components/sink/src/lib.rs");
    let source = std::fs::read_to_string(&lib_rs).expect("read the sink");
    let declaration = "struct Sink;";
    let init = "    fn init(_config: String) -> Result<(), ProcessError> {\n\
                \x20       Ok(())\n\
                \x20   }";
    let answer = "        Ok(BackpressureSignal::Ready)";
    for marker in [declaration, init, answer] {
        assert_eq!(
            source.matches(marker).count(),
            1,
            "the sink template no longer contains what this test patches ({marker:?}):\n{source}"
        );
    }
    let patched = source
        .replacen(
            declaration,
            "static PAUSE: std::sync::atomic::AtomicBool =\n\
             \x20   std::sync::atomic::AtomicBool::new(false);\n\
             static PUSHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);\n\
             \n\
             struct Sink;",
            1,
        )
        .replacen(
            init,
            "    fn init(config: String) -> Result<(), ProcessError> {\n\
             \x20       PAUSE.store(config == \"pause\", std::sync::atomic::Ordering::Relaxed);\n\
             \x20       Ok(())\n\
             \x20   }",
            1,
        )
        .replacen(
            answer,
            "        let pushed = PUSHED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;\n\
             \x20       if PAUSE.load(std::sync::atomic::Ordering::Relaxed) && pushed <= 6 {\n\
             \x20           return Ok(BackpressureSignal::Pause);\n\
             \x20       }\n\
             \x20       Ok(BackpressureSignal::Ready)",
            1,
        );
    std::fs::write(&lib_rs, patched).expect("write the sink");

    // The sink's queue holds two elements.
    let manifest_path = project.join("Torvyn.toml");
    let manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");
    let to_sink = "[[flow.main.edges]]\nfrom = { node = \"transform\", port = \"output\" }\n\
                   to = { node = \"sink\", port = \"input\" }";
    let sink_node =
        "[flow.main.nodes.sink]\ncomponent = \"sink\"\ninterface = \"torvyn:streaming/sink\"";
    for marker in [to_sink, sink_node] {
        assert!(
            manifest.contains(marker),
            "the template no longer contains what this test edits ({marker:?}):\n{manifest}"
        );
    }
    let manifest = manifest.replacen(to_sink, &format!("{to_sink}\nqueue_depth = 2"), 1);
    std::fs::write(&manifest_path, &manifest).expect("write manifest");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["build"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    // The control: a sink that never pauses keeps its queue all but empty.
    let (control_printed, control_queue) = bench_sink_queue(&project);
    assert!(!control_printed.is_empty(), "the sink printed nothing");
    assert_eq!(
        control_queue,
        SinkQueue {
            capacity: 2,
            peak: 1,
            backpressure_events: 0
        }
    );

    // The same pipeline, with the sink pausing.
    let pausing = manifest.replacen(sink_node, &format!("{sink_node}\nconfig = \"pause\""), 1);
    std::fs::write(&manifest_path, &pausing).expect("write manifest");
    let (printed, queue) = bench_sink_queue(&project);
    assert_eq!(queue.capacity, 2);
    assert_eq!(
        queue.peak, 2,
        "the queue in front of a paused sink must fill: {queue:?}"
    );
    assert!(
        queue.backpressure_events >= 1,
        "a full queue must engage backpressure: {queue:?}"
    );
    // And the pauses lost and reordered nothing.
    assert_eq!(printed, control_printed);

    a_full_queue_does_what_the_manifest_says(
        &project,
        &pausing.replacen(&format!("{to_sink}\nqueue_depth = 2"), to_sink, 1),
        &control_printed,
    );
}

/// The rest of [`a_sink_that_answers_pause_holds_its_pipeline_back`], on the
/// components it has built: what happens in front of the pausing sink is
/// decided by the manifest, at whichever level it says so.
///
/// Every level but the edge's `queue_depth` was parsed, checked and dropped.
/// A manifest that asked for the oldest element to make way, or gave every
/// queue a depth in one place, ran with 64 elements and a blocked producer.
///
/// `manifest` says nothing about queues. `everything` is what the sink prints
/// when nothing is lost.
fn a_full_queue_does_what_the_manifest_says(
    project: &std::path::Path,
    manifest: &str,
    everything: &[String],
) {
    let manifest_path = project.join("Torvyn.toml");
    let edge = "to = { node = \"sink\", port = \"input\" }";
    let flow = "[flow.main]\n";
    assert_eq!(manifest.matches(edge).count(), 1, "{manifest}");
    assert_eq!(manifest.matches(flow).count(), 1, "{manifest}");
    let with = |runtime: &str, flow_lines: &str, edge_lines: &str| {
        let manifest = manifest
            .replacen(flow, &format!("{flow}{flow_lines}\n"), 1)
            .replacen(edge, &format!("{edge}\n{edge_lines}"), 1);
        std::fs::write(
            &manifest_path,
            format!("{manifest}\n[runtime.backpressure]\n{runtime}\n"),
        )
        .expect("write manifest");
    };

    // The runtime's settings reach a queue that nothing narrower mentions.
    // What the sink missed made way for what came after it, so it ends on the
    // last three elements there were.
    with(
        "default_queue_depth = 3\nbackpressure_policy = \"drop-oldest\"",
        "",
        "",
    );
    let (printed, queue) = run_and_report_drops(project);
    assert_eq!(
        (queue.capacity, queue.policy.as_str()),
        (3, "drop-oldest"),
        "{queue:?}"
    );
    assert_eq!(printed.first(), everything.first());
    assert!(
        printed.ends_with(&everything[everything.len() - 3..]),
        "the newest elements must survive: {printed:?}"
    );

    // The flow's settings come before the runtime's. What arrived while the
    // queue was full went no further, so the first elements to be queued are
    // the ones delivered.
    with(
        "default_queue_depth = 3\nbackpressure_policy = \"drop-oldest\"",
        "default_queue_depth = 5\nbackpressure = { backpressure_policy = \"drop-newest\" }",
        "",
    );
    let (printed, queue) = run_and_report_drops(project);
    assert_eq!(
        (queue.capacity, queue.policy.as_str()),
        (5, "drop-newest"),
        "{queue:?}"
    );
    assert!(
        printed.starts_with(&everything[..6]),
        "the elements queued first must survive: {printed:?}"
    );

    // The edge's come before both. Overflowing this queue is an error: the
    // run fails, and says which queue it was.
    with(
        "backpressure_policy = \"drop-oldest\"",
        "default_queue_depth = 5",
        "queue_depth = 2\nbackpressure = { backpressure_policy = \"error\" }",
    );
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .code(1)
        .stderr(
            predicate::str::contains("component \"transform\" produced an element")
                .and(predicate::str::contains("component \"sink\""))
                .and(predicate::str::contains("(2 elements)")),
        );
}

/// The queue in front of the sink, as `bench` reports one that drops.
#[derive(Debug)]
struct DroppingQueue {
    capacity: u64,
    policy: String,
}

/// Run and benchmark a project whose sink's queue drops, check that both
/// commands account for every element, and return what the sink printed and
/// how the queue was set up.
fn run_and_report_drops(project: &std::path::Path) -> (Vec<String>, DroppingQueue) {
    let command = |args: &[&str]| {
        let output = Command::cargo_bin("torvyn")
            .unwrap()
            .args(args)
            .current_dir(project)
            .timeout(BUILD_TIMEOUT)
            .assert()
            .success();
        (
            String::from_utf8_lossy(&output.get_output().stdout).into_owned(),
            String::from_utf8_lossy(&output.get_output().stderr).into_owned(),
        )
    };
    let count = |value: &serde_json::Value| {
        value
            .as_u64()
            .unwrap_or_else(|| panic!("not a count: {value}"))
    };

    // `run` says how many were dropped, in the JSON and in the summary.
    let (stdout, _) = command(&["--format", "json", "run"]);
    let data = &json_document(&stdout)["data"];
    let dropped = count(&data["elements_dropped"]);
    assert!(dropped > 0, "nothing was dropped: {data}");
    assert_eq!(
        count(&data["elements_delivered"]) + dropped,
        count(&data["elements_processed"]),
        "every element must be delivered or dropped: {data}"
    );
    assert_eq!(data["flow_state"], "Completed", "{data}");
    assert_eq!(data["error_count"], 0, "{data}");
    let printed: Vec<String> = stdout
        .lines()
        .filter(|line| line.contains("HELLO, TORVYN!"))
        .map(str::to_owned)
        .collect();
    assert_eq!(printed.len() as u64, count(&data["elements_delivered"]));

    let (_, summary) = command(&["run"]);
    assert!(
        summary.contains("Dropped") && summary.contains("(by full queues)"),
        "the summary must mention what was dropped:\n{summary}"
    );

    // `bench` says which queue, and how it was set up. The other queue has a
    // consumer that keeps up, so it drops nothing under the same policy.
    let (stdout, _) = command(&[
        "--format",
        "json",
        "bench",
        "--warmup",
        "0s",
        "--duration",
        "60s",
    ]);
    let scheduling = &json_document(&stdout)["data"]["scheduling"];
    let queues = scheduling["queues"].as_array().expect("queue rows");
    let [to_transform, to_sink] = queues.as_slice() else {
        panic!("two edges, two queues: {scheduling}");
    };
    assert_eq!(to_transform["to"], "transform", "{scheduling}");
    assert_eq!(count(&to_transform["elements_dropped"]), 0, "{scheduling}");
    assert_eq!(to_sink["to"], "sink", "{scheduling}");
    assert!(count(&to_sink["elements_dropped"]) > 0, "{scheduling}");
    assert_eq!(
        scheduling["elements_dropped"], to_sink["elements_dropped"],
        "{scheduling}"
    );
    assert_eq!(count(&to_sink["peak"]), count(&to_sink["capacity"]));
    // Nothing held a producer back.
    assert_eq!(count(&scheduling["backpressure_events"]), 0, "{scheduling}");

    (
        printed,
        DroppingQueue {
            capacity: count(&to_sink["capacity"]),
            policy: to_sink["backpressure_policy"]
                .as_str()
                .expect("a policy")
                .to_owned(),
        },
    )
}

/// The queue in front of the sink, as `bench` reports it.
#[derive(Debug, PartialEq, Eq)]
struct SinkQueue {
    capacity: u64,
    peak: u64,
    backpressure_events: u64,
}

/// Benchmark the project until its flow ends, and return what its sink
/// printed, in order, and how its queue fared.
fn bench_sink_queue(project: &std::path::Path) -> (Vec<String>, SinkQueue) {
    let bench = Command::cargo_bin("torvyn")
        .unwrap()
        .args([
            "--format",
            "json",
            "bench",
            "--warmup",
            "0s",
            "--duration",
            "60s",
        ])
        .current_dir(project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&bench.get_output().stdout).into_owned();
    let printed = stdout
        .lines()
        .filter(|line| line.contains("HELLO, TORVYN!"))
        .map(str::to_owned)
        .collect();
    let report = json_document(&stdout);
    let data = &report["data"];
    let queue = data["scheduling"]["queues"]
        .as_array()
        .expect("queue rows")
        .iter()
        .find(|q| q["to"] == "sink")
        .unwrap_or_else(|| panic!("no queue in front of the sink: {data}"));
    let field = |name: &str| {
        queue[name]
            .as_u64()
            .unwrap_or_else(|| panic!("no {name} in {queue}"))
    };
    (
        printed,
        SinkQueue {
            capacity: field("capacity"),
            peak: field("peak"),
            backpressure_events: field("backpressure_events"),
        },
    )
}

/// A resource limit written in the manifest must actually bind the component.
///
/// Both the per-node budget and the manifest-wide default were parsed,
/// validated, and carried through three layers of types before being dropped:
/// `instantiate` took only the WASI sandbox, `StageDefinition::fuel_budget`
/// was read by nothing, `NodeConfig::memory_limit` was read nowhere at all,
/// and the engine was always built from `WasmtimeEngineConfig::default()`.
/// Every component ran on 16 MiB and 1,000,000 fuel however the manifest was
/// written — including for an operator following the production-deployment
/// checklist, which tells them to set a per-component memory cap.
#[test]
fn a_manifest_resource_limit_binds_the_component() {
    let workspace = TempDir::new().expect("temp workspace");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "bounded", "--template", "transform"])
        .current_dir(workspace.path())
        .assert()
        .success();

    let project = workspace.path().join("bounded");
    let manifest_path = project.join("Torvyn.toml");
    let manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");

    let transform_node = "[flow.main.nodes.transform]";
    assert!(
        manifest.contains(transform_node),
        "the transform template no longer declares the node this test bounds:\n{manifest}"
    );

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["build"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    // Unbounded, the pipeline runs to completion. This is the control: it
    // proves the failures below come from the limits and not from the build.
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    // One unit of fuel cannot execute meaningful work, so the component must
    // be stopped — and the failure must name it.
    std::fs::write(
        &manifest_path,
        manifest.replace(
            transform_node,
            &format!("{transform_node}\nfuel_budget = 1"),
        ),
    )
    .expect("write manifest");

    let starved = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&starved.get_output().stderr).into_owned();
    assert!(
        stderr.contains("component \"transform\""),
        "a starved component must be named:\n{stderr}"
    );

    // A component cannot reach its declared minimum memory under a one-page
    // cap, so it must be refused — naming both the cap and what was attempted.
    std::fs::write(
        &manifest_path,
        manifest.replace(
            transform_node,
            &format!("{transform_node}\nmax_memory = \"64KiB\""),
        ),
    )
    .expect("write manifest");

    let capped = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&capped.get_output().stderr).into_owned();
    assert!(
        stderr.contains("65536"),
        "the error must state the cap the operator configured:\n{stderr}"
    );
    assert!(
        stderr.contains("Memory limit exceeded"),
        "a memory cap must not be reported as a generic instantiation failure:\n{stderr}"
    );

    // The same cap set manifest-wide must bind every component.
    std::fs::write(
        &manifest_path,
        format!("[runtime]\nmax_memory_per_component = \"64KiB\"\n\n{manifest}"),
    )
    .expect("write manifest");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .failure()
        .stderr(predicate::str::contains("Memory limit exceeded"));

    // And a generous limit must not get in the way — a limit that rejects
    // everything is as useless as one that binds nothing.
    std::fs::write(
        &manifest_path,
        manifest.replace(
            transform_node,
            &format!("{transform_node}\nfuel_budget = 50_000_000\nmax_memory = \"64MiB\""),
        ),
    )
    .expect("write manifest");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();
}

/// A fanned-out flow delivers every element to every branch, and a fanned-in
/// flow delivers every element from every source — through the commands a
/// user runs, on the project `torvyn init` scaffolds.
///
/// Fan-out is the defect this pins. Adding a second sink fed by the same
/// output passed `check` and `link`, and `run` reported `Completed` with
/// `Errors: 0` — and the second sink printed nothing, because the runtime
/// delivered each element to the first of a stage's streams only. Fan-in had
/// the opposite fault: the first ready source always won, so the second was
/// not pulled until the first ran dry.
///
/// Both variants reuse one build, since only the manifest changes.
#[test]
fn branching_flows_deliver_every_element_on_every_branch() {
    let workspace = TempDir::new().expect("temp workspace");
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "branches", "--template", "full-pipeline"])
        .current_dir(workspace.path())
        .assert()
        .success();
    let project = workspace.path().join("branches");
    let manifest_path = project.join("Torvyn.toml");
    let manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["build"])
        .current_dir(&project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();

    // The control: what the unmodified template prints, once per element.
    let control = printed_messages(&project);
    assert!(
        !control.is_empty(),
        "the scaffolded pipeline printed nothing"
    );

    let transform_node = "[flow.main.nodes.transform]";
    let grant = "[security.grants.sink]\ncapabilities = [\"stdio:stdout\"]";
    let to_sink = "[[flow.main.edges]]\nfrom = { node = \"transform\", port = \"output\" }";
    for marker in [transform_node, grant, to_sink] {
        assert!(
            manifest.contains(marker),
            "the template no longer contains what this test edits ({marker:?}):\n{manifest}"
        );
    }

    // Fan-out: a second sink, `audit`, fed by the same transform output and
    // granted the same stdout.
    let fanned_out = manifest
        .replace(
            transform_node,
            &format!(
                "[flow.main.nodes.audit]\ncomponent = \"sink\"\n\
                 interface = \"torvyn:streaming/sink\"\n\n{transform_node}"
            ),
        )
        .replace(
            to_sink,
            &format!(
                "[[flow.main.edges]]\nfrom = {{ node = \"transform\", port = \"output\" }}\n\
                 to = {{ node = \"audit\", port = \"input\" }}\n\n{to_sink}"
            ),
        )
        .replace(
            grant,
            &format!("{grant}\n\n[security.grants.audit]\ncapabilities = [\"stdio:stdout\"]"),
        );
    std::fs::write(&manifest_path, &fanned_out).expect("write manifest");
    for command in ["check", "link"] {
        Command::cargo_bin("torvyn")
            .unwrap()
            .args([command])
            .current_dir(&project)
            .assert()
            .success();
    }
    assert_each_printed_twice_in_step(&control, &printed_messages(&project), "fan-out");
    // Each element entered once and reached both sinks.
    let elements = control.len() as u64;
    assert_eq!(
        reported_counts(&project),
        (elements, 2 * elements),
        "fan-out"
    );

    // Fan-in: a second source, `second`, feeding the same transform. Each
    // source produces the template's messages, so each prints twice — and in
    // turn, because neither source may starve the other.
    let fanned_in = manifest
        .replace(
            transform_node,
            &format!(
                "[flow.main.nodes.second]\ncomponent = \"source\"\n\
                 interface = \"torvyn:streaming/source\"\n\n{transform_node}"
            ),
        )
        .replace(
            to_sink,
            &format!(
                "[[flow.main.edges]]\nfrom = {{ node = \"second\", port = \"output\" }}\n\
                 to = {{ node = \"transform\", port = \"input\" }}\n\n{to_sink}"
            ),
        );
    std::fs::write(&manifest_path, &fanned_in).expect("write manifest");
    for command in ["check", "link"] {
        Command::cargo_bin("torvyn")
            .unwrap()
            .args([command])
            .current_dir(&project)
            .assert()
            .success();
    }
    assert_each_printed_twice_in_step(&control, &printed_messages(&project), "fan-in");
    // Two sources entered an element each per message; each was delivered once.
    assert_eq!(
        reported_counts(&project),
        (2 * elements, 2 * elements),
        "fan-in"
    );
}

/// Run the project with `--format json` and return what its summary reports:
/// the elements its sources produced and its sinks' deliveries.
fn reported_counts(project: &std::path::Path) -> (u64, u64) {
    let run = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["--format", "json", "run"])
        .current_dir(project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();
    let report = json_document(&String::from_utf8_lossy(&run.get_output().stdout));
    let data = &report["data"];
    assert!(
        data.get("peak_memory_bytes").is_none(),
        "the summary reports a peak memory nothing measures: {data}"
    );
    (
        data["elements_processed"]
            .as_u64()
            .unwrap_or_else(|| panic!("no element count: {data}")),
        data["elements_delivered"]
            .as_u64()
            .unwrap_or_else(|| panic!("no delivery count: {data}")),
    )
}

/// The JSON document a command printed on stdout, after whatever the
/// pipeline's own sinks printed there first.
fn json_document(stdout: &str) -> serde_json::Value {
    let start = if stdout.starts_with('{') {
        0
    } else {
        stdout
            .find("\n{")
            .map(|newline| newline + 1)
            .unwrap_or_else(|| panic!("no JSON document on stdout:\n{stdout}"))
    };
    serde_json::from_str(stdout[start..].trim())
        .unwrap_or_else(|e| panic!("stdout does not end in one JSON document ({e}):\n{stdout}"))
}

/// Run the project and return the messages its sinks printed, in order.
///
/// Also asserts the run was clean: a branch that failed must not pass as a
/// branch that printed less.
fn printed_messages(project: &std::path::Path) -> Vec<String> {
    let run = Command::cargo_bin("torvyn")
        .unwrap()
        .args(["run"])
        .current_dir(project)
        .timeout(BUILD_TIMEOUT)
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&run.get_output().stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.get_output().stderr).into_owned();
    assert!(
        (stderr.contains("Errors:  0") || stderr.contains("Errors: 0"))
            && stderr.contains("Completed"),
        "the run did not complete cleanly:\n{stderr}"
    );
    stdout
        .lines()
        .filter(|line| line.contains("HELLO, TORVYN!"))
        .map(str::to_owned)
        .collect()
}

/// Each message of `control` must have been printed exactly twice, and the
/// two copies of each must be adjacent: the branches advance together.
fn assert_each_printed_twice_in_step(control: &[String], printed: &[String], shape: &str) {
    assert_eq!(
        printed.len(),
        2 * control.len(),
        "{shape}: expected every one of the {} messages twice, got {} lines",
        control.len(),
        printed.len()
    );
    for (k, message) in control.iter().enumerate() {
        assert_eq!(
            [&printed[2 * k], &printed[2 * k + 1]],
            [message, message],
            "{shape}: message {k} was not printed twice in step"
        );
    }
}

/// `torvyn link` is a static check: it needs the manifest, not compiled Wasm.
/// It used to fail on every project with "invalid type: map, expected a string
/// in `edges.from`", because it parsed the manifest with a private schema that
/// had drifted from `torvyn_config`'s.
#[test]
fn link_validates_the_scaffolded_topology() {
    let workspace = TempDir::new().expect("temp workspace");
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "my-pipeline", "--template", "full-pipeline"])
        .current_dir(workspace.path())
        .assert()
        .success();
    let project = workspace.path().join("my-pipeline");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["link"])
        .current_dir(&project)
        .assert()
        .success()
        .stderr(predicate::str::contains("3 components").and(predicate::str::contains("2 edges")));

    // A topology whose sink is unreachable must be rejected. That is the whole
    // point of the command, and a parser that rejected every manifest could
    // never get far enough to apply it. Dropping the last edge block leaves
    // `sink` with nothing feeding it.
    let manifest_path = project.join("Torvyn.toml");
    let manifest = std::fs::read_to_string(&manifest_path).expect("read manifest");
    let last_edge = manifest
        .rfind("[[flow.main.edges]]")
        .expect("the template declares edges");
    std::fs::write(&manifest_path, &manifest[..last_edge]).expect("write manifest");

    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["link"])
        .current_dir(&project)
        .assert()
        .failure()
        .stderr(predicate::str::contains("sink"));
}

/// Extract the digest `publish` reported, without its `sha256:` prefix.
fn digest_reported(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|line| line.split("sha256:").nth(1))
        .map(|rest| rest.trim().to_owned())
}

/// SHA-256 of a byte slice, as lowercase hex.
///
/// Uses the packaging crate's digest so the test needs no second SHA-256
/// implementation; `ContentDigest` is pinned against a known vector in its own
/// unit tests, and the assertion below pins it again through this path.
fn sha256_hex(bytes: &[u8]) -> String {
    torvyn_packaging::ContentDigest::of_bytes(bytes).hex
}

/// `torvyn run` must refuse an option it cannot honour rather than accepting
/// it and behaving as though it were never typed.
#[test]
fn run_rejects_options_it_cannot_honour() {
    let workspace = TempDir::new().expect("temp workspace");
    Command::cargo_bin("torvyn")
        .unwrap()
        .args(["init", "my-pipeline", "--template", "full-pipeline"])
        .current_dir(workspace.path())
        .assert()
        .success();
    let project = workspace.path().join("my-pipeline");

    for option in ["--limit", "--input", "--output"] {
        Command::cargo_bin("torvyn")
            .unwrap()
            .args(["run", option, "10"])
            .current_dir(&project)
            .assert()
            .failure()
            .stderr(predicate::str::contains("is not implemented"));
    }
}

/// Extract the WIT file count from `check`'s human output.
fn wit_files_reported(output: &str) -> Option<usize> {
    let line = output
        .lines()
        .find(|line| line.contains("WIT contracts parsed"))?;
    let start = line.find('(')? + 1;
    let rest = &line[start..];
    let end = rest.find(' ')?;
    rest[..end].parse().ok()
}

#[cfg(test)]
mod unit {
    use super::{declared_components, digest_reported, sha256_hex, wit_files_reported};

    #[test]
    fn reads_every_declared_component_name() {
        let manifest = r#"
[torvyn]
name = "p"

[[component]]
name = "p"
path = "."

[[component]]
name = "sink"
path = "components/sink"

[flow.main.nodes.source]
component = "p"
"#;
        assert_eq!(declared_components(manifest), vec!["p", "sink"]);
        assert!(declared_components("[torvyn]\nname = \"p\"\n").is_empty());
    }

    #[test]
    fn parses_the_reported_digest() {
        assert_eq!(
            digest_reported("  Digest:  sha256:abc123\n  Size:  35.2 KiB"),
            Some("abc123".to_owned())
        );
        assert_eq!(digest_reported("[ok] Published: local:/x.torvyn"), None);
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn parses_the_reported_file_count() {
        assert_eq!(
            wit_files_reported("[ok] WIT contracts parsed (21 file(s), 0 errors)"),
            Some(21)
        );
        assert_eq!(
            wit_files_reported("[ok] WIT contracts parsed (0 file(s), 0 errors)"),
            Some(0)
        );
        assert_eq!(wit_files_reported("[ok] Torvyn.toml is valid"), None);
    }
}
