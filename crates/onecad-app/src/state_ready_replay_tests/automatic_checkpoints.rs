//! ONECAD-374: checkpoints nobody asked for, through the production scheduler, driver
//! and restart hook on a real worker.

use super::*;
use onecad_core::ids::WorkerEpoch;
use onecad_core::regen::{
    CheckpointBudget, CheckpointId, CheckpointRef, GeometryEngine, HistoryPrefixHash,
    InMemoryCheckpointStore, RestoreRequest,
};

/// A sketch and its extrusion.
const STEPS_PER_FEATURE: usize = 2;
/// The first features whose replay is long enough for a checkpoint.
const LONG: usize = 4;

async fn ready(binary: PathBuf) -> Harness {
    let h = harness(binary).await;
    h.launches.add_permits(1);
    wait_for_deliveries(&h, READY_ONCE).await;
    h
}

/// Commits features `range` one by one, each published before the next.
async fn grow(h: &mut Harness, range: std::ops::Range<usize>) -> Vec<RecordId> {
    let mut features = Vec::new();
    for n in range {
        let seed = 0x3743_0000 + n as u128 * 0x100;
        let (feature, _) = commit_feature(h, seed, 20. * n as f64).await;
        assert_eq!(next_report(h).await.outcome, "published");
        assert_eq!(drained_jobs(h).await.len(), 1);
        features.push(feature);
    }
    features
}

async fn on_runtime<T>(h: &Harness, read: impl FnOnce(&mut DocumentRuntime) -> T) -> T {
    read(h.state.runtime.lock().await.as_mut().unwrap())
}

/// The steps the worker holds: against a hash no head had, a held step reports drift
/// and an absent one does not. The probe never parks a base.
async fn worker_steps(wm: &WorkerManager, below: usize) -> Vec<usize> {
    let mut held = Vec::new();
    for step in 0..below {
        let probe = wm.restore_checkpoint(RestoreRequest {
            checkpoint: CheckpointRef {
                step_index: step,
                checkpoint_id: CheckpointId::new("probe"),
            },
            expected_history_prefix_hash: HistoryPrefixHash::new("no-such-hash"),
            worker_epoch: WorkerEpoch(wm.epoch().0),
            artifacts: None,
        });
        if probe.await.unwrap().drift_detected {
            held.push(step);
        }
    }
    held
}

/// Equal boxes, so a checkpoint weighs as much as it has features.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_full_ladder_drops_the_same_step_here_and_in_the_worker() {
    let Some(binary) = real_worker() else {
        return;
    };
    let mut h = ready(binary).await;
    grow(&mut h, 0..LONG).await;
    let budget = on_runtime(&h, |rt| {
        assert_eq!(rt.checkpoint_steps(), [7]);
        let feature = rt.checkpoint_store().retained_bytes() / LONG as u64;
        let budget = CheckpointBudget {
            total: 26 * feature,
            automatic: 14 * feature,
        };
        *rt.checkpoint_store() = InMemoryCheckpointStore::with_budget(budget);
        budget
    })
    .await;

    for (features, kept) in [
        (LONG..5, vec![9]),
        (5..9, vec![9, 17]),
        (9..13, vec![17, 25]),
    ] {
        let below = features.end * STEPS_PER_FEATURE;
        grow(&mut h, features).await;
        let (offered, bytes) = on_runtime(&h, |rt| {
            (
                rt.checkpoint_steps(),
                rt.checkpoint_store().retained_bytes(),
            )
        })
        .await;
        assert_eq!(offered, kept);
        assert_eq!(worker_steps(&h.wm, below).await, kept);
        assert!(bytes <= budget.total, "{bytes} of {}", budget.total);
    }
    h.wm.retire();
}

/// The commit was accepted before the worker was killed. The checkpoint below it died
/// with the process: the plan is a plain replay from 0, not a failed restore, and it
/// leaves a checkpoint in the new process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_killed_worker_takes_its_automatic_checkpoints_along() {
    let Some(binary) = real_worker() else {
        return;
    };
    let mut h = ready(binary).await;
    let mut features = grow(&mut h, 0..LONG).await;
    assert_eq!(on_runtime(&h, |rt| rt.checkpoint_steps()).await, [7]);

    let (last, _, outcome) = accept_feature(&h, 0x3744_0000, 100.).await;
    features.push(last);
    h.kill.notify_one();
    wait_for_state(&h.wm, WorkerState::Restarting).await;
    h.launches.add_permits(1);
    wait_for_deliveries(&h, READY_THEN_RESTART).await;
    h.state.scheduler.get().unwrap().handle(&outcome);

    assert_eq!(next_report(&mut h).await.outcome, "published");
    assert_eq!(drained_jobs(&mut h).await.len(), 1);
    assert!(!on_runtime(&h, |rt| rt.last_regen_used_checkpoint()).await);
    assert_eq!(on_runtime(&h, |rt| rt.checkpoint_steps()).await, [9]);
    assert_eq!(worker_steps(&h.wm, 10).await, [9]);
    assert_settled(&mut h, READY_THEN_RESTART).await;
    assert_kept(&h, &features, features.len()).await;
    h.wm.retire();
}
