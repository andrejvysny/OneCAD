//! ONECAD-374: the worker keeps the checkpoints Rust still offers and nothing else.

use super::*;
use onecad_core::ids::WorkerEpoch;
use onecad_core::regen::{history_prefix_hash, HistoryPrefixHash, RestoreResult};

/// Rust's ladder plus the step being saved.
const WORKER_BOUND: usize = 6;

fn feature(rt: &mut DocumentRuntime, n: u128) {
    let sketch = SketchId(Uuid::from_u128(0x100 + n));
    let profile = rect_sketch(
        sketch,
        0x10_0000 + n * 0x100,
        40.0 * n as f64,
        0.0,
        10.0,
        10.0,
    );
    add_op(rt, sketch_record(0x1_0000 + n * 2, &profile));
    add_op(rt, extrude_record(0x1_0001 + n * 2, sketch, 5.0));
}

fn set_depth(rt: &mut DocumentRuntime, n: u128, depth: f64) {
    let record = 0x1_0001 + n * 2;
    rt.apply(EditCommand::UpdateOperationParams {
        record: RecordId(Uuid::from_u128(record)),
        op: extrude_record(record, SketchId(Uuid::from_u128(0x100 + n)), depth).op,
    })
    .expect("depth edit");
}

/// The prefix hash of the document through `step`, as the planner would offer it.
fn hash_through(rt: &DocumentRuntime, step: usize) -> HistoryPrefixHash {
    let records: Vec<OperationRecord> = rt.projection().features[..=step]
        .iter()
        .map(|feature| {
            let id = RecordId(Uuid::parse_str(&feature.id).expect("record id"));
            rt.operation_record(id).expect("record")
        })
        .collect();
    history_prefix_hash(&records)
}

async fn restore(wm: &WorkerManager, step: usize, hash: HistoryPrefixHash) -> RestoreResult {
    wm.restore_checkpoint(RestoreRequest {
        checkpoint: CheckpointRef {
            step_index: step,
            checkpoint_id: CheckpointId::new("retention_probe"),
        },
        expected_history_prefix_hash: hash,
        worker_epoch: WorkerEpoch(wm.epoch().0),
        artifacts: None,
    })
    .await
    .expect("RestoreCheckpoint")
}

/// The steps the worker holds: against a hash no head had, a held step reports drift
/// and an absent one does not. The probe never parks a base.
async fn worker_steps(wm: &WorkerManager) -> Vec<usize> {
    let mut held = Vec::new();
    for step in 0..40 {
        let probe = restore(wm, step, HistoryPrefixHash::new("no-such-hash")).await;
        if probe.drift_detected {
            held.push(step);
        }
    }
    held
}

/// Publish from `from`, save, then compare both sides.
async fn publish_and_save(rt: &mut DocumentRuntime, wm: &WorkerManager, from: usize, what: &str) {
    published(&regen(rt, from).await, what);
    rt.take_checkpoint_at_head().await;
    let offered = rt.checkpoint_steps();
    let held = worker_steps(wm).await;
    assert!(
        held.len() <= WORKER_BOUND,
        "{what}: the worker holds {held:?}, Rust offers {offered:?}"
    );
    for step in offered {
        assert!(
            held.contains(&step),
            "{what}: step {step} is offered, not held ({held:?})"
        );
        // `restored` needs the artifacts; without drift the hash matched.
        let answer = restore(wm, step, hash_through(rt, step)).await;
        assert!(!answer.drift_detected, "{what}: step {step} is stale");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_edit_save_rollback_and_insert_stay_bounded_on_both_sides() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let wm = spawn_worker(bin.clone()).await;
    let mut rt = runtime_over(&wm);
    for n in 0..12 {
        feature(&mut rt, n);
        publish_and_save(&mut rt, &wm, n as usize * 2, &format!("append {n}")).await;
    }
    rt.apply(EditCommand::SetRollback { cursor: 12 }).unwrap();
    publish_and_save(&mut rt, &wm, 0, "rollback").await;
    feature(&mut rt, 20);
    publish_and_save(&mut rt, &wm, 12, "insert").await;
    assert!(
        rt.last_regen_used_checkpoint(),
        "the insert starts from the rollback save"
    );
    rt.apply(EditCommand::SetRollback { cursor: 26 }).unwrap();
    publish_and_save(&mut rt, &wm, 14, "roll forward").await;
    assert!(rt.last_regen_used_checkpoint());
    for (n, depth) in [(8, 7.0), (3, 9.0), (10, 6.0)] {
        set_depth(&mut rt, n, depth);
        publish_and_save(&mut rt, &wm, 0, &format!("edit {n}")).await;
    }
    rt.undo().unwrap();
    publish_and_save(&mut rt, &wm, 0, "undo").await;
    feature(&mut rt, 21);
    publish_and_save(&mut rt, &wm, 26, "append after undo").await;
    assert!(rt.last_regen_used_checkpoint());

    set_depth(&mut rt, 21, 8.0);
    let warm = regen(&mut rt, 27).await;
    assert!(rt.last_regen_used_checkpoint());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retention.onecad");
    rt.save(&path, save_meta()).expect("save");
    wm.shutdown().await;
    let cold = cold_replay(bin, &path).await;
    assert_eq!(head_geometry(&warm, "warm"), head_geometry(&cold, "cold"));
}

/// An evicted step the planner still selects costs a full replay, never a wrong head.
/// Only a worker outside the list's contract does this (an older Rust above the cap).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_step_evicted_behind_the_ladder_replays_from_zero() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let wm = spawn_worker(bin.clone()).await;
    let mut rt = runtime_over(&wm);
    feature(&mut rt, 0);
    publish_and_save(&mut rt, &wm, 0, "prefix").await;
    feature(&mut rt, 1);
    published(&regen(&mut rt, 2).await, "suffix");
    wm.save_checkpoint(9, &[]).await.expect("evicting save");
    assert_eq!(worker_steps(&wm).await, [9]);
    assert_eq!(rt.checkpoint_steps(), [1], "Rust still offers it");

    set_depth(&mut rt, 1, 8.0);
    let warm = regen(&mut rt, 3).await;
    assert!(
        rt.last_regen_used_checkpoint(),
        "the plan selected the evicted step"
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("evicted.onecad");
    rt.save(&path, save_meta()).expect("save");
    wm.shutdown().await;
    let cold = cold_replay(bin, &path).await;
    assert_eq!(head_geometry(&warm, "warm"), head_geometry(&cold, "cold"));
}

async fn cold_replay(bin: PathBuf, path: &Path) -> RegenReport {
    let wm = spawn_worker(bin).await;
    let engine: Arc<dyn GeometryEngine> = Arc::new(wm.clone());
    let meshes: Arc<dyn MeshProvider> = Arc::new(wm.clone());
    let solver: Arc<dyn SolverEngine> = Arc::new(wm.clone());
    let mut rt = DocumentRuntime::open(path, engine, meshes, solver).expect("cold open");
    let report = regen(&mut rt, 0).await;
    wm.shutdown().await;
    report
}
