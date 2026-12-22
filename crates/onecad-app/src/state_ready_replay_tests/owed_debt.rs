//! Who pays the debt of a job that never published. No worker connects here: only
//! the bookkeeping under the runtime lock is at stake.

use super::*;
use onecad_core::ids::{JobId, WorkerEpoch};
use onecad_core::regen::Outcome;

const REPLAY: RegenRequest = RegenRequest::RevertToEnd { from: 0 };

/// Two sketches no worker built.
async fn owing(wm: &WorkerManager) -> DocumentRuntime {
    let mut rt = runtime_with_feature(wm);
    add_second_sketch(&mut rt);
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    assert!(report.worker_unavailable(), "{:?}", report.outcome);
    assert!(rt.owes_geometry());
    rt
}

/// Removes the second sketch; its regen request plans nothing.
fn remove_second_sketch(rt: &mut DocumentRuntime) -> RegenRequest {
    let outcome = rt
        .apply(EditCommand::RemoveOperation {
            record: RecordId(Uuid::from_u128(0x5367_0003)),
        })
        .unwrap();
    let from = outcome.dirty.unwrap().from;
    assert_eq!(from, 1, "past the applied end");
    RegenRequest::ToEnd { from }
}

/// A draft behind the cursor, whose outcome asks for no regen.
fn add_draft(rt: &mut DocumentRuntime) {
    let outcome = rt
        .apply(EditCommand::AddOperation {
            record: OperationRecord::new(
                RecordId(Uuid::from_u128(0x5368_0003)),
                0,
                "Sketch",
                circle_sketch(SketchId(Uuid::from_u128(0x5368_0000)), 0x5368_0000, 40.),
            ),
            at_cursor: false,
        })
        .unwrap();
    assert_eq!(outcome.regen, onecad_core::edit::RegenHint::None);
    assert!(outcome.dirty.is_some());
}

#[tokio::test]
async fn a_debt_handed_back_to_an_empty_plan_is_paid() {
    let wm = unconnectable();
    let mut rt = owing(&wm).await;
    let replay = rt.on_worker_ready().expect("Ready pays the debt");
    let carrier = rt.begin_regen(replay).unwrap();
    let request = remove_second_sketch(&mut rt);
    let cancel = CancelToken::new();
    cancel.cancel();
    rt.finish_regen(carrier.drive(cancel).await);

    assert!(rt.owes_geometry());
    assert!(
        rt.begin_regen(request).is_some(),
        "no later Ready will come"
    );
    wm.retire();
}

/// The hook's queued replay is replaced before it begins.
#[tokio::test]
async fn a_queued_replay_replaced_by_an_empty_plan_is_paid() {
    let wm = unconnectable();
    let mut rt = owing(&wm).await;
    assert_eq!(rt.on_worker_ready(), Some(REPLAY));
    let request = remove_second_sketch(&mut rt);
    assert!(rt.begin_regen(request).is_some());
    wm.retire();
}

/// The same for a restart, although nothing was owed before the worker died.
#[tokio::test]
async fn a_queued_restart_replay_replaced_by_an_empty_plan_is_paid() {
    let wm = unconnectable();
    let mut rt = runtime_with_feature(&wm);
    add_second_sketch(&mut rt);
    let _ = rt.begin_regen(RegenRequest::ToEnd { from: 0 });
    assert_eq!(rt.on_worker_restart(WorkerEpoch(2)), Some(REPLAY));
    let request = remove_second_sketch(&mut rt);
    assert!(rt.begin_regen(request).is_some());
    wm.retire();
}

/// The scheduler abandoned the carrier (cancel grace), so it never finished.
#[tokio::test]
async fn an_abandoned_carrier_leaves_its_debt_to_an_empty_plan() {
    let wm = unconnectable();
    let mut rt = owing(&wm).await;
    drop(rt.begin_regen(REPLAY).unwrap());
    let request = remove_second_sketch(&mut rt);
    assert!(rt.begin_regen(request).is_some());
    wm.retire();
}

#[tokio::test]
async fn a_ready_hook_does_not_wait_for_an_edit_that_requests_no_regen() {
    let wm = unconnectable();
    let mut rt = owing(&wm).await;
    rt.apply(EditCommand::SetRollback { cursor: 1 }).unwrap();
    let preview = rt
        .run_regen(RegenRequest::ToStep(0), CancelToken::new())
        .await;
    assert!(preview.worker_unavailable());
    add_draft(&mut rt);

    assert!(rt.owes_geometry());
    assert_eq!(rt.on_worker_ready(), Some(REPLAY));
    wm.retire();
}

/// The same draft lands while a job is out: nobody else will redo that job.
#[tokio::test]
async fn a_job_superseded_by_an_edit_that_requests_no_regen_is_stranded() {
    let wm = unconnectable();
    let mut rt = owing(&wm).await;
    rt.apply(EditCommand::SetRollback { cursor: 1 }).unwrap();
    let prepared = rt.begin_regen(REPLAY).unwrap();
    let driven = prepared.drive(CancelToken::new()).await;
    add_draft(&mut rt);

    assert_eq!(rt.finish_regen(driven).outcome_str(), "superseded");
    assert!(rt.take_stranded_regen(), "the driver re-prepares it");
    wm.retire();
}

/// The gate and the restart hook of one opened document replay it once.
#[tokio::test]
async fn a_gated_first_build_stands_down_after_a_restart_replay() {
    let wm = unconnectable();
    let mut rt = runtime_with_feature(&wm);
    let _ = rt.begin_regen(REPLAY);
    rt.on_worker_restart(WorkerEpoch(2));
    assert!(!rt.claim_initial_regen());
    wm.retire();
}

/// The driver skips a job whose token fired before it got the lock.
#[tokio::test]
async fn a_skipped_job_reports_nothing_and_keeps_the_debt() {
    let wm = unconnectable();
    let mut rt = owing(&wm).await;
    let replay = rt.on_worker_ready().unwrap();
    let request = remove_second_sketch(&mut rt);
    let runtime = Arc::new(Mutex::new(Some(rt)));
    let events = Arc::new(AtomicUsize::new(0));
    let (emitted, started) = (events.clone(), events.clone());
    let driver = regen_driver_with_started(
        runtime.clone(),
        Arc::new(move |_, _| {
            emitted.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(move |_| {
            started.fetch_add(1, Ordering::SeqCst);
        }),
        Arc::new(|_: CancelToken| Box::pin(async {})),
        Arc::new(watch::channel(0u64).0),
    );
    let cancel = CancelToken::new();
    cancel.cancel();
    let outcome = driver(RegenDirective {
        job_id: JobId(Uuid::from_u128(1)),
        request: replay,
        cancel,
        runtime_session: None,
    })
    .await;

    assert!(matches!(outcome, Outcome::Superseded), "{outcome:?}");
    assert_eq!(events.load(Ordering::SeqCst), 0, "no start, no terminal");
    let mut guard = runtime.lock().await;
    let rt = guard.as_mut().unwrap();
    assert!(rt.owes_geometry());
    assert!(rt.begin_regen(request).is_some(), "the successor pays it");
    wm.retire();
}
