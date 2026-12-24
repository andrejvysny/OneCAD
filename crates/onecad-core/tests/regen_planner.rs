//! R-WP7 golden fixtures for the pure [`RegenPlanner`] + checkpoint selection:
//!
//! * (i) determinism — same inputs ⇒ identical plan + history-prefix hash;
//! * (g) checkpoint restore — a compatible, hash-matching checkpoint accelerates
//!   the base, and the executor folds the remaining steps onto it (lifecycle
//!   correctness across restart);
//! * (h) corrupt/incompatible checkpoint — fallback to replay-from-0
//!   (correctness never depends on the cache — Invariant 7).

mod support;

use std::collections::BTreeMap;

use uuid::Uuid;

use onecad_core::document::body::{BodyLifecycleEvent, BodyRegistry};
use onecad_core::document::element_index::ElementIndex;
use onecad_core::document::record::{
    ChamferParams, ChamferReferenceFace, FilletParams, HoleParams, HoleType, KnownOperation,
    Operation, OperationRecord, HOLE_RESULT_POLICY_VERSION,
};
use onecad_core::document::refs::{
    AnchorIntent, ElementKind, ElementRef, IntentQuery, PrimaryRef, SketchRegionRef,
};
use onecad_core::document::variables::Scalar;
use onecad_core::history::{DependencyGraph, StepState, Timeline};
use onecad_core::ids::{
    BodyId, DocumentRevision, ElementId, JobId, RegionId, SketchId, WorkerEpoch,
};
use onecad_core::math::Vec3;
use onecad_core::regen::{
    history_prefix_hash, CancelToken, CheckpointArtifact, CheckpointArtifacts, CheckpointEnvelope,
    CheckpointStore, EngineError, HistoryPrefixHash, InMemoryCheckpointStore, OpFailureCode,
    Outcome, PlanArtifacts, PolicyVersions, RegenExecutor, RegenPlanner, RegenRequest,
    RegenSession, SnapshotPublisher, StoppedReason,
};

use support::*;

const JOB: JobId = JobId(Uuid::from_u128(0x205));
const REV: DocumentRevision = DocumentRevision(7);
const EPOCH: WorkerEpoch = WorkerEpoch(3);

/// Builds a compatible checkpoint envelope for `step` whose stored history-prefix
/// hash matches `records[0..=step]` (so the planner accepts it).
fn compatible_envelope(step: usize, tl: &Timeline) -> CheckpointEnvelope {
    CheckpointEnvelope {
        artifact_schema_version: 1,
        body: BodyId(Uuid::from_u128(0xB0)),
        step,
        history_prefix_hash: history_prefix_hash(&tl.records()[0..=step]),
        brep_content_hash: "aa".into(),
        occt_fingerprint: "fp".into(), // matches default_ctx()
        descriptor_version: 1,
        resolver_version: 1,
        quantization_version: 1,
        solver_policy_version: onecad_core::regen::engine::SOLVER_POLICY_VERSION,
        signature_version: 1,
        codec: "brep-bintools".into(),
        size: 10,
        content_hash: "bb".into(),
    }
}

fn artifacts_for(step: usize, envelope: CheckpointEnvelope) -> CheckpointArtifacts {
    CheckpointArtifacts {
        step,
        artifacts: vec![CheckpointArtifact {
            envelope: envelope.clone(),
            bytes: vec![1, 2, 3],
        }],
        element_map_partition: vec![],
        signatures: sigs(step),
        history_prefix_hash: envelope.history_prefix_hash,
        context: None,
    }
}

fn checkpoint_request(
    timeline: &Timeline,
    include_checkpoint: bool,
) -> onecad_core::regen::PlanRequest {
    let mut store = InMemoryCheckpointStore::new();
    if include_checkpoint {
        store.save(1, artifacts_for(1, compatible_envelope(1, timeline)));
    }
    RegenPlanner::plan(
        timeline,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    )
    .into_request(
        JOB,
        REV,
        EPOCH,
        PolicyVersions::default(),
        PlanArtifacts::default(),
    )
}

#[tokio::test]
async fn required_checkpoint_refuses_missing_before_dispatch() {
    let timeline = timeline_of(4);
    let req = checkpoint_request(&timeline, false);
    assert!(req.base_checkpoint.is_none());
    let exec = RegenExecutor::new(FakeEngine::all_ok()).require_checkpoint();
    let mut session = RegenSession::with_timeline(timeline);
    let publisher = SnapshotPublisher::new();
    let result = exec
        .run(
            req,
            &mut session,
            &|| (REV, EPOCH),
            &CancelToken::new(),
            &publisher,
        )
        .await;
    assert!(
        matches!(result, Outcome::EngineFailed(EngineError::Protocol { .. })),
        "{result:?}"
    );
    assert_eq!(exec.engine().restore_calls(), 0);
    let log = exec.engine().log();
    assert!(log.plans.is_empty() && log.accepts.is_empty() && log.discards.is_empty());
    assert!(publisher.latest().is_none());
}

#[tokio::test]
async fn required_checkpoint_refuses_empty_continuation_without_claiming_restore() {
    let timeline = timeline_of(4);
    let mut req = checkpoint_request(&timeline, true);
    assert!(req.base_checkpoint.is_some());
    req.ops.clear();
    let exec = RegenExecutor::new(FakeEngine::all_ok()).require_checkpoint();
    let mut session = RegenSession::with_timeline(timeline);
    let publisher = SnapshotPublisher::new();
    let result = exec
        .run(
            req,
            &mut session,
            &|| (REV, EPOCH),
            &CancelToken::new(),
            &publisher,
        )
        .await;
    assert!(
        matches!(result, Outcome::EngineFailed(EngineError::Protocol { .. })),
        "{result:?}"
    );
    assert_eq!(exec.engine().restore_calls(), 0);
    assert!(exec.engine().log().plans.is_empty());
    assert!(publisher.latest().is_none());
}

#[tokio::test]
async fn required_checkpoint_rejects_restore_failure_and_drift_without_replay() {
    for (restored, drift) in [(false, false), (true, true)] {
        let timeline = timeline_of(4);
        let req = checkpoint_request(&timeline, true);
        assert!(req.base_checkpoint.is_some());
        let config = RestoreConfig {
            restored,
            drift,
            base_registry: BodyRegistry::new(),
            base_elements: ElementIndex::new(),
        };
        let exec =
            RegenExecutor::new(FakeEngine::all_ok().with_restore(config)).require_checkpoint();
        let mut session = RegenSession::with_timeline(timeline);
        let publisher = SnapshotPublisher::new();
        let result = exec
            .run(
                req,
                &mut session,
                &|| (REV, EPOCH),
                &CancelToken::new(),
                &publisher,
            )
            .await;
        assert!(
            matches!(result, Outcome::EngineFailed(EngineError::Protocol { .. })),
            "{result:?}"
        );
        assert_eq!(exec.engine().restore_calls(), 1);
        let log = exec.engine().log();
        assert!(log.plans.is_empty() && log.accepts.is_empty(), "{log:?}");
        assert_eq!(log.discards, vec![JOB]);
        assert!(publisher.latest().is_none());
    }
}

#[tokio::test]
async fn required_checkpoint_executes_only_suffix_after_successful_restore() {
    let timeline = timeline_of(4);
    let req = checkpoint_request(&timeline, true);
    assert!(req.base_checkpoint.is_some());
    let exec = RegenExecutor::new(FakeEngine::all_ok()).require_checkpoint();
    let mut session = RegenSession::with_timeline(timeline);
    let publisher = SnapshotPublisher::new();
    let result = exec
        .run(
            req,
            &mut session,
            &|| (REV, EPOCH),
            &CancelToken::new(),
            &publisher,
        )
        .await;
    assert!(matches!(result, Outcome::Published(_)), "{result:?}");
    assert_eq!(exec.engine().restore_calls(), 1);
    let log = exec.engine().log();
    assert_eq!(log.plans.len(), 1);
    assert!(log.plans[0].base_checkpoint.is_some());
    assert!(!log.plans[0].checkpoint_fallback_replay);
    assert_eq!(
        log.plans[0]
            .ops
            .iter()
            .map(|op| op.step_index)
            .collect::<Vec<_>>(),
        vec![2, 3]
    );
    assert_eq!(log.accepts.len(), 1);
    assert!(publisher.latest().is_some());
}

#[tokio::test]
async fn required_checkpoint_does_not_retry_pre_step_engine_failure() {
    let timeline = timeline_of(4);
    let req = checkpoint_request(&timeline, true);
    let exec = RegenExecutor::new(FakeEngine::new(BTreeMap::from([(2, StepScript::Crash)])))
        .require_checkpoint();
    let mut session = RegenSession::with_timeline(timeline);
    let publisher = SnapshotPublisher::new();
    let result = exec
        .run(
            req,
            &mut session,
            &|| (REV, EPOCH),
            &CancelToken::new(),
            &publisher,
        )
        .await;
    assert!(
        matches!(result, Outcome::EngineFailed(EngineError::Crashed { .. })),
        "{result:?}"
    );
    assert_eq!(exec.engine().restore_calls(), 1);
    let log = exec.engine().log();
    assert_eq!(log.plans.len(), 1);
    assert!(log.plans[0].base_checkpoint.is_some());
    assert_eq!(log.discards, vec![JOB]);
    assert!(log.accepts.is_empty());
    assert!(publisher.latest().is_none());
}

#[tokio::test]
async fn required_checkpoint_cancellation_discards_without_publication() {
    let timeline = timeline_of(4);
    let req = checkpoint_request(&timeline, true);
    let exec = RegenExecutor::new(FakeEngine::new(BTreeMap::from([(2, StepScript::Hang)])))
        .require_checkpoint();
    let mut session = RegenSession::with_timeline(timeline);
    let publisher = SnapshotPublisher::new();
    let cancel = CancelToken::new();
    cancel.cancel();
    let result = exec
        .run(req, &mut session, &|| (REV, EPOCH), &cancel, &publisher)
        .await;
    assert!(matches!(result, Outcome::Cancelled), "{result:?}");
    let log = exec.engine().log();
    assert_eq!(log.plans.len(), 1);
    assert_eq!(log.cancels, vec![JOB]);
    assert!(log.discards.contains(&JOB));
    assert!(log.accepts.is_empty());
    assert!(publisher.latest().is_none());
}

// ─────────────────────────────────────────────────────────────────────────────
// (i) determinism
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn planner_is_deterministic() {
    let tl = timeline_of(4);
    let g = DependencyGraph::new();
    let a = RegenPlanner::plan(
        &tl,
        &g,
        &[],
        RegenRequest::ToEnd { from: 0 },
        &default_ctx(),
    );
    let b = RegenPlanner::plan(
        &tl,
        &g,
        &[],
        RegenRequest::ToEnd { from: 0 },
        &default_ctx(),
    );
    assert_eq!(a, b, "same inputs → identical plan");
    assert_eq!(a.expected_base_hash, b.expected_base_hash);

    // The hash is prefix-sensitive and stable.
    let r = tl.records();
    assert_eq!(history_prefix_hash(&r[0..2]), history_prefix_hash(&r[0..2]));
    assert_ne!(history_prefix_hash(&r[0..2]), history_prefix_hash(&r[0..3]));
}

/// WP-VE.1 golden-pin guard: the variable-substitution pass is the IDENTITY on a
/// document that binds no expression, so a populated variable table cannot move
/// a single plan hash. Without this the pass would be free to churn every
/// existing document's `expectedBaseHash` (and invalidate every checkpoint) the
/// day someone adds a variable they never referenced.
#[test]
fn a_document_without_expressions_plans_identically_with_a_populated_variable_table() {
    use onecad_core::document::variables::{Unit, Variable, VariableTable};
    use onecad_core::ids::VariableId;
    use onecad_core::regen::substituted_timeline;

    let tl = timeline_of(4);
    let mut vars = VariableTable::new();
    for (name, value) in [("width", 12.5), ("depth", 40.0)] {
        vars.upsert(Variable {
            id: VariableId::new(),
            name: name.to_string(),
            value: Scalar::new(value),
            unit: Unit::Mm,
        });
    }

    let (empty, none_unresolved) = substituted_timeline(&tl, &VariableTable::new());
    let (populated, unresolved) = substituted_timeline(&tl, &vars);
    assert!(none_unresolved.is_empty() && unresolved.is_empty());
    assert_eq!(
        empty.records(),
        populated.records(),
        "no expression ⇒ substitution is the identity on the records"
    );

    let g = DependencyGraph::new();
    let plan_of = |t: &Timeline| {
        RegenPlanner::plan(t, &g, &[], RegenRequest::ToEnd { from: 0 }, &default_ctx())
    };
    let baseline = plan_of(&tl);
    assert_eq!(plan_of(&empty), baseline);
    assert_eq!(plan_of(&populated), baseline);
    assert_eq!(
        history_prefix_hash(populated.records()),
        history_prefix_hash(tl.records()),
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// (g) checkpoint restore path
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn planner_selects_compatible_checkpoint_as_base() {
    let tl = timeline_of(4);
    let mut store = InMemoryCheckpointStore::new();
    // A checkpoint after step 1, compatible + hash-matching.
    store.save(1, artifacts_for(1, compatible_envelope(1, &tl)));

    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    );

    // Restored from the step-1 checkpoint ⇒ execute [2, 3] only.
    let restore = plan.restore.as_ref().expect("checkpoint chosen");
    assert_eq!(restore.step_index, 1);
    assert_eq!(plan.start_step, 2);
    assert_eq!(plan.target_step, 3);
    assert_eq!(plan.planned_ops.len(), 2);
    assert_eq!(plan.planned_ops[0].step_index, 2);
    // expected_base_hash is over records[0..2] (Invariant: what the checkpoint stored).
    assert_eq!(
        plan.expected_base_hash,
        history_prefix_hash(&tl.records()[0..2])
    );
}

/// Builds the two-body restored base a step-1 checkpoint represents (its lifecycle
/// log ends at the checkpoint step). The executor seeds scratch from THIS (via
/// `restore_checkpoint`), not from live session state (review F3).
fn restored_base(a: BodyId, b: BodyId) -> BodyRegistry {
    let mut reg = BodyRegistry::new();
    reg.fold(0, rid(0x10), BodyLifecycleEvent::Created { body: a });
    reg.fold(1, rid(0x11), BodyLifecycleEvent::Created { body: b });
    reg
}

#[tokio::test]
async fn executor_folds_remaining_steps_onto_restored_base() {
    // The checkpoint plan starts at step 2; the executor reconstructs the base from
    // the checkpoint artifacts (restore_checkpoint) and folds only steps 2, 3.
    // F3: re-running the same plan does NOT duplicate lifecycle-log entries,
    // because each run reseeds from the immutable restore result — not from the
    // (now-ahead) live registry.
    let tl = timeline_of(4);
    let mut store = InMemoryCheckpointStore::new();
    store.save(1, artifacts_for(1, compatible_envelope(1, &tl)));

    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    );
    assert!(plan.restore.is_some(), "precondition: checkpoint chosen");

    let restored_a = BodyId(Uuid::from_u128(0xA0));
    let restored_b = BodyId(Uuid::from_u128(0xB0));
    let restore = RestoreConfig {
        restored: true,
        drift: false,
        base_registry: restored_base(restored_a, restored_b),
        base_elements: ElementIndex::new(),
    };
    let exec = RegenExecutor::new(FakeEngine::all_ok().with_restore(restore));

    // The live session is EMPTY — the executor must reconstruct the base from the
    // checkpoint, not from the session.
    let mut session = RegenSession::with_timeline(tl.clone());
    let publisher = SnapshotPublisher::new();
    let gate = move || (REV, EPOCH);
    let cancel = CancelToken::new();

    let req = plan.clone().into_request(
        JOB,
        REV,
        EPOCH,
        PolicyVersions::default(),
        PlanArtifacts::default(),
    );
    let out = exec
        .run(req, &mut session, &gate, &cancel, &publisher)
        .await;
    assert!(matches!(out, Outcome::Published(_)), "got {out:?}");
    // Restored 2 + folded 2 = 4 active bodies; lifecycle log appended (not
    // duplicated — clear-before-replay respected via the restored base).
    assert_eq!(session.bodies.len(), 4);
    assert_eq!(session.bodies.log().len(), 4, "2 restored + 2 replayed");
    assert!(session.bodies.contains(restored_a));
    assert_eq!(session.timeline.state(2), Some(&StepState::Valid));
    assert_eq!(session.timeline.state(3), Some(&StepState::Valid));

    // F3: re-run the SAME checkpoint plan. The live session is now ahead (4 bodies,
    // log 4), but the executor reseeds from the restore result ⇒ still 4 / log 4,
    // NOT 6 / log 6.
    let req2 = plan.into_request(
        JOB,
        REV,
        EPOCH,
        PolicyVersions::default(),
        PlanArtifacts::default(),
    );
    let out2 = exec
        .run(req2, &mut session, &gate, &cancel, &publisher)
        .await;
    assert!(matches!(out2, Outcome::Published(_)), "got {out2:?}");
    assert_eq!(session.bodies.len(), 4, "no body accumulation on re-run");
    assert_eq!(
        session.bodies.log().len(),
        4,
        "no lifecycle-log duplication on re-run (F3)"
    );
    assert_eq!(exec.engine().restore_calls(), 2, "restore per run");
}

// ─────────────────────────────────────────────────────────────────────────────
// (h) corrupt / incompatible checkpoint → replay-from-0
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn incompatible_fingerprint_checkpoint_falls_back_to_replay_from_zero() {
    let tl = timeline_of(4);
    let mut store = InMemoryCheckpointStore::new();
    // Fingerprint mismatch (worker rebuilt under a different OCCT) ⇒ discard.
    let mut env = compatible_envelope(1, &tl);
    env.occt_fingerprint = "STALE_FP".into();
    store.save(1, artifacts_for(1, env));

    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    );

    assert!(plan.restore.is_none(), "incompatible checkpoint discarded");
    assert_eq!(plan.start_step, 0, "replay from empty base");
    assert_eq!(plan.expected_base_hash, HistoryPrefixHash::empty());
    assert_eq!(plan.planned_ops.len(), 4);
}

/// Signature/policy drift on any version axis is the same gate as the fingerprint:
/// `is_compatible` rejects the checkpoint and the planner replays from 0 — graceful
/// degradation, never an error (Invariant 7). `descriptorVersion` stands in for the
/// four version axes; the container no longer persists checkpoints, so this is where
/// the drift path lives (it used to be a doctored-container integration test).
#[test]
fn descriptor_version_drift_checkpoint_falls_back_to_replay_from_zero() {
    let tl = timeline_of(4);
    let mut store = InMemoryCheckpointStore::new();
    let mut env = compatible_envelope(1, &tl);
    env.descriptor_version = 999_999;
    store.save(1, artifacts_for(1, env));

    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    );

    assert!(
        plan.restore.is_none(),
        "a version-drifted checkpoint is discarded by the compatibility gate"
    );
    assert_eq!(plan.start_step, 0, "replay from empty base");
    assert_eq!(plan.expected_base_hash, HistoryPrefixHash::empty());
    assert_eq!(plan.planned_ops.len(), 4);
}

#[test]
fn stale_prefix_hash_checkpoint_falls_back_to_replay_from_zero() {
    let tl = timeline_of(4);
    let mut store = InMemoryCheckpointStore::new();
    // Envelope compatible, but the stored history-prefix hash no longer matches
    // records[0..=1] (an upstream record was edited) ⇒ stale ⇒ discard.
    let mut env = compatible_envelope(1, &tl);
    env.history_prefix_hash = HistoryPrefixHash::new("0000stalehash0000");
    let mut artifacts = artifacts_for(1, env.clone());
    artifacts.history_prefix_hash = env.history_prefix_hash.clone();
    store.save(1, artifacts);

    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    );

    assert!(plan.restore.is_none(), "stale checkpoint discarded");
    assert_eq!(plan.start_step, 0);
    assert_eq!(plan.planned_ops.len(), 4);
}

#[tokio::test]
async fn replay_from_zero_produces_same_result_as_the_naive_baseline() {
    // Invariant 7: an unusable cache degrades performance, never correctness. The
    // fallback plan replays everything and still succeeds identically.
    let tl = timeline_of(3);
    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &[], // no checkpoints
        RegenRequest::ToEnd { from: 0 },
        &default_ctx(),
    );
    let req = plan.into_request(
        JOB,
        REV,
        EPOCH,
        PolicyVersions::default(),
        PlanArtifacts::default(),
    );

    let exec = RegenExecutor::new(FakeEngine::all_ok());
    let mut session = RegenSession::with_timeline(tl);
    let publisher = SnapshotPublisher::new();
    let gate = move || (REV, EPOCH);
    let cancel = CancelToken::new();
    let out = exec
        .run(req, &mut session, &gate, &cancel, &publisher)
        .await;

    match out {
        Outcome::Published(s) => {
            assert_eq!(s.stopped_reason, StoppedReason::Completed);
            assert_eq!(session.bodies.len(), 3);
        }
        other => panic!("expected Published, got {other:?}"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// (F12) Invariant 7: a broken checkpoint transparently replays from 0 (once)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn checkpoint_restore_drift_retries_from_zero() {
    // A compatible, hash-matching checkpoint is chosen, but the restore reports
    // DRIFT (worker's restored base disagrees) ⇒ the checkpoint is unusable ⇒ the
    // executor strips it and replays from 0, transparently succeeding (F12).
    let tl = timeline_of(4);
    let mut store = InMemoryCheckpointStore::new();
    store.save(1, artifacts_for(1, compatible_envelope(1, &tl)));
    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    );
    assert!(plan.restore.is_some(), "precondition: checkpoint chosen");
    let req = plan.into_request(
        JOB,
        REV,
        EPOCH,
        PolicyVersions::default(),
        PlanArtifacts::default(),
    );

    let restore = RestoreConfig {
        restored: true,
        drift: true,
        base_registry: BodyRegistry::new(),
        base_elements: ElementIndex::new(),
    };
    let exec = RegenExecutor::new(FakeEngine::all_ok().with_restore(restore));
    let mut session = RegenSession::with_timeline(tl);
    let publisher = SnapshotPublisher::new();
    let gate = move || (REV, EPOCH);
    let cancel = CancelToken::new();
    let out = exec
        .run(req, &mut session, &gate, &cancel, &publisher)
        .await;

    assert!(
        matches!(out, Outcome::Published(_)),
        "from-0 retry succeeds transparently, got {out:?}"
    );
    // Replay-from-0 executed all 4 steps ⇒ 4 bodies.
    assert_eq!(session.bodies.len(), 4);
    let log = exec.engine().log();
    // The checkpoint attempt aborted at restore (never reached execute_plan); only
    // the from-0 retry did — and it carried NO checkpoint.
    assert_eq!(
        log.plans.len(),
        1,
        "only the from-0 retry reached execute_plan"
    );
    assert!(
        log.plans[0].base_checkpoint.is_none(),
        "retry stripped the checkpoint"
    );
    assert_eq!(log.plans[0].ops.len(), 4, "retry replays all 4 steps");
    assert_eq!(exec.engine().restore_calls(), 1, "restore attempted once");
    // SCHEMA §7.2: the retry — and ONLY the retry — claims the fallback provenance.
    // Without this the worker cannot tell it from an ordinary replay-from-0, which
    // is the whole of VF-M5 (see topology_rebind.rs lane D).
    assert!(
        log.plans[0].checkpoint_fallback_replay,
        "the F12 retry MUST mark itself as a checkpoint-fallback replay"
    );
}

#[tokio::test]
async fn an_ordinary_plan_never_claims_the_checkpoint_fallback() {
    // The negative control for the assertion above: a plain from-0 regen with no
    // checkpoint in play is byte-identical in shape to the F12 retry, so the flag
    // is the ONLY thing separating them and it must stay off here.
    let tl = timeline_of(3);
    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &[],
        RegenRequest::ToEnd { from: 0 },
        &default_ctx(),
    );
    assert!(plan.restore.is_none(), "precondition: no checkpoint chosen");
    let req = plan.into_request(
        JOB,
        REV,
        EPOCH,
        PolicyVersions::default(),
        PlanArtifacts::default(),
    );
    assert!(
        !req.checkpoint_fallback_replay,
        "into_request defaults the claim to absent"
    );

    let exec = RegenExecutor::new(FakeEngine::all_ok());
    let mut session = RegenSession::with_timeline(tl);
    let publisher = SnapshotPublisher::new();
    let gate = move || (REV, EPOCH);
    let cancel = CancelToken::new();
    let out = exec
        .run(req, &mut session, &gate, &cancel, &publisher)
        .await;
    assert!(matches!(out, Outcome::Published(_)), "got {out:?}");
    let log = exec.engine().log();
    assert_eq!(log.plans.len(), 1);
    assert!(
        !log.plans[0].checkpoint_fallback_replay,
        "an ordinary regen must never claim it — that claim disables the §10 \
         anchor-exact carve-out and would NeedsRepair the shipped edit lane"
    );
}

#[tokio::test]
async fn checkpoint_op_failure_does_not_retry_from_zero() {
    // A real op failure (a step event WAS received) must NOT trigger the from-0
    // retry — it surfaces as an accepted m-1 snapshot (F12: retries are only for
    // failures BEFORE any step event).
    let tl = timeline_of(4);
    let mut store = InMemoryCheckpointStore::new();
    store.save(1, artifacts_for(1, compatible_envelope(1, &tl)));
    let plan = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    );
    let req = plan.into_request(
        JOB,
        REV,
        EPOCH,
        PolicyVersions::default(),
        PlanArtifacts::default(),
    );

    let restore = RestoreConfig {
        restored: true,
        drift: false,
        base_registry: restored_base(BodyId(Uuid::from_u128(0xA0)), BodyId(Uuid::from_u128(0xB0))),
        base_elements: ElementIndex::new(),
    };
    let mut scripts = BTreeMap::new();
    scripts.insert(
        3,
        StepScript::Fail {
            code: OpFailureCode::GeometryInvalid,
        },
    );
    let exec = RegenExecutor::new(FakeEngine::new(scripts).with_restore(restore));
    let mut session = RegenSession::with_timeline(tl);
    let publisher = SnapshotPublisher::new();
    let gate = move || (REV, EPOCH);
    let cancel = CancelToken::new();
    let out = exec
        .run(req, &mut session, &gate, &cancel, &publisher)
        .await;

    let snap = match out {
        Outcome::Published(s) => s,
        other => panic!("op failure → accepted m-1, got {other:?}"),
    };
    assert_eq!(snap.stopped_reason, StoppedReason::OpFailed);
    let log = exec.engine().log();
    assert_eq!(log.plans.len(), 1, "no from-0 retry on a real op failure");
    assert!(
        log.plans[0].base_checkpoint.is_some(),
        "still the checkpoint plan (not stripped)"
    );
    assert_eq!(exec.engine().restore_calls(), 1, "restored once, no retry");
}

/// The base is as valid as the steps a replay from 0 would have executed under the
/// failure, whatever the timeline said about them before.
#[tokio::test]
async fn a_failure_right_above_the_checkpoint_keeps_the_steps_under_it_valid() {
    let tl = timeline_of(4);
    let mut store = InMemoryCheckpointStore::new();
    store.save(1, artifacts_for(1, compatible_envelope(1, &tl)));
    let req = RegenPlanner::plan(
        &tl,
        &DependencyGraph::new(),
        &store.list(),
        RegenRequest::ToEnd { from: 2 },
        &default_ctx(),
    )
    .into_request(
        JOB,
        REV,
        EPOCH,
        PolicyVersions::default(),
        PlanArtifacts::default(),
    );
    let restore = RestoreConfig {
        restored: true,
        drift: false,
        base_registry: restored_base(BodyId(Uuid::from_u128(0xA0)), BodyId(Uuid::from_u128(0xB0))),
        base_elements: ElementIndex::new(),
    };
    let code = OpFailureCode::GeometryInvalid;
    let scripts = BTreeMap::from([(2, StepScript::Fail { code })]);
    let exec = RegenExecutor::new(FakeEngine::new(scripts).with_restore(restore));
    let mut session = RegenSession::with_timeline(tl);
    let publisher = SnapshotPublisher::new();
    let gate = move || (REV, EPOCH);
    let out = exec
        .run(req, &mut session, &gate, &CancelToken::new(), &publisher)
        .await;

    assert!(
        matches!(out, Outcome::Published(_)),
        "accepted, got {out:?}"
    );
    for step in 0..=1 {
        assert_eq!(session.timeline.state(step), Some(&StepState::Valid));
    }
    assert!(matches!(
        session.timeline.state(2),
        Some(StepState::Error { .. })
    ));
    assert_eq!(session.timeline.state(3), Some(&StepState::Dirty));
}

// ─────────────────────────────────────────────────────────────────────────────
// M16 (HISTORY-HARDEN H5) — the stamped `intent.descriptor` enters the
// golden-pinned history-prefix hash, so its JSON KEY ORDER is a wire contract.
// ─────────────────────────────────────────────────────────────────────────────

/// A fillet whose edge ref carries the exact `intent` shape the single writer
/// stamps: the descriptor is the verbatim object the worker's
/// `ElementMapPartition::descriptor_to_json` emits (OCCT enums as ints,
/// `adjacencyHash` as a 16-char hex string — SCHEMA §7.3 / §10).
fn fillet_with_stamped_intent() -> OperationRecord {
    let descriptor = serde_json::json!({
        "shapeType": 6,      // TopAbs_EDGE
        "center": [10.0, 40.0, 0.0],
        "size": 10.0,
        "magnitude": 10.0,
        "surfaceType": 0,    // GeomAbs_Plane
        "curveType": 0,      // GeomAbs_Line
        "normal": [0.0, 0.0, 1.0],
        "tangent": [1.0, 0.0, 0.0],
        "hasNormal": false,
        "hasTangent": true,
        "adjacencyHash": "d41d8cd98f00b204",
    });
    let edge = ElementId::new("el_000000000000000000000000000004a1");
    let op = Operation::Known(KnownOperation::Fillet(FilletParams {
        radius: Scalar::new(2.0),
        edge_ids: vec![edge.clone()],
        edges: vec![ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body: BodyId(Uuid::from_u128(0xB0)),
                element: edge,
                kind: ElementKind::Edge,
                extra: Default::default(),
            }),
            intent: Some(IntentQuery {
                version: 1,
                kind: ElementKind::Edge,
                descriptor,
                extra: Default::default(),
            }),
            anchor: Some(AnchorIntent {
                world_point: Vec3::new_unchecked(10.0, 40.0, 0.0),
                surface_uv: None,
                local_frame: None,
                adjacency_hint: None,
                extra: Default::default(),
            }),
            extra: Default::default(),
        }],
        chain_tangent_edges: false,
        tangent_closure_version: None,
        overflow: None,
        overflow_version: None,
        extra: Default::default(),
    }));
    OperationRecord::new(rid(0x5), 0, "Fillet", op)
}

/// The descriptor is an opaque `serde_json::Value`, so its key order is whatever
/// `serde_json::Map` happens to be — sorted today (a `BTreeMap`; the crate is built
/// WITHOUT the `preserve_order` feature). Enabling that feature anywhere in the
/// dependency graph would silently switch it to insertion order, move every
/// stamped record's bytes, and invalidate every stored checkpoint against a hash
/// nothing else changed. Pinned as exact bytes so the swap cannot land quietly.
#[test]
fn h5_stamped_intent_descriptor_serializes_in_a_pinned_key_order() {
    let rec = fillet_with_stamped_intent();
    let op_json = serde_json::to_string(&rec.op).expect("op serializes");
    assert_eq!(
        op_json,
        concat!(
            r#"{"opType":"Fillet","params":{"radius":{"value":2.0},"#,
            r#""edgeIds":["el_000000000000000000000000000004a1"],"#,
            r#""edges":[{"primary":{"bodyId":"00000000-0000-0000-0000-0000000000b0","#,
            r#""elementId":"el_000000000000000000000000000004a1","kind":"edge"},"#,
            r#""intent":{"version":1,"kind":"edge","descriptor":{"#,
            // ── alphabetical, NOT the insertion order of `descriptor_to_json` ──
            r#""adjacencyHash":"d41d8cd98f00b204","center":[10.0,40.0,0.0],"curveType":0,"#,
            r#""hasNormal":false,"hasTangent":true,"magnitude":10.0,"normal":[0.0,0.0,1.0],"#,
            r#""shapeType":6,"size":10.0,"surfaceType":0,"tangent":[1.0,0.0,0.0]}},"#,
            r#""anchor":{"worldPoint":[10.0,40.0,0.0]}}],"chainTangentEdges":false}}"#,
        ),
        "the stamped descriptor's key order is a wire contract — see the test doc"
    );
}

/// The same record's golden [`history_prefix_hash`] — the value the planner
/// compares against every stored checkpoint and the worker echoes back. It moves
/// only when the canonical wire form of a stamped ref genuinely changes.
#[test]
fn h5_stamped_intent_history_prefix_hash_is_golden() {
    let hash = history_prefix_hash(&[fillet_with_stamped_intent()]);
    assert_eq!(
        hash.to_string(),
        "53b231a27191a637f6bb95d927d8f8765b3c78d0904a6ffbda34fc3dc619ac48"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// WP-T1 (commit N) — a BASE, unthreaded Hole's golden history-prefix hash,
// pinned BEFORE `HoleParams::thread` exists. Commit N+1 adds the field with
// `#[serde(default, skip_serializing_if = "Option::is_none")]`, so a record
// with no `thread` must serialize byte-identically to this one — this hash
// MUST NOT move, and that is the falsifiable half of the byte-identity claim.
// ─────────────────────────────────────────────────────────────────────────────

/// A canonical SIMPLE blind hole (SCHEMA §7.3 `Hole`), independent of
/// `common::op_hole()` (this file has no `mod common;`) but built from the
/// same field values.
fn base_hole_record() -> OperationRecord {
    let op = Operation::Known(KnownOperation::Hole(HoleParams {
        target_body: BodyId(Uuid::from_u128(0xB0D1)),
        face: ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body: BodyId(Uuid::from_u128(0xB0D1)),
                element: ElementId::new("el_face_top"),
                kind: ElementKind::Face,
                extra: Default::default(),
            }),
            intent: None,
            anchor: None,
            extra: Default::default(),
        },
        point: Vec3::new_unchecked(25.0, 10.0, 30.0),
        points: None,
        hole_type: HoleType::Simple,
        diameter: Scalar::new(5.5),
        depth: Some(Scalar::new(20.0)),
        cb_diameter: None,
        cb_depth: None,
        cs_diameter: None,
        cs_angle_deg: None,
        thread: None,
        result_policy_version: Some(HOLE_RESULT_POLICY_VERSION),
        extra: Default::default(),
    }));
    OperationRecord::new(rid(0x605), 0, "Hole 1", op)
}

#[test]
fn hole_base_history_prefix_hash_is_golden() {
    let hash = history_prefix_hash(&[base_hole_record()]);
    assert_eq!(
        hash.to_string(),
        "cf8f35ac17e8c07fc773797df9c26ce403ef68d5c849851a748a06e676e09524"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Kernel-hardening WP-B — the optional `regionAnchor` (SCHEMA §7.3)
// ─────────────────────────────────────────────────────────────────────────────

/// A blind extrude bound to a region, optionally carrying a pick-time anchor.
fn extrude_with_anchor(anchor: Option<[f64; 2]>) -> OperationRecord {
    let mut rec = extrude_record(0x1B, 20.0);
    let Operation::Known(KnownOperation::Extrude(p)) = &mut rec.op else {
        panic!("expected an Extrude")
    };
    p.profile = Some(SketchRegionRef {
        sketch: SketchId(Uuid::from_u128(0x5C)),
        region: RegionId::new("r_cell"),
        region_identity_version: Some(3),
        region_anchor: anchor,
        extra: Default::default(),
    });
    // Re-mint so `inputs` is derived from the profile we just attached (a
    // deserialized record re-derives them, so this is what round-trips).
    OperationRecord::new(rec.record_id, 0, "Extrude", rec.op)
}

/// A PRESENT anchor is a regen input — it changes which cell the op may bind to —
/// so two records differing only in it MUST fingerprint differently. Were it
/// stripped, a re-pick that moved the anchor would silently reuse the checkpoint
/// built from the old cell.
#[test]
fn a_present_region_anchor_moves_the_planner_hash() {
    let none = extrude_with_anchor(None);
    let a = extrude_with_anchor(Some([10.0, 10.0]));
    let b = extrude_with_anchor(Some([10.0, 11.0]));

    assert_ne!(
        history_prefix_hash(std::slice::from_ref(&none)),
        history_prefix_hash(std::slice::from_ref(&a)),
        "adding an anchor changes what the op may bind to"
    );
    assert_ne!(
        history_prefix_hash(std::slice::from_ref(&a)),
        history_prefix_hash(std::slice::from_ref(&b)),
        "moving the anchor changes what the op may bind to"
    );
}

/// …and an ABSENT one is hash-NEUTRAL: it emits no key, so every document
/// authored before the field existed replays byte-identically and keeps its
/// checkpoints. The golden literal is the fence — dropping
/// `skip_serializing_if` on `regionAnchor` would move it, invalidating every
/// stored checkpoint in the field.
#[test]
fn an_absent_region_anchor_is_hash_neutral_and_golden() {
    let none = extrude_with_anchor(None);
    let json = serde_json::to_value(&none).expect("serialize");
    assert!(
        json["params"]["profile"].get("regionAnchor").is_none(),
        "an absent anchor must emit NO key, got {json}"
    );
    // The pre-field on-disk form (no `regionAnchor` anywhere) parses back to the
    // same record and therefore the same fingerprint.
    let legacy: OperationRecord = serde_json::from_value(json).expect("parse");
    assert_eq!(none, legacy, "the pre-field on-disk form round-trips");
    assert_eq!(
        history_prefix_hash(std::slice::from_ref(&none)).to_string(),
        "cc5862b8414702decda9e7ac2cfe4ad8d5cf2c1082b0d84dd99177512d896c9f"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// WP-VE.2 — the expression STRING leaves the planner hash
// ─────────────────────────────────────────────────────────────────────────────

/// The canonical form fingerprints GEOMETRY. A `distance` of
/// `{value: 20, expr: "w*2"}` (post-substitution, so `value` IS what the
/// expression evaluates to) builds exactly the solid a literal `{value: 20}`
/// builds, so the two MUST hash identically.
///
/// Without this, re-typing `20` where `w*2` stood would invalidate every
/// checkpoint from that step down and rebuild geometry that never changed, and
/// the hash would describe a payload (`expr`) the worker never receives.
#[test]
fn an_expression_bound_scalar_hashes_as_the_literal_it_evaluates_to() {
    let literal = extrude_record(0x10, 20.0);
    let mut bound = literal.clone();
    let Operation::Known(KnownOperation::Extrude(p)) = &mut bound.op else {
        panic!("expected an Extrude")
    };
    p.distance = Scalar::with_expr(20.0, "w * 2");

    assert_ne!(literal, bound, "the two records genuinely differ on disk");
    assert_eq!(
        history_prefix_hash(std::slice::from_ref(&literal)),
        history_prefix_hash(std::slice::from_ref(&bound)),
        "the expression text must not reach the hash"
    );
}

/// The strip is registry-driven, so an `Operation::Opaque` frozen node — whose
/// raw payload this core cannot interpret — is untouched even when it happens to
/// carry an `expr` key. A frozen node's byte-stable round-trip is the contract.
#[test]
fn an_opaque_node_carrying_an_expr_key_hashes_unchanged() {
    let raw = serde_json::json!({
        "opType": "FutureOp",
        "params": { "distance": { "value": 20.0, "expr": "w * 2" } }
    });
    let op: Operation = serde_json::from_value(raw.clone()).expect("Opaque");
    assert!(matches!(op, Operation::Opaque(_)));
    let rec = OperationRecord::new(
        onecad_core::ids::RecordId(Uuid::from_u128(0x0FA)),
        0,
        "Frozen",
        op,
    );
    // It round-trips byte-stably, which is what "frozen" means.
    assert_eq!(serde_json::to_value(&rec.op).unwrap(), raw);

    // And its `expr` STILL reaches the hash: changing nothing but that string
    // moves the fingerprint. (For a Known op the same edit is a no-op — that is
    // the sibling test above.)
    let mut other = raw.clone();
    other["params"]["distance"]["expr"] = serde_json::json!("w * 3");
    let other_rec = OperationRecord::new(
        onecad_core::ids::RecordId(Uuid::from_u128(0x0FA)),
        0,
        "Frozen",
        serde_json::from_value(other).expect("Opaque"),
    );
    assert_ne!(
        history_prefix_hash(std::slice::from_ref(&rec)),
        history_prefix_hash(std::slice::from_ref(&other_rec)),
        "an Opaque node's raw payload is hashed verbatim — the strip must not reach it"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// F1 — a DETACHED component's placement is inert provenance, so a binding it
// was lifted from must not survive into the canonical form
// ─────────────────────────────────────────────────────────────────────────────

/// `DetachComponentParams` exposes NO drivable scalars, so the registry-driven
/// strip that keeps an expression out of the hash cannot reach its placement:
/// whatever the detach seam writes is what gets hashed, verbatim. That makes
/// `FrozenPlacement::clear_bindings` — which the seam calls — the thing standing
/// between a lifted `=w*2` and a fingerprint that disagrees with the identical
/// geometry built from the literal.
///
/// This is the DetachComponent counterpart of
/// `an_expression_bound_scalar_hashes_as_the_literal_it_evaluates_to`; it pins
/// the seam rather than the strip, because for this op there is no strip.
#[test]
fn a_detached_placement_hashes_as_the_literal_it_was_bound_to() {
    use onecad_core::document::record::{
        ComponentSourceRef, DetachComponentParams, FrozenPlacement,
    };

    let detach = |placement: FrozenPlacement| {
        OperationRecord::new(
            onecad_core::ids::RecordId(Uuid::from_u128(0x0DE)),
            0,
            "Detach",
            Operation::Known(KnownOperation::DetachComponent(DetachComponentParams {
                source: ComponentSourceRef::Generator {
                    generator_id: "iso4762".into(),
                    generator_version: 1,
                    params: Default::default(),
                    extra: Default::default(),
                },
                placement,
                extra: Default::default(),
            })),
        )
    };
    let literal = FrozenPlacement {
        translate: [Scalar::new(20.0), Scalar::new(0.0), Scalar::new(4.0)],
        rotate: Default::default(),
    };
    let mut bound = FrozenPlacement {
        translate: [
            Scalar::with_expr(20.0, "w * 2"),
            Scalar::new(0.0),
            Scalar::new(4.0),
        ],
        rotate: Default::default(),
    };

    // Straight through, a bound placement really does move the fingerprint —
    // this is the defect the seam exists to prevent, asserted so the test cannot
    // pass vacuously.
    assert_ne!(
        history_prefix_hash(std::slice::from_ref(&detach(bound.clone()))),
        history_prefix_hash(std::slice::from_ref(&detach(literal.clone()))),
        "an unstripped binding is hash-visible on this op"
    );

    // Through the seam, it does not.
    bound.clear_bindings();
    assert_eq!(bound, literal, "the numbers survive, the bindings do not");
    assert_eq!(
        history_prefix_hash(std::slice::from_ref(&detach(bound))),
        history_prefix_hash(std::slice::from_ref(&detach(literal)))
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Kernel-hardening WP-F — the optional Chamfer `referenceFaces` (SCHEMA §7.3)
// ─────────────────────────────────────────────────────────────────────────────

/// An asymmetric chamfer on one edge, optionally naming the adjacent face its
/// `radius` is measured on.
fn chamfer_with_reference_face(face: Option<&str>) -> OperationRecord {
    let body = BodyId(Uuid::from_u128(0xB0));
    let edge = ElementId::new("el_edge");
    let edge_ref = ElementRef {
        import_source_identity: None,
        primary: Some(PrimaryRef {
            body,
            element: edge.clone(),
            kind: ElementKind::Edge,
            extra: Default::default(),
        }),
        intent: None,
        anchor: Some(AnchorIntent {
            world_point: Vec3::new_unchecked(-20.0, 20.0, 10.0),
            surface_uv: None,
            local_frame: None,
            adjacency_hint: None,
            extra: Default::default(),
        }),
        extra: Default::default(),
    };
    let face_ref = |id: &str| ElementRef {
        import_source_identity: None,
        primary: Some(PrimaryRef {
            body,
            element: ElementId::new(id),
            kind: ElementKind::Face,
            extra: Default::default(),
        }),
        intent: None,
        anchor: Some(AnchorIntent {
            world_point: Vec3::new_unchecked(-10.0, 20.0, 10.0),
            surface_uv: None,
            local_frame: None,
            adjacency_hint: None,
            extra: Default::default(),
        }),
        extra: Default::default(),
    };
    let op = Operation::Known(KnownOperation::Chamfer(ChamferParams {
        radius: Scalar::new(4.0),
        distance2: Some(Scalar::new(1.0)),
        angle_deg: None,
        edge_ids: vec![edge.clone()],
        edges: vec![edge_ref],
        reference_faces: face
            .map(|id| {
                vec![ChamferReferenceFace {
                    edge_id: edge,
                    face_id: ElementId::new(id),
                }]
            })
            .unwrap_or_default(),
        reference_face_refs: face.map(|id| vec![face_ref(id)]).unwrap_or_default(),
        chain_tangent_edges: true,
        tangent_closure_version: Some(1),
        overflow: None,
        overflow_version: None,
        extra: Default::default(),
    }));
    OperationRecord::new(rid(0xF00), 0, "Chamfer", op)
}

/// A PRESENT reference face is a regen INPUT — it decides which adjacent face
/// carries the `radius` leg — so two records differing only in it MUST
/// fingerprint differently. Were it stripped, re-picking the reference face
/// would silently reuse the checkpoint built from the OTHER face.
#[test]
fn a_present_chamfer_reference_face_moves_the_planner_hash() {
    let none = chamfer_with_reference_face(None);
    let top = chamfer_with_reference_face(Some("el_top"));
    let wall = chamfer_with_reference_face(Some("el_wall"));

    assert_ne!(
        history_prefix_hash(std::slice::from_ref(&none)),
        history_prefix_hash(std::slice::from_ref(&top)),
        "naming a reference face changes which face the radius leg lands on"
    );
    assert_ne!(
        history_prefix_hash(std::slice::from_ref(&top)),
        history_prefix_hash(std::slice::from_ref(&wall)),
        "moving the reference face changes the geometry"
    );
}

/// …and an ABSENT one is hash-NEUTRAL: it emits no key, so every pre-WP-F
/// document replays byte-identically and keeps its checkpoints. The golden
/// literal is the fence — dropping `skip_serializing_if` on either
/// `referenceFaces` or `referenceFaceRefs` would move it.
#[test]
fn an_absent_chamfer_reference_face_is_hash_neutral_and_golden() {
    let none = chamfer_with_reference_face(None);
    let json = serde_json::to_value(&none).expect("serialize");
    assert!(
        json["params"].get("referenceFaces").is_none(),
        "an absent pair list must emit NO key, got {json}"
    );
    assert!(
        json["params"].get("referenceFaceRefs").is_none(),
        "an absent typed-ref list must emit NO key, got {json}"
    );
    // The pre-field on-disk form parses back to the same record, hence the same
    // fingerprint.
    let legacy: OperationRecord = serde_json::from_value(json).expect("parse");
    assert_eq!(none, legacy, "the pre-field on-disk form round-trips");
    assert_eq!(
        history_prefix_hash(std::slice::from_ref(&none)).to_string(),
        "c5afaf1a0b9947025cf986f9a917dc51a01a9a99230c458d2eb6db39750d320b"
    );
}
