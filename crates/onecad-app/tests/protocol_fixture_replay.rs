//! ONECAD-242: the checkpoint-envelope and solver-residual fixtures replayed through
//! the Rust client on the real worker, plus controls that each deliberately wrong
//! expectation is caught. `worker/tests/interop/check_matcher_controls.sh` applies
//! the same mutations to the C++ harness.

use std::path::PathBuf;

use onecad_app::worker::resolve_worker_path;

#[path = "fixtures/replay.rs"]
mod fixture_replay;

const CHECKPOINT: &str = "restore_checkpoint_base.ndjson";
const RESIDUAL: &str = "sketch_solve_residual.ndjson";

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../protocol/fixtures")
        .join(name)
}

fn real_worker() -> Option<PathBuf> {
    let worker = resolve_worker_path();
    assert!(
        worker.is_some() || std::env::var("ONECAD_REQUIRE_WORKER").as_deref() != Ok("1"),
        "ONECAD_REQUIRE_WORKER=1 but no worker binary resolved"
    );
    if worker.is_none() {
        eprintln!("skip: no worker binary");
    }
    worker
}

#[tokio::test]
async fn canonical_restore_checkpoint_base_fixture_replays_on_real_worker() {
    let Some(worker) = real_worker() else { return };
    fixture_replay::replay(&worker, &fixture(CHECKPOINT)).await;
}

#[tokio::test]
async fn canonical_sketch_solve_residual_fixture_replays_on_real_worker() {
    let Some(worker) = real_worker() else { return };
    fixture_replay::replay(&worker, &fixture(RESIDUAL)).await;
}

struct Mutation {
    name: &'static str,
    fixture: &'static str,
    from: &'static str,
    to: &'static str,
    /// Text the failure must carry, so an unrelated failure is not a catch.
    names: &'static str,
}

const MUTATIONS: [Mutation; 10] = [
    Mutation {
        name: "wrong checkpoint envelope field",
        fixture: CHECKPOINT,
        from: r#""descriptorVersion":1"#,
        to: r#""descriptorVersion":2"#,
        names: "descriptorVersion",
    },
    Mutation {
        name: "missing checkpoint envelope field",
        fixture: CHECKPOINT,
        from: r#""descriptorVersion":1"#,
        to: r#""descriptorEdition":1"#,
        names: "descriptorEdition",
    },
    Mutation {
        name: "one mesh more than expected",
        fixture: CHECKPOINT,
        from: r#",{"bodyId":"body_opC1","format":"MESH1","snapshotId":3}"#,
        to: "",
        names: "array length",
    },
    Mutation {
        name: "one mesh fewer than expected",
        fixture: CHECKPOINT,
        from: r#"{"bodyId":"body_opC1","format":"MESH1","snapshotId":3}"#,
        to: r#"{"bodyId":"body_opC1","format":"MESH1","snapshotId":3},"$any""#,
        names: "array length",
    },
    Mutation {
        name: "wrong residual",
        fixture: RESIDUAL,
        from: r#""conflicting":[],"maxResidual":0.0"#,
        to: r#""conflicting":[],"maxResidual":0.5"#,
        names: "maxResidual",
    },
    Mutation {
        name: "one conflict more than expected",
        fixture: RESIDUAL,
        from: r#""conflicting":["$any","$any"]"#,
        to: r#""conflicting":["$any"]"#,
        names: "array length",
    },
    Mutation {
        name: "conflicts where none are expected",
        fixture: RESIDUAL,
        from: r#""conflicting":["$any","$any"]"#,
        to: r#""conflicting":[]"#,
        names: "array length",
    },
    Mutation {
        name: "an open list still has its minimum",
        fixture: RESIDUAL,
        from: r#""conflicting":[],"maxResidual":0.0"#,
        to: r#""conflicting":["$any","$rest"],"maxResidual":0.0"#,
        names: "array length",
    },
    Mutation {
        name: "unknown directive",
        fixture: RESIDUAL,
        from: r#"{"expect":{"v":1,"t":"resp","id":2"#,
        to: r#"{"exepct":{"v":1,"t":"resp","id":2"#,
        names: "directive",
    },
    Mutation {
        name: "a response nobody expects",
        fixture: RESIDUAL,
        from: r#"{"expect":{"v":1,"t":"resp","id":7"#,
        to: r##"# {"expect":{"v":1,"t":"resp","id":7"##,
        names: "unmatched",
    },
];

/// Replays a mutated copy and returns the panic text, or `None` if it passed.
async fn failure_of(worker: PathBuf, mutation: &Mutation) -> Option<String> {
    let source = std::fs::read_to_string(fixture(mutation.fixture)).expect("fixture");
    assert!(source.contains(mutation.from), "{}: stale", mutation.name);
    let copy = tempfile::NamedTempFile::new().expect("temp fixture");
    let mutated = source.replacen(mutation.from, mutation.to, 1);
    std::fs::write(copy.path(), mutated).expect("write fixture");
    let path = copy.path().to_path_buf();
    let run = tokio::spawn(async move { fixture_replay::replay(&worker, &path).await });
    let panic = run.await.err()?.into_panic();
    let text = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_string()));
    Some(text.unwrap_or_default())
}

#[tokio::test]
async fn a_mutated_fixture_fails_and_names_what_is_wrong() {
    let Some(worker) = real_worker() else { return };
    let mut wrong = Vec::new();
    for mutation in &MUTATIONS {
        match failure_of(worker.clone(), mutation).await {
            Some(text) if text.contains(mutation.names) => {}
            other => wrong.push(format!("{}: {other:?}", mutation.name)),
        }
    }
    assert!(wrong.is_empty(), "not caught:\n{}", wrong.join("\n"));
}
