//! Which publish earns a checkpoint nobody asked for, and what is done with the answer
//! (ONECAD-374). The geometry side is proven on the real worker in
//! `tests/automatic_checkpoints.rs`.

use onecad_core::document::record::ImportSourceCodec;
use onecad_core::regen::engine::SOLVER_POLICY_VERSION;
use onecad_core::regen::{
    history_prefix_hash, CheckpointArtifact, CheckpointBudget, CheckpointEnvelope,
    InMemoryCheckpointStore, RegenDirective,
};

use super::super::automatic_checkpoint::MIN_REPLAYED_STEPS;
use super::*;
use crate::regen_driver::{regen_driver_with_emitter, release_checkpoints, RegenEmitter};

fn append(rt: &mut DocumentRuntime, features: usize) {
    for _ in 0..features {
        let seed = 0x3740_0000 + rt.regen.timeline.records().len() as u128;
        rt.apply(add_extrude(seed, 25.0)).unwrap();
    }
}

async fn replay(rt: &mut DocumentRuntime, from: usize) -> RegenReport {
    let report = rt
        .run_regen(RegenRequest::ToEnd { from }, CancelToken::new())
        .await;
    assert!(report.published(), "{:?}", report.outcome);
    report
}

/// A document whose only publish replayed `features` steps.
async fn replayed(features: usize) -> (DocumentRuntime, RegenReport) {
    let mut rt = runtime_with(Arc::new(FakeBackend::with_checkpoints()));
    append(&mut rt, features);
    let report = replay(&mut rt, 0).await;
    (rt, report)
}

/// What the worker answers for the current head, `bytes` large in total.
fn answer(rt: &DocumentRuntime, step: usize, bytes: u64) -> CheckpointArtifacts {
    let history = history_prefix_hash(&rt.regen.timeline.records()[..=step]);
    let bodies = rt.regen.bodies.bodies();
    let saved = bodies.iter().enumerate().map(|(index, body)| {
        let size = if index == 0 { bytes } else { 0 };
        CheckpointArtifact {
            envelope: CheckpointEnvelope {
                artifact_schema_version: 1,
                body: body.id,
                step,
                history_prefix_hash: history.clone(),
                brep_content_hash: String::new(),
                occt_fingerprint: "fake".into(),
                descriptor_version: 1,
                resolver_version: 1,
                quantization_version: 1,
                solver_policy_version: SOLVER_POLICY_VERSION,
                signature_version: 1,
                codec: "brep-bintools".into(),
                size,
                content_hash: String::new(),
            },
            bytes: Vec::new(),
        }
    });
    CheckpointArtifacts {
        step,
        artifacts: saved.collect(),
        element_map_partition: Vec::new(),
        signatures: sigs(step),
        history_prefix_hash: history.clone(),
        context: None,
    }
}

/// One whole mint, as the driver does it. `false`: not admitted or not kept.
fn mint(rt: &mut DocumentRuntime, report: &RegenReport, bytes: u64) -> bool {
    let Some(ticket) = rt.prepare_automatic_checkpoint(report) else {
        return false;
    };
    let step = ticket.step();
    let artifacts = answer(rt, step, bytes);
    rt.adopt_checkpoint(ticket, artifacts);
    rt.checkpoint_steps().contains(&step)
}

#[tokio::test]
async fn only_a_long_replay_earns_a_checkpoint() {
    let (mut rt, report) = replayed(MIN_REPLAYED_STEPS - 1).await;
    assert!(rt.prepare_automatic_checkpoint(&report).is_none());

    append(&mut rt, 1);
    let report = replay(&mut rt, 0).await;
    let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
    assert_eq!(ticket.step(), MIN_REPLAYED_STEPS - 1);
    assert_eq!(ticket.retain_steps(), &[] as &[usize]);
}

/// Everything that makes the published head another state than the one the worker would
/// be asked to copy, or one that a replay would not reproduce.
#[tokio::test]
async fn a_head_that_moved_on_earns_no_checkpoint() {
    let (mut rt, report) = replayed(MIN_REPLAYED_STEPS).await;
    append(&mut rt, 1);
    assert!(rt.prepare_automatic_checkpoint(&report).is_none(), "edited");

    let newer = replay(&mut rt, 0).await;
    assert!(
        rt.prepare_automatic_checkpoint(&report).is_none(),
        "published again"
    );
    let (mut other, _) = replayed(MIN_REPLAYED_STEPS + 1).await;
    assert!(
        other.prepare_automatic_checkpoint(&newer).is_none(),
        "another document"
    );
    let explicit = rt.prepare_checkpoint().unwrap();
    assert!(
        rt.prepare_automatic_checkpoint(&newer).is_none(),
        "a save mints this head already"
    );
    drop(explicit);
    assert!(rt.prepare_automatic_checkpoint(&newer).is_some());

    rt.on_worker_restart(WorkerEpoch(2));
    assert!(
        rt.prepare_automatic_checkpoint(&newer).is_none(),
        "the worker lost it"
    );
}

#[tokio::test]
async fn a_head_the_user_picked_on_earns_no_checkpoint() {
    let (mut rt, report) = replayed(MIN_REPLAYED_STEPS).await;
    let Outcome::Published(head) = &report.outcome else {
        unreachable!()
    };
    let body = rt.regen.bodies.bodies()[0].id;
    let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
    let artifacts = answer(&rt, ticket.step(), 1);
    rt.promote_selection(head.id, body, vec![(TopoKey::new("f:1"), None)])
        .await
        .unwrap();

    rt.adopt_checkpoint(ticket, artifacts);
    assert_eq!(rt.checkpoint_count(), 0, "picked while the worker saved");
    assert!(rt.prepare_automatic_checkpoint(&report).is_none());
}

#[tokio::test]
async fn a_head_the_planner_would_refuse_earns_no_checkpoint() {
    let (mut rt, _) = replayed(MIN_REPLAYED_STEPS).await;
    let sketch = legacy_sketch_record(0x3741, SketchId(Uuid::from_u128(0x3742)));
    rt.apply(EditCommand::AddOperation {
        record: sketch,
        at_cursor: true,
    })
    .unwrap();
    let report = replay(&mut rt, 0).await;
    assert!(rt.prepare_automatic_checkpoint(&report).is_none());
}

#[tokio::test]
async fn a_huge_import_is_not_serialized_to_find_out() {
    let (mut rt, report) = replayed(MIN_REPLAYED_STEPS).await;
    rt.checkpoints = InMemoryCheckpointStore::with_budget(BUDGET);
    let sha = seed_import_blob(&mut rt, vec![0; 8 * 41]);
    assert!(
        rt.prepare_automatic_checkpoint(&report).is_some(),
        "a STEP source is replayed from the dump, not from this"
    );
    rt.imports.get_mut(&sha).unwrap().codec = ImportSourceCodec::Xbf;
    assert!(rt.prepare_automatic_checkpoint(&report).is_none());
}

#[tokio::test]
async fn only_the_answer_for_the_admitted_head_is_kept() {
    let (mut rt, report) = replayed(MIN_REPLAYED_STEPS).await;
    let step = MIN_REPLAYED_STEPS - 1;

    let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
    let mut other_history = answer(&rt, step, 1);
    other_history.history_prefix_hash = HistoryPrefixHash::empty();
    rt.adopt_checkpoint(ticket, other_history);
    assert_eq!(rt.checkpoint_count(), 0);

    let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
    let mut other_bodies = answer(&rt, step, 1);
    other_bodies.artifacts.pop();
    rt.adopt_checkpoint(ticket, other_bodies);
    assert_eq!(rt.checkpoint_count(), 0);

    let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
    let artifacts = answer(&rt, step, 1);
    append(&mut rt, 1);
    rt.adopt_checkpoint(ticket, artifacts);
    assert_eq!(rt.checkpoint_count(), 0, "edited while the worker saved");

    let report = replay(&mut rt, 0).await;
    assert!(mint(&mut rt, &report, 1));
    assert_eq!(rt.checkpoint_steps(), [step + 1]);
}

#[tokio::test]
async fn automatic_checkpoint_requires_each_body_once_in_any_order() {
    let (mut rt, report) = replayed(MIN_REPLAYED_STEPS).await;
    let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
    let mut duplicate = answer(&rt, ticket.step(), 1);
    duplicate.artifacts[1] = duplicate.artifacts[0].clone();
    rt.adopt_checkpoint(ticket, duplicate);
    assert_eq!(rt.checkpoint_count(), 0, "a duplicate hides a missing body");

    let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
    let mut reordered = answer(&rt, ticket.step(), 1);
    reordered.artifacts.reverse();
    rt.adopt_checkpoint(ticket, reordered);
    assert_eq!(rt.checkpoint_count(), 1);
}

#[tokio::test]
async fn an_answer_for_another_step_cannot_change_checkpoint_compatibility() {
    let (mut rt, report) = replayed(MIN_REPLAYED_STEPS).await;
    let fingerprint = rt.occt_fingerprint.clone();
    let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
    let mut wrong = answer(&rt, ticket.step(), 1);
    wrong.step += 1;
    for artifact in &mut wrong.artifacts {
        artifact.envelope.step = wrong.step;
        artifact.envelope.occt_fingerprint = "another".into();
    }
    rt.adopt_checkpoint(ticket, wrong);
    assert_eq!(rt.checkpoint_count(), 0);
    assert_eq!(rt.occt_fingerprint, fingerprint);
}

/// A restore that a new worker process must refuse makes the plan a fallback replay,
/// which resolves references by stricter rules than a plain one (SCHEMA §7.2). An
/// unasked checkpoint must not bring that about; an explicit one does as before.
#[tokio::test]
async fn a_dead_workers_checkpoint_is_offered_only_if_it_was_asked_for() {
    for asked in [false, true] {
        let (mut rt, report) = replayed(MIN_REPLAYED_STEPS).await;
        if asked {
            let ticket = rt.prepare_checkpoint().unwrap();
            let artifacts = answer(&rt, ticket.step(), 1);
            rt.adopt_checkpoint(ticket, artifacts);
        } else {
            assert!(mint(&mut rt, &report, 1));
        }
        rt.on_worker_restart(WorkerEpoch(2));
        append(&mut rt, 1);
        replay(&mut rt, MIN_REPLAYED_STEPS).await;
        assert_eq!(rt.last_regen_used_checkpoint(), asked);
    }
}

const BUDGET: CheckpointBudget = CheckpointBudget {
    total: 100,
    automatic: 40,
};

/// The document grows to five long replays; what it retains never passes the budget, and
/// the worker is told to drop a step in the same request that brings the next one.
#[tokio::test]
async fn retained_bytes_stay_under_the_budget_on_both_sides() {
    let mut rt = runtime_with(Arc::new(FakeBackend::with_checkpoints()));
    rt.checkpoints = InMemoryCheckpointStore::with_budget(BUDGET);
    let mut on_worker: Vec<usize> = Vec::new();
    for (bytes, kept) in [
        (30, vec![7]),
        (30, vec![7, 15]),
        (35, vec![7, 15, 23]),
        (40, vec![23, 31]),
        (41, vec![31]),
    ] {
        append(&mut rt, MIN_REPLAYED_STEPS);
        let report = replay(&mut rt, 0).await;
        let ticket = rt.prepare_automatic_checkpoint(&report).unwrap();
        on_worker.retain(|step| ticket.retain_steps().contains(step));
        on_worker.push(ticket.step());
        let artifacts = answer(&rt, ticket.step(), bytes);
        rt.adopt_checkpoint(ticket, artifacts);

        let steps = rt.checkpoint_steps();
        assert_eq!(steps, kept);
        assert!(steps.iter().all(|step| on_worker.contains(step)));
        assert!(on_worker.len() <= steps.len() + 1, "{on_worker:?}");
        assert!(rt.checkpoints.retained_bytes() <= BUDGET.total);
    }
    append(&mut rt, MIN_REPLAYED_STEPS);
    let report = replay(&mut rt, 0).await;
    assert!(
        rt.prepare_automatic_checkpoint(&report).is_none(),
        "the last answer did not fit, so this one is not asked for"
    );
}

type Slot = Arc<tokio::sync::Mutex<Option<DocumentRuntime>>>;

/// One commit through the production driver; `on_publish` runs between the publish and
/// what follows it. Returns how often the worker was asked for a checkpoint.
async fn driven(
    features: usize,
    on_publish: impl Fn(&Slot, &CancelToken) + Send + Sync + 'static,
) -> usize {
    let backend = Arc::new(FakeBackend::with_checkpoints());
    let mut rt = runtime_with(backend.clone());
    append(&mut rt, features);
    let slot: Slot = Arc::new(tokio::sync::Mutex::new(Some(rt)));
    let cancel = CancelToken::new();
    let (seen, token) = (slot.clone(), cancel.clone());
    let emit: RegenEmitter = Arc::new(move |_, _| on_publish(&seen, &token));
    let tick = Arc::new(tokio::sync::watch::channel(0).0);
    let outcome = regen_driver_with_emitter(slot, emit, tick)(RegenDirective {
        job_id: JobId(Uuid::nil()),
        request: RegenRequest::ToEnd { from: 0 },
        cancel,
        runtime_session: None,
    })
    .await;
    assert!(matches!(outcome, Outcome::Published(_)), "{outcome:?}");
    backend.checkpoint_saves()
}

#[tokio::test]
async fn the_driver_asks_once_per_long_commit_that_is_still_wanted() {
    const LONG: usize = MIN_REPLAYED_STEPS;
    assert_eq!(driven(LONG - 1, |_, _| {}).await, 0, "a short replay");
    assert_eq!(driven(LONG, |_, _| {}).await, 1);
    assert_eq!(
        driven(LONG, |_, cancel| cancel.cancel()).await,
        0,
        "superseded"
    );
    let edit = |slot: &Slot, _: &CancelToken| {
        let mut guard = slot.try_lock().expect("published with the lock released");
        append(guard.as_mut().unwrap(), 1);
    };
    assert_eq!(driven(LONG, edit).await, 0, "edited since");
}

#[tokio::test]
async fn memory_pressure_drops_large_saved_checkpoints_without_serializing_them_again() {
    let backend = Arc::new(FakeBackend::with_checkpoints());
    let mut rt = runtime_with(backend.clone());
    rt.checkpoints = InMemoryCheckpointStore::with_budget(BUDGET);
    append(&mut rt, MIN_REPLAYED_STEPS);
    replay(&mut rt, 0).await;
    let ticket = rt.prepare_checkpoint().unwrap();
    let artifacts = answer(&rt, ticket.step(), BUDGET.automatic + 1);
    rt.adopt_checkpoint(ticket, artifacts);
    assert_eq!(rt.checkpoint_count(), 1);

    let slot: Slot = Arc::new(tokio::sync::Mutex::new(Some(rt)));
    release_checkpoints(&slot).await;
    assert_eq!(backend.checkpoint_saves(), 0);
    assert_eq!(slot.lock().await.as_ref().unwrap().checkpoint_count(), 0);
}

#[tokio::test]
async fn memory_pressure_empties_the_ladder_unless_a_regen_relies_on_it() {
    let backend = Arc::new(FakeBackend::with_checkpoints());
    let mut rt = runtime_with(backend.clone());
    append(&mut rt, MIN_REPLAYED_STEPS);
    let report = replay(&mut rt, 0).await;
    let slot: Slot = Arc::new(tokio::sync::Mutex::new(Some(rt)));
    release_checkpoints(&slot).await;
    assert_eq!(backend.checkpoint_saves(), 0, "nothing to release");

    let begun = {
        let mut guard = slot.lock().await;
        let rt = guard.as_mut().unwrap();
        assert!(mint(rt, &report, 1));
        rt.begin_regen(RegenRequest::ToEnd { from: 0 }).unwrap()
    };
    release_checkpoints(&slot).await;
    assert_eq!(slot.lock().await.as_ref().unwrap().checkpoint_count(), 1);

    drop(begun);
    release_checkpoints(&slot).await;
    assert_eq!(slot.lock().await.as_ref().unwrap().checkpoint_count(), 0);
    assert_eq!(
        backend.checkpoint_saves(),
        1,
        "one request empties the worker"
    );
}
