//! R-WP11 chaos gate — the RISKY part. Drives the real [`WorkerManager`] over the
//! built `onecad-worker-stub` (chaos hooks CRASH_ON / HANG_ON / GARBAGE /
//! CRASH_COUNTDOWN) and asserts the lifecycle contract:
//!
//! * crash on a verb mid-plan ⇒ recoverable `Crashed`, **no partial publish**;
//! * hang ⇒ ping timeout ⇒ SIGKILL ⇒ restart;
//! * garbage frame ⇒ restart (no resync) ⇒ backoff exhausted ⇒ Failed;
//! * repeated same-plan crash ⇒ **crash circuit breaker** (poison) ⇒ Failed;
//! * convergence drill: kill mid-plan N× ⇒ the document **always** converges to
//!   the last-valid snapshot, never a partial (parameterized, env-overridable).
//!
//! All gate on the stub binary existing (built by `cargo test --workspace`); a
//! missing binary skips cleanly.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use onecad_core::document::record::{
    BooleanMode, ExtrudeMode, ExtrudeParams, KnownOperation, Operation, OperationRecord,
};
use onecad_core::document::variables::Scalar;
use onecad_core::history::{DependencyGraph, Timeline};
use onecad_core::ids::{DocumentRevision, JobId, RecordId, WorkerEpoch};
use onecad_core::regen::{
    CancelToken, EngineError, Fencing, GeometryEngine, Lod, Outcome, PlanArtifacts, PlanContext,
    PlanEvent, PlanPrepared, PlanRequest, PolicyVersions, RegenExecutor, RegenPlan, RegenPlanner,
    RegenRequest, RegenSession, SnapshotPublisher, TessellateSpec,
};

use onecad_app::worker::manager::{SupervisorConfig, WorkerLifecycle, WorkerState};
use onecad_app::worker::{AdoptingEngine, MeshProvider, WorkerManager};

// ─────────────────────────────────────────────────────────────────────────────
// Harness
// ─────────────────────────────────────────────────────────────────────────────

/// The built stub binary, derived from the test executable's target dir. `None`
/// ⇒ the crate was not built with `--workspace` ⇒ skip.
fn stub_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?; // <target>/debug/deps/<test>
    let deps = exe.parent()?; // deps
    let debug = deps.parent()?; // debug
    let bin = debug.join("onecad-worker-stub");
    bin.exists().then_some(bin)
}

/// A fast supervision policy so chaos drills run in ~1 s, not seconds-per-restart.
/// The ping timeout is kept generous (500 ms) so a *healthy* worker's ping never
/// times out under the CPU contention of the parallel test run (which would
/// SIGKILL it spuriously), while a *hung* worker is still detected in ~1 s.
fn fast_config(binary: PathBuf, envs: Vec<(String, String)>) -> SupervisorConfig {
    SupervisorConfig {
        binary,
        envs,
        ping_interval: Duration::from_millis(100),
        ping_timeout: Duration::from_millis(500),
        max_missed_pings: 2,
        // The §8 wedged-op deadlines, scaled down like everything else here: a job
        // that has emitted nothing for 2 s is wedged for the purposes of these
        // drills. Every stub handler answers in microseconds, so only a hook can
        // reach this; the drills that need a different budget set their own.
        wedge_deadline_execute_plan: Duration::from_millis(2000),
        wedge_deadline_readers: Duration::from_millis(2000),
        wedge_deadline_default: Duration::from_millis(2000),
        backoff: vec![
            Duration::from_millis(10),
            Duration::from_millis(20),
            Duration::from_millis(30),
        ],
        max_rapid_deaths: 3,
        // Short enough for the flap drill to converge quickly, long enough that a
        // single scripted death in the other drills doesn't accumulate to Failed.
        healthy_threshold: Duration::from_millis(300),
        poison_threshold: 3,
        auto_open_session: false,
    }
}

fn extrude_record(seed: u128, distance: f64) -> OperationRecord {
    let op = Operation::Known(KnownOperation::Extrude(ExtrudeParams {
        profile: None,
        distance: Scalar::new(distance),
        draft_angle_deg: Scalar::new(0.0),
        mode: ExtrudeMode::Blind,
        boolean_mode: BooleanMode::NewBody,
        target_body: None,
        target_face: None,
        two_directions: false,
        mode2: ExtrudeMode::Blind,
        distance2: Scalar::new(0.0),
        target_face2: None,
        extra: Default::default(),
    }));
    OperationRecord::new(RecordId(Uuid::from_u128(seed)), 0, "Extrude", op)
}

fn one_extrude_timeline() -> Timeline {
    let mut tl = Timeline::new();
    tl.insert_at_cursor(extrude_record(0x10, 25.0));
    tl
}

fn plan_request(tl: &Timeline, rev: u64, epoch: u64) -> PlanRequest {
    let ctx = PlanContext {
        policy_versions: PolicyVersions::default(),
        occt_fingerprint: "0000000000000000".into(),
    };
    let plan: RegenPlan = RegenPlanner::plan(
        tl,
        &DependencyGraph::new(),
        &[],
        RegenRequest::ToEnd { from: 0 },
        &ctx,
    );
    plan.into_request(
        JobId(Uuid::from_u128(u128::from(rev + 1))),
        DocumentRevision(rev),
        WorkerEpoch(epoch),
        PolicyVersions::default(),
        PlanArtifacts {
            tessellate: Some(TessellateSpec {
                lod: Lod::Coarse,
                include_edges: true,
            }),
        },
    )
}

/// Drives one plan through the executor (atomic prepare/accept) over the WM,
/// enforcing D1 adoption — exactly the app's regen path.
async fn drive(wm: &WorkerManager, tl: &Timeline, rev: u64, epoch: u64) -> Outcome {
    let plan = plan_request(tl, rev, epoch);
    let engine = AdoptingEngine::new(Arc::new(wm.clone()), HashSet::new());
    let executor = RegenExecutor::new(engine);
    let mut session = RegenSession {
        timeline: tl.clone(),
        ..Default::default()
    };
    let publisher = SnapshotPublisher::new();
    let cancel = CancelToken::new();
    let gate = move || (DocumentRevision(rev), WorkerEpoch(epoch));
    executor
        .run(plan, &mut session, &gate, &cancel, &publisher)
        .await
}

/// Drives one `ExecutePlan` directly over the WM (no executor / checkpoint logic),
/// returning the prepared plan or the terminal engine error — used to exercise the
/// worker fencing with hand-built plans (F1/F4).
async fn run_execute(wm: &WorkerManager, plan: PlanRequest) -> Result<PlanPrepared, EngineError> {
    let mut rx = wm.execute_plan(plan).await;
    let mut prepared = None;
    let mut failed = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            PlanEvent::Prepared(p) => prepared = Some(p),
            PlanEvent::Failed(e) => failed = Some(e),
            PlanEvent::Step(_) => {}
        }
    }
    prepared.ok_or_else(|| {
        failed.unwrap_or(EngineError::Protocol {
            message: "plan produced no terminal event".into(),
        })
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Happy path: streaming + prepare + adoption
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn execute_plan_streams_step_and_prepares() {
    let Some(bin) = stub_binary() else {
        eprintln!("skip: stub binary not built");
        return;
    };
    let wm = WorkerManager::spawn(fast_config(bin, vec![]));
    assert!(wm.wait_ready(Duration::from_secs(3)).await, "worker ready");

    let tl = one_extrude_timeline();
    let mut rx = wm.execute_plan(plan_request(&tl, 0, 1)).await;
    let mut steps = 0;
    let mut prepared = false;
    while let Some(ev) = rx.recv().await {
        match ev {
            PlanEvent::Step(s) => {
                steps += 1;
                // body_<opId> adopted to BodyId(opId uuid).
                assert!(!s.body_events.is_empty());
            }
            PlanEvent::Prepared(p) => {
                prepared = true;
                assert_eq!(p.per_step.len(), 1);
                assert_eq!(p.per_step[0].body_ids[0].as_uuid(), Uuid::from_u128(0x10));
            }
            PlanEvent::Failed(e) => panic!("unexpected failure: {e}"),
        }
    }
    assert_eq!(steps, 1, "one planStep per op");
    assert!(prepared, "terminal PlanPrepared");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn executor_publishes_over_wm_stub() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(bin, vec![]));
    assert!(wm.wait_ready(Duration::from_secs(3)).await);
    let tl = one_extrude_timeline();
    let outcome = drive(&wm, &tl, 0, 1).await;
    match outcome {
        Outcome::Published(snap) => assert_eq!(snap.bodies.len(), 1, "extrude body published"),
        other => panic!("expected Published, got {other:?}"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// D5: sequential replay-from-0 regens (edit → regen → edit → regen). Every regen
// the RegenPlanner emits is a from-0 plan (empty-anchor base); after cycle 1's
// accept the stub head token is nonzero, so a strict head-hash fence would reject
// cycle 2. D5 makes a from-0 plan always base-valid, so both cycles publish and the
// second REPLACES the head wholesale (both bodies, no stale from cycle 1).
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sequential_from_zero_regens_both_publish_wholesale() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(bin, vec![]));
    assert!(wm.wait_ready(Duration::from_secs(3)).await);

    // Cycle 1 — one extrude, from-0 plan (empty anchor), revision 0. Publishes and
    // advances the stub head hash past the empty anchor on accept.
    let mut tl = one_extrude_timeline(); // op 0x10
    let out1 = drive(&wm, &tl, 0, 1).await;
    let snap1 = match out1 {
        Outcome::Published(s) => s,
        other => panic!("cycle 1 must publish: {other:?}"),
    };
    assert_eq!(snap1.bodies.len(), 1, "cycle 1 publishes one body");

    // "Edit": append a second extrude, bump the revision. The planner STILL emits a
    // from-0 plan (empty anchor) — but the stub head hash is now nonzero. Pre-D5 this
    // fence-rejected (EngineFailed); D5 makes it base-valid, so cycle 2 publishes.
    tl.insert_at_cursor(extrude_record(0x11, 10.0)); // op 0x11
    let out2 = drive(&wm, &tl, 1, 1).await;
    let snap2 = match out2 {
        Outcome::Published(s) => s,
        other => panic!("cycle 2 (from-0 after head advanced) must publish (D5): {other:?}"),
    };
    // Wholesale replace: the published set is plan 2's output (both extrudes) — the
    // D1 uniqueness check re-created body_<op 0x10> (present in the cycle-1 head)
    // WITHOUT a false-positive collision (from-0 base is empty, so `existing` is
    // empty; only in-plan duplicates are rejected).
    assert_eq!(
        snap2.bodies.len(),
        2,
        "cycle 2 publishes both bodies (wholesale)"
    );
    let ids: HashSet<Uuid> = snap2.bodies.iter().map(|b| b.body.as_uuid()).collect();
    assert!(
        ids.contains(&Uuid::from_u128(0x10)) && ids.contains(&Uuid::from_u128(0x11)),
        "cycle 2 head = {{body_0x10, body_0x11}}, got {ids:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Mesh bulk assembly (inline + chunked) + MESH1 validation + credit
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_mesh_inline_validates_mesh1() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(bin, vec![]));
    assert!(wm.wait_ready(Duration::from_secs(3)).await);
    let body = onecad_core::ids::BodyId(Uuid::from_u128(0x10));
    let bytes = wm
        .fetch_mesh(body, Lod::Coarse, onecad_core::ids::SnapshotId(1))
        .await
        .expect("inline mesh");
    // The WM already ran validate_mesh_blob; re-assert the magic here.
    assert_eq!(&bytes[0..4], &[0x48, 0x53, 0x45, 0x4D], "MESH1 magic");
    assert!(onecad_protocol::mesh::validate_mesh_blob(&bytes).is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_mesh_chunked_assembles_and_verifies_sha() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(
        bin,
        vec![("ONECAD_STUB_CHUNKED_MESH".into(), "1".into())],
    ));
    assert!(wm.wait_ready(Duration::from_secs(3)).await);
    let body = onecad_core::ids::BodyId(Uuid::from_u128(0x11));
    let bytes = wm
        .fetch_mesh(body, Lod::Fine, onecad_core::ids::SnapshotId(1))
        .await
        .expect("chunked mesh reassembled + sha-verified");
    assert!(onecad_protocol::mesh::validate_mesh_blob(&bytes).is_ok());
    assert_eq!(bytes[0x1C], 2, "fine lod byte round-trips through chunks");
}

// ─────────────────────────────────────────────────────────────────────────────
// Chaos: crash mid-plan (no partial publish)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_on_execute_plan_never_publishes_partial() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(
        bin,
        vec![("ONECAD_STUB_CRASH_ON".into(), "ExecutePlan".into())],
    ));
    assert!(wm.wait_ready(Duration::from_secs(3)).await);
    let tl = one_extrude_timeline();
    let outcome = drive(&wm, &tl, 0, 1).await;
    match outcome {
        Outcome::EngineFailed(EngineError::Crashed { .. }) => {}
        other => panic!("crash must yield EngineFailed(Crashed), not a publish: {other:?}"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Chaos: a WEDGED op (deadline) vs an UNRESPONSIVE process (ping rule) — SCHEMA §8
// ─────────────────────────────────────────────────────────────────────────────

/// Collects the restart reasons announced within `budget`, stopping at the first
/// one containing `wanted` (so a passing drill does not wait out the budget). The
/// whole list comes back either way, because WHICH death was reported is the thing
/// under test: a wedge reported as a ping timeout sends a reader looking for a dead
/// process instead of a deadlocked kernel call.
async fn restart_reasons(
    life: &mut tokio::sync::broadcast::Receiver<WorkerLifecycle>,
    budget: Duration,
    wanted: &str,
) -> Vec<String> {
    let deadline = tokio::time::Instant::now() + budget;
    let mut reasons = Vec::new();
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), life.recv()).await {
            Ok(Ok(WorkerLifecycle::Restarting { reason, .. })) => {
                let hit = reason.contains(wanted);
                reasons.push(reason);
                if hit {
                    break;
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) => break,
            Err(_) => {} // no event this slice; keep waiting out the budget
        }
    }
    reasons
}

/// WP-H drill (c): an op that WEDGES — the stub's kernel lane never returns —
/// while the PROCESS stays responsive, its status thread answering every
/// `GetWorkerHead` and reporting the stuck job in `inflight`.
///
/// The ping rule cannot see this: every ping is answered. What kills it is the §8
/// wall deadline on `inflight.sinceProgressMs`, and the death must be its OWN
/// reason naming the verb and both measured ages.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hang_on_execute_plan_dies_by_the_wedge_deadline() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(
        bin,
        vec![("ONECAD_STUB_HANG_ON".into(), "ExecutePlan".into())],
    ));
    let mut life = wm.subscribe();
    assert!(wm.wait_ready(Duration::from_secs(3)).await);

    let tl = one_extrude_timeline();
    let started = std::time::Instant::now();
    let outcome = drive(&wm, &tl, 0, 1).await;
    assert!(
        matches!(outcome, Outcome::EngineFailed(EngineError::Crashed { .. })),
        "a wedge SIGKILL is an abnormal exit: the plan fails as Crashed, got {outcome:?}"
    );
    let reasons = restart_reasons(&mut life, Duration::from_secs(5), "wedged").await;
    eprintln!(
        "wedge drill: resolved in {} ms; restarts={reasons:?}",
        started.elapsed().as_millis()
    );
    let wedge = reasons
        .iter()
        .find(|r| r.contains("wedged"))
        .unwrap_or_else(|| panic!("a wedged op must announce a WEDGE restart, got {reasons:?}"));
    assert!(
        wedge.contains("ExecutePlan"),
        "the wedge reason must name the verb that stopped moving: {wedge}"
    );
    assert!(
        wedge.contains("since progress"),
        "the wedge reason must carry the measured ages: {wedge}"
    );
    assert!(
        !wedge.contains("ping timeout"),
        "a wedge is a DISTINCT death, never reported as a ping timeout: {wedge}"
    );
}

/// WP-H drill (d), the other half of the same rule: a process answering NOTHING —
/// the stub's READER thread itself is parked, so not even the status lane sees a
/// frame — is still killed by the 5 s × 2 ping rule. The wedge deadline did not
/// replace that rule; it sits behind it, for the case where the process is alive
/// and the OP is not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unresponsive_process_still_dies_by_missed_pings() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(
        bin,
        vec![("ONECAD_STUB_DEAF_ON".into(), "ExecutePlan".into())],
    ));
    let mut life = wm.subscribe();
    assert!(wm.wait_ready(Duration::from_secs(3)).await);

    let tl = one_extrude_timeline();
    let outcome = drive(&wm, &tl, 0, 1).await;
    assert!(
        matches!(outcome, Outcome::EngineFailed(EngineError::Crashed { .. })),
        "hung plan resolves via SIGKILL → Crashed: {outcome:?}"
    );
    let reasons = restart_reasons(&mut life, Duration::from_secs(5), "hung").await;
    eprintln!("deaf drill: restarts={reasons:?}");
    assert!(
        reasons.iter().any(|r| r.contains("ping timeout")),
        "a worker answering nothing → ping timeout → SIGKILL restart, got {reasons:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Chaos: garbage frame → restart (no resync) → backoff exhausted → Failed
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn garbage_frame_restarts_then_fails_after_backoff() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(
        bin,
        vec![("ONECAD_STUB_GARBAGE".into(), "1".into())],
    ));
    // Every connect sees a bad-magic frame → handshake fails → backoff → Failed.
    let mut failed = false;
    for _ in 0..100 {
        if wm.state() == WorkerState::Failed {
            failed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(failed, "garbage frames must exhaust backoff → Failed");
    assert!(!wm.wait_ready(Duration::from_millis(50)).await);
}

// ─────────────────────────────────────────────────────────────────────────────
// Chaos: poison / crash circuit breaker on repeated same-plan crash
// ─────────────────────────────────────────────────────────────────────────────

/// F3: a plan that repeatedly crashes the worker on the SAME op trips its
/// crashing-op circuit; the poisoned plan then **fails fast without dispatch**, the
/// worker is **not** killed (state != Failed), and a DIFFERENT plan still runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn poisoned_plan_fails_fast_and_a_different_plan_still_runs() {
    let Some(bin) = stub_binary() else {
        return;
    };
    // Crash ONLY on plan A's op (RecordId 0x10) so its crashing-op key poisons; a
    // high flap budget isolates the circuit behaviour from the F2 rapid-death cap.
    let op_a = Uuid::from_u128(0x10).to_string();
    let mut config = fast_config(bin, vec![("ONECAD_STUB_CRASH_ON_OP".into(), op_a)]);
    config.poison_threshold = 3;
    config.max_rapid_deaths = 100;
    let wm = WorkerManager::spawn(config);
    let mut life = wm.subscribe();
    let tl_a = one_extrude_timeline(); // op 0x10

    // Drive plan A until its crash circuit opens.
    let mut circuit_open = false;
    for _ in 0..20 {
        let _ = wm.wait_ready(Duration::from_millis(400)).await;
        let outcome = drive(&wm, &tl_a, 0, 1).await;
        assert!(
            matches!(outcome, Outcome::EngineFailed(_)),
            "crashing plan never publishes: {outcome:?}"
        );
        while let Ok(ev) = life.try_recv() {
            if matches!(ev, WorkerLifecycle::CircuitOpen { .. }) {
                circuit_open = true;
            }
        }
        if circuit_open {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        circuit_open,
        "repeated same-op crash trips the crash circuit (CircuitOpen)"
    );

    // The poisoned plan now fails FAST without dispatch (never crashes the worker),
    // and the worker is NOT Failed — the circuit does not kill it (F3).
    let fast = drive(&wm, &tl_a, 0, 1).await;
    assert!(
        matches!(&fast, Outcome::EngineFailed(EngineError::Crashed { message }) if message.contains("circuit")),
        "poisoned plan fails fast (circuit), got {fast:?}"
    );
    // DEV-OBSERVABILITY: an open circuit must say WHY it opened. The poison entry
    // keeps the last crash message and the fail-fast error carries it, so a
    // postmortem does not have to correlate back to the crash by hand.
    assert!(
        matches!(&fast, Outcome::EngineFailed(EngineError::Crashed { message }) if message.contains("last crash:")),
        "the fail-fast error carries the last crash message, got {fast:?}"
    );
    assert_ne!(
        wm.state(),
        WorkerState::Failed,
        "the worker stays alive after a poison (F3)"
    );

    // A DIFFERENT plan (op 0x20 — not the crashing op) still executes to a publish,
    // proving the worker was kept alive to serve other work.
    let mut tl_b = Timeline::new();
    tl_b.insert_at_cursor(extrude_record(0x20, 25.0));
    assert!(
        wm.wait_ready(Duration::from_secs(1)).await,
        "worker still alive to serve plan B"
    );
    let outcome_b = drive(&wm, &tl_b, 0, 1).await;
    assert!(
        matches!(outcome_b, Outcome::Published(_)),
        "a different plan still executes after the poison (F3): {outcome_b:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Convergence drill: kill mid-plan N× → always converges, never partial
// ─────────────────────────────────────────────────────────────────────────────

async fn newer_ready_epoch(
    lifecycle: &mut tokio::sync::broadcast::Receiver<WorkerLifecycle>,
    failed: WorkerEpoch,
) -> WorkerEpoch {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match lifecycle
                .recv()
                .await
                .expect("worker lifecycle channel remains live")
            {
                WorkerLifecycle::Ready { epoch, .. } if epoch > failed.0 => {
                    return WorkerEpoch(epoch)
                }
                WorkerLifecycle::Failed { reason } => {
                    panic!("worker failed after {failed:?}: {reason}")
                }
                WorkerLifecycle::CircuitOpen { key } => {
                    panic!("unexpected circuit after {failed:?}: {key}")
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("worker did not announce Ready newer than {failed:?} within 2s"))
}

#[tokio::test]
async fn convergence_wait_requires_a_new_ready_epoch() {
    use std::{
        future::{poll_fn, Future},
        task::Poll,
    };
    let (sender, mut receiver) = tokio::sync::broadcast::channel(8);
    sender
        .send(WorkerLifecycle::Ready {
            epoch: 7,
            fingerprint: "test".into(),
        })
        .unwrap();
    let waiting = newer_ready_epoch(&mut receiver, WorkerEpoch(7));
    tokio::pin!(waiting);
    assert!(matches!(
        poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await,
        Poll::Pending
    ));
    sender
        .send(WorkerLifecycle::Restarting {
            epoch: 8,
            reason: "scripted death".into(),
        })
        .unwrap();
    assert!(matches!(
        poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await,
        Poll::Pending
    ));
    sender
        .send(WorkerLifecycle::Ready {
            epoch: 8,
            fingerprint: "test".into(),
        })
        .unwrap();
    assert_eq!(waiting.await, WorkerEpoch(8));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn convergence_drill_kill_mid_plan_repeatedly() {
    let Some(bin) = stub_binary() else {
        return;
    };
    // CI-friendly default 25; env-overridable to 100 for the heavy drill.
    let iters: u32 = std::env::var("ONECAD_CONVERGENCE_ITERS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(25);

    // A persisted countdown so a restarted worker crashes `iters` times then
    // succeeds (the counter survives process restarts).
    let dir = tempfile::tempdir().unwrap();
    let counter = dir.path().join("countdown");
    std::fs::write(&counter, iters.to_string()).unwrap();

    let mut config = fast_config(
        bin,
        vec![(
            "ONECAD_STUB_CRASH_COUNTDOWN".into(),
            counter.to_string_lossy().into_owned(),
        )],
    );
    config.poison_threshold = iters + 100; // never trip the circuit during the drill.
    config.max_rapid_deaths = iters + 100; // never trip the F2 flap cap on the scripted crashes.
                                           // Quiesce liveness pinging so load cannot add idle-worker deaths; scripted
                                           // death detection rides child-exit, and the persisted countdown proves kills.
    config.ping_interval = Duration::from_secs(30);
    let wm = WorkerManager::spawn(config);
    let mut lifecycle = wm.subscribe();
    assert!(
        wm.wait_ready(Duration::from_secs(2)).await,
        "initial worker ready"
    );
    let tl = one_extrude_timeline();

    let mut crashes = 0u32;
    let mut published = false;
    // Dispatch again only after a newer Ready event, not the dead epoch's level state.
    for attempt in 0..(iters + 20) {
        let epoch = wm.epoch();
        let outcome = drive(&wm, &tl, 0, 1).await;
        match outcome {
            Outcome::Published(snap) => {
                assert_eq!(snap.bodies.len(), 1, "converged to the last-valid snapshot");
                // F6: assert the surviving body's IDENTITY, not just the count — the
                // extrude op (RecordId 0x10) mints body_<opId>, adopted to BodyId(0x10).
                assert_eq!(
                    snap.bodies[0].body,
                    onecad_core::ids::BodyId(Uuid::from_u128(0x10)),
                    "converged body keeps the deterministic body_<opId> identity"
                );
                published = true;
                break;
            }
            Outcome::EngineFailed(
                EngineError::Crashed { .. } | EngineError::NotConnected { .. },
            ) => {
                crashes += 1;
                eprintln!(
                    "convergence attempt={attempt} failed_epoch={epoch:?} state={:?} remaining={}",
                    wm.state(),
                    std::fs::read_to_string(&counter).unwrap()
                );
                newer_ready_epoch(&mut lifecycle, epoch).await;
            }
            other => panic!("partial/unexpected outcome mid-drill: {other:?}"),
        }
    }
    let remaining = std::fs::read_to_string(&counter).unwrap();
    assert!(published, "document must converge after {iters} kills; failures={crashes}, remaining={remaining}, epoch={:?}, state={:?}", wm.epoch(), wm.state());
    assert_eq!(
        remaining.trim(),
        "0",
        "all scripted mid-plan kills must execute"
    );
    // Atomicity ("never a partial publish") is enforced by the loop's match arm,
    // which panics on any outcome that is neither a publish nor a lost worker. The count is `>=`
    // because a loaded machine can add a connection loss on top of the scripted
    // deaths; the persisted countdown independently proves all scripted kills ran.
    assert!(
        crashes >= iters,
        "survived at least {iters} mid-plan kills (saw {crashes})"
    );
    wm.shutdown().await;
}

// ─────────────────────────────────────────────────────────────────────────────
// F1/D4 + F4: the fencing stub now fences workerEpoch + expectedBaseHash (the gate
// is no longer blind), but NEVER documentRevision — a post-edit regen with a higher
// documentRevision succeeds and the head adopts it.
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stub_fences_epoch_and_hash_but_not_revision() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(bin, vec![]));
    assert!(wm.wait_ready(Duration::from_secs(3)).await);

    // Cycle 1: op0 at revision 0 (from-0, expectedBaseHash = empty). Establishes the
    // stub's fencing baseline (epoch 1, head hash h0 after accept).
    let mut tl = Timeline::new();
    tl.insert_at_cursor(extrude_record(0x10, 25.0));
    let plan1 = plan_request(&tl, 0, 1);
    let job1 = plan1.job_id;
    run_execute(&wm, plan1).await.expect("cycle 1 prepares");
    wm.accept_prepared(
        job1,
        Fencing {
            document_revision: DocumentRevision(0),
            worker_epoch: WorkerEpoch(1),
        },
    )
    .await
    .expect("accept cycle 1");

    // Build an incremental cycle-2 plan (op1 only, expectedBaseHash chained to cycle
    // 1's echo). V1 has no checkpoint plumbing, so hand-build the plan the way a
    // checkpoint-accelerated regen would (the worker replays op1 on its live state).
    tl.insert_at_cursor(extrude_record(0x11, 10.0));
    let incremental = |rev: u64, epoch: u64| {
        let mut p = plan_request(&tl, rev, epoch); // from-0 two-op plan
        let h0 = p.prefix_hashes[0].clone();
        let h01 = p.prefix_hashes[1].clone();
        p.ops.drain(0..1);
        p.expected_base_hash = h0;
        p.prefix_hashes = vec![h01];
        p.target_step = 1;
        p
    };

    // F4 negative: a wrong workerEpoch is FENCED (the gate is no longer blind).
    let mut bad_epoch = incremental(1, 99);
    bad_epoch.job_id = JobId(Uuid::from_u128(90));
    assert!(
        matches!(
            run_execute(&wm, bad_epoch).await,
            Err(EngineError::Protocol { .. })
        ),
        "a wrong workerEpoch must be fenced (F4)"
    );

    // F4 negative: a wrong INCREMENTAL expectedBaseHash is FENCED. The wrong value
    // must be NONZERO (not the empty anchor) — under D5 an empty-anchor plan is a
    // from-0 plan and is always base-valid (the from-0 exemption), so only a nonzero
    // hash that differs from the head exercises the strict head-hash fence.
    let mut bad_hash = incremental(1, 1);
    bad_hash.job_id = JobId(Uuid::from_u128(91));
    bad_hash.expected_base_hash = onecad_core::regen::HistoryPrefixHash::new(
        "deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef0",
    ); // nonzero, != head h0 and != the empty anchor
    assert!(
        matches!(
            run_execute(&wm, bad_hash).await,
            Err(EngineError::Protocol { .. })
        ),
        "a wrong (nonzero) incremental expectedBaseHash must be fenced (F4/D5)"
    );

    // F1 positive: documentRevision 1 (> head 0) is NOT fenced — it prepares +
    // accepts, and the head ADOPTS revision 1 (D4).
    let plan2 = incremental(1, 1);
    let job2 = plan2.job_id;
    run_execute(&wm, plan2)
        .await
        .expect("post-edit regen (documentRevision 1 > head 0) prepares — not fenced (F1)");
    let accept2 = wm
        .accept_prepared(
            job2,
            Fencing {
                document_revision: DocumentRevision(1),
                worker_epoch: WorkerEpoch(1),
            },
        )
        .await
        .expect("accept cycle 2");
    assert_eq!(
        accept2.document_revision,
        DocumentRevision(1),
        "the worker head adopts the plan's documentRevision (D4)"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// F2: connect-then-die flaps count toward a strike budget → Failed (no forever loop).
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_then_die_exhausts_flap_budget() {
    let Some(bin) = stub_binary() else {
        return;
    };
    // The stub exits 0 right after the hello: each connect → Ready → immediate death.
    // The unified flap counter (max_rapid_deaths = 3) must reach Failed instead of
    // restarting forever.
    let wm = WorkerManager::spawn(fast_config(
        bin,
        vec![("ONECAD_STUB_EXIT_AFTER_HELLO".into(), "1".into())],
    ));
    let mut failed = false;
    for _ in 0..200 {
        if wm.state() == WorkerState::Failed {
            failed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        failed,
        "connect-then-die must exhaust the flap budget → Failed (F2)"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// F6: the restart hook fires on the post-restart READY transition (live conn), not
// at death (conn == None) — so an enqueued replay dispatches instead of racing.
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restart_hook_fires_on_ready_not_at_death() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(
        bin,
        vec![("ONECAD_STUB_EXIT_AFTER_HELLO".into(), "1".into())],
    ));
    let observed = Arc::new(std::sync::Mutex::new(Vec::<WorkerState>::new()));
    let obs = observed.clone();
    let wm2 = wm.clone();
    // The hook records the worker state at the instant it fires. If it fired at death
    // the state would be Restarting (conn None); on the Ready transition it is Ready.
    wm.set_restart_hook(Arc::new(move |_epoch| {
        obs.lock().unwrap().push(wm2.state());
    }));

    // Let it flap until the budget is exhausted.
    for _ in 0..200 {
        if wm.state() == WorkerState::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let states = observed.lock().unwrap().clone();
    assert!(
        !states.is_empty(),
        "the restart hook fired on at least one restart"
    );
    assert!(
        states.iter().all(|s| *s == WorkerState::Ready),
        "the restart hook fires on the READY transition (F6), got {states:?}"
    );
}

/// ONECAD-536: every Ready fires exactly ONE hook — the ready hook for the
/// manager's first life, the restart hook for every life after a death — so the
/// owed-geometry replay and the restart replay can never both be enqueued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_ready_fires_one_hook_and_only_the_first_is_the_ready_hook() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let wm = WorkerManager::spawn(fast_config(
        bin,
        vec![("ONECAD_STUB_EXIT_AFTER_HELLO".into(), "1".into())],
    ));
    // Subscribed and hooked before the stub process can have spawned, so the
    // first life's Ready is observed by both.
    let mut lifecycle = wm.subscribe();
    let ready = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let restart = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (r, s) = (ready.clone(), restart.clone());
    wm.set_ready_hook(Arc::new(move |_epoch| {
        r.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));
    wm.set_restart_hook(Arc::new(move |_epoch| {
        s.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));

    for _ in 0..200 {
        if wm.state() == WorkerState::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(wm.state(), WorkerState::Failed, "the flap budget ran out");
    // Both hooks fire synchronously right after their Ready is emitted, so by
    // Failed every Ready has fired its hook.
    let mut readies = 0;
    while let Ok(event) = lifecycle.try_recv() {
        if matches!(event, WorkerLifecycle::Ready { .. }) {
            readies += 1;
        }
    }
    let (ready, restart) = (
        ready.load(std::sync::atomic::Ordering::SeqCst),
        restart.load(std::sync::atomic::Ordering::SeqCst),
    );
    assert!(readies >= 2, "the stub connected more than once: {readies}");
    assert_eq!(ready, 1, "only the first Ready is not a restart");
    assert_eq!(
        ready + restart,
        readies,
        "exactly one hook per Ready ({ready} ready + {restart} restart)"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// F5: a gapped / overlapping chunk stream is rejected (StreamAcc gap-detection),
// never silently zero-filled.
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_mesh_gapped_or_overlapping_chunks_are_rejected() {
    let Some(bin) = stub_binary() else {
        return;
    };
    for mode in ["gap", "overlap"] {
        let wm = WorkerManager::spawn(fast_config(
            bin.clone(),
            vec![
                ("ONECAD_STUB_CHUNKED_MESH".into(), "1".into()),
                ("ONECAD_STUB_CHUNKED_MESH_GAP".into(), mode.into()),
            ],
        ));
        assert!(wm.wait_ready(Duration::from_secs(3)).await);
        let body = onecad_core::ids::BodyId(Uuid::from_u128(0x12));
        let res = wm
            .fetch_mesh(body, Lod::Fine, onecad_core::ids::SnapshotId(1))
            .await;
        assert!(
            res.is_err(),
            "a {mode} mesh stream must be rejected (F5), got {res:?}"
        );
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// WP-H drill (a): a SLOW but LIVE op must not be SIGKILLed by the liveness rules
// ─────────────────────────────────────────────────────────────────────────────

/// A long-running op that is still ALIVE — the worker answers its status lane, and
/// the job streams `progress` frames the whole time — must be allowed to finish.
///
/// This is the drill that H0 measured RED: with the ping serialised behind the
/// kernel job, a 4 s op was SIGKILLed at ~1.2 s and its plan resolved
/// `EngineFailed(Crashed)` (finding session-executor-1). Two independent things
/// make it green, and the numbers are chosen so BOTH must hold:
///
/// * the status lane answers every ping, so `missed` never climbs — otherwise the
///   ping rule kills at ~1.2 s;
/// * the wedge deadline is measured from the last progress frame, not from the
///   job's start, so a 6 s op that reports every 500 ms never approaches its 2 s
///   budget — otherwise the wedge rule kills at ~2 s. `ageMs` would be 6 000.
///
/// The op is THREE times its own wedge budget and the cadence a QUARTER of it:
/// enough headroom that CPU contention cannot flip the result, and short enough
/// that this drill does not hold a worker (and a `wait_ready` queue) for the whole
/// run of its neighbours.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_op_streaming_progress_is_not_killed() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let mut config = fast_config(
        bin,
        vec![
            ("ONECAD_STUB_SLOW_ON".into(), "ExecutePlan".into()),
            ("ONECAD_STUB_SLOW_MS".into(), "6000".into()),
            ("ONECAD_STUB_PROGRESS_EVERY_MS".into(), "500".into()),
        ],
    );
    config.ping_interval = Duration::from_millis(200);
    config.ping_timeout = Duration::from_millis(500);
    config.max_missed_pings = 2;
    // Four times the progress cadence and three times SHORTER than the op: the op
    // survives only because progress resets the clock.
    config.wedge_deadline_execute_plan = Duration::from_secs(2);
    let wm = WorkerManager::spawn(config);
    let mut life = wm.subscribe();
    assert!(wm.wait_ready(Duration::from_secs(3)).await);

    let tl = one_extrude_timeline();
    let started = std::time::Instant::now();
    let outcome = drive(&wm, &tl, 0, 1).await;
    let elapsed = started.elapsed();

    let mut restarts: Vec<String> = Vec::new();
    while let Ok(ev) = life.try_recv() {
        if let WorkerLifecycle::Restarting { reason, .. } = ev {
            restarts.push(reason);
        }
    }
    eprintln!(
        "slow-op drill: op budget 6000 ms, progress every 500 ms, ping budget ~1200 ms, \
         wedge budget 2000 ms; resolved in {} ms as {outcome:?}; restarts={restarts:?}",
        elapsed.as_millis()
    );

    assert!(
        restarts.is_empty(),
        "a worker that is answering AND streaming progress was restarted: {restarts:?} after \
         {} ms",
        elapsed.as_millis()
    );
    match outcome {
        Outcome::Published(snap) => assert_eq!(snap.bodies.len(), 1, "the slow plan published"),
        other => panic!(
            "a 6000 ms op that reports progress must complete, not die at a liveness budget; \
             got {other:?} after {} ms",
            elapsed.as_millis()
        ),
    }
}

/// WP-H drill (b): a SILENT op inside its deadline survives too.
///
/// The complement of the drill above and of the wedge drill: this op emits nothing
/// at all, so `sinceProgressMs` climbs with `ageMs` exactly as a wedged job's does
/// — the ONLY thing separating it from the SIGKILLed one is that it finishes
/// first. Without it, "the wedge rule kills silent ops" would pass just as well as
/// "the wedge rule kills silent ops that overrun".
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_silent_op_within_deadline_survives() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let mut config = fast_config(
        bin,
        vec![
            ("ONECAD_STUB_SLOW_ON".into(), "ExecutePlan".into()),
            ("ONECAD_STUB_SLOW_MS".into(), "3000".into()),
            // 0 = silent: the op still takes its full time, emitting nothing.
            ("ONECAD_STUB_PROGRESS_EVERY_MS".into(), "0".into()),
        ],
    );
    config.ping_interval = Duration::from_millis(200);
    config.ping_timeout = Duration::from_millis(500);
    config.max_missed_pings = 2;
    config.wedge_deadline_execute_plan = Duration::from_secs(5);
    let wm = WorkerManager::spawn(config);
    let mut life = wm.subscribe();
    assert!(wm.wait_ready(Duration::from_secs(3)).await);

    let tl = one_extrude_timeline();
    let started = std::time::Instant::now();
    let outcome = drive(&wm, &tl, 0, 1).await;
    let elapsed = started.elapsed();

    let mut restarts: Vec<String> = Vec::new();
    while let Ok(ev) = life.try_recv() {
        if let WorkerLifecycle::Restarting { reason, .. } = ev {
            restarts.push(reason);
        }
    }
    eprintln!(
        "silent-op drill: 3000 ms silent op under a 5000 ms wedge budget; resolved in {} ms as \
         {outcome:?}; restarts={restarts:?}",
        elapsed.as_millis()
    );
    assert!(
        restarts.is_empty(),
        "a silent op INSIDE its deadline must not be killed: {restarts:?}"
    );
    assert!(
        matches!(outcome, Outcome::Published(_)),
        "the silent plan must publish, got {outcome:?}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// WP-H drill (f): the reader snapshot fence retries the head exactly once
// ─────────────────────────────────────────────────────────────────────────────

/// SCHEMA §7.6: a `Tessellate` that names a `snapshotId` the worker no longer has
/// at head is refused `STALE_PREVIEW`. Rust re-reads the head ONCE and re-issues,
/// so a mesh request that merely lost a race is invisible to the caller — but it
/// does NOT loop: a second refusal is surfaced, and the mesh cache (which only
/// ever `put`s on an `Ok`) keeps whatever it already had rather than blanking.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_snapshot_tessellate_retries_once_then_surfaces() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let body = onecad_core::ids::BodyId(Uuid::from_u128(0x10));

    // ONE stale answer: absorbed by the re-read, the caller gets its mesh.
    let wm = WorkerManager::spawn(fast_config(
        bin.clone(),
        vec![
            ("ONECAD_STUB_STALE_ON".into(), "Tessellate".into()),
            ("ONECAD_STUB_STALE_TIMES".into(), "1".into()),
        ],
    ));
    assert!(wm.wait_ready(Duration::from_secs(3)).await);
    let bytes = wm
        .fetch_mesh(body, Lod::Coarse, onecad_core::ids::SnapshotId(7))
        .await
        .expect("one STALE_PREVIEW must be absorbed by the single head re-read");
    assert!(
        onecad_protocol::mesh::validate_mesh_blob(&bytes).is_ok(),
        "the retry serves a real MESH1 blob"
    );
    wm.shutdown().await;

    // TWO stale answers: the retry is spent, so the refusal reaches the caller as
    // the stalePreview op failure (there is no dedicated EngineError variant).
    let wm2 = WorkerManager::spawn(fast_config(
        bin,
        vec![
            ("ONECAD_STUB_STALE_ON".into(), "Tessellate".into()),
            ("ONECAD_STUB_STALE_TIMES".into(), "2".into()),
        ],
    ));
    assert!(wm2.wait_ready(Duration::from_secs(3)).await);
    let err = wm2
        .fetch_mesh(body, Lod::Coarse, onecad_core::ids::SnapshotId(7))
        .await
        .expect_err("a SECOND stale answer must surface, not retry again");
    assert!(
        matches!(
            err,
            EngineError::OpFailed {
                code: onecad_core::regen::OpFailureCode::StalePreview,
                ..
            }
        ),
        "the surfaced error must be the stalePreview op failure, got {err:?}"
    );
    wm2.shutdown().await;
}

/// The WRITER half of the same fence, and the asymmetry is the point: SCHEMA §7.8
/// refuses a stale write with NOTHING written, and Rust surfaces that refusal on
/// the FIRST answer instead of re-issuing at the fresh head.
///
/// A retry would be a silent correctness hole, not a convenience. Each writer's
/// arguments were derived from the snapshot it named — `ExportStep`'s `faceColors`
/// are TopoKeys resolved against that snapshot, `ExportGeometry`'s single-solid
/// invariant was verified on it — so re-issuing them at head N+1 writes a file
/// whose contents were never checked against what it claims to be. Only the
/// command layer can re-derive them, so only the command layer may retry.
///
/// Both halves run with `STALE_TIMES=1`, which is what makes them discriminating:
/// a retry would find the hook spent and SUCCEED, so `Ok` here means the retry
/// came back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_snapshot_writers_surface_without_retrying() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let tmp = tempfile::tempdir().expect("scratch dir");
    let body = onecad_core::ids::BodyId(Uuid::from_u128(0x10));
    let fence = Some(onecad_core::ids::SnapshotId(7));

    // ExportGeometry: a verb the stub really serves, so a retry would return Ok.
    let wm = WorkerManager::spawn(fast_config(
        bin.clone(),
        vec![
            ("ONECAD_STUB_STALE_ON".into(), "ExportGeometry".into()),
            ("ONECAD_STUB_STALE_TIMES".into(), "1".into()),
        ],
    ));
    assert!(wm.wait_ready(Duration::from_secs(3)).await);
    let path = tmp.path().join("bake.xbf");
    let err =
        WorkerManager::export_geometry(&wm, &path.to_string_lossy(), &[body], "brep", false, fence)
            .await
            .expect_err("a stale ExportGeometry must surface, not silently bake the new head");
    assert!(
        matches!(
            err,
            EngineError::OpFailed {
                code: onecad_core::regen::OpFailureCode::StalePreview,
                ..
            }
        ),
        "the writer must surface stalePreview on the FIRST refusal (an Ok here means it \
         retried at the fresh head), got {err:?}"
    );
    assert!(
        !path.exists(),
        "a refused export writes NOTHING (SCHEMA §7.8)"
    );
    wm.shutdown().await;

    // ExportStl: the stub does not implement the verb at all, so a retry would come
    // back as PROTOCOL_ERROR rather than stalePreview — a second, independent way to
    // see the retry that must not happen.
    let wm2 = WorkerManager::spawn(fast_config(
        bin,
        vec![
            ("ONECAD_STUB_STALE_ON".into(), "ExportStl".into()),
            ("ONECAD_STUB_STALE_TIMES".into(), "1".into()),
        ],
    ));
    assert!(wm2.wait_ready(Duration::from_secs(3)).await);
    let stl = tmp.path().join("out.stl");
    let err = WorkerManager::export_stl(&wm2, &stl.to_string_lossy(), &[body], true, "fine", fence)
        .await
        .expect_err("a stale ExportStl must surface");
    assert!(
        matches!(
            err,
            EngineError::OpFailed {
                code: onecad_core::regen::OpFailureCode::StalePreview,
                ..
            }
        ),
        "the FIRST refusal must reach the caller as stalePreview (a PROTOCOL_ERROR here \
         would mean a second request was sent), got {err:?}"
    );
    assert!(!stl.exists(), "a refused export writes NOTHING");
    wm2.shutdown().await;
}

/// SCHEMA §7.2: a worker holds AT MOST ONE prepared job, so the `DiscardPrepared`
/// the Drop guard detaches must reach it before the plan that replaces the
/// abandoned one — otherwise that plan is refused `PROTOCOL_ERROR` by the
/// one-scratch rule, and an ordinary regen (no checkpoint) does not re-plan on a
/// refusal, so the user's edit simply fails.
///
/// `tokio::spawn` orders nothing by itself, which is why this drill issues the
/// fresh plan IMMEDIATELY after the drop — no sleep, no polling — and asserts it
/// publishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_plan_waits_for_the_abandoned_prepares_discard() {
    let Some(bin) = stub_binary() else {
        return;
    };
    let mut config = fast_config(
        bin,
        vec![
            ("ONECAD_STUB_SLOW_ON".into(), "ExecutePlan".into()),
            ("ONECAD_STUB_SLOW_MS".into(), "600".into()),
        ],
    );
    // Liveness must not interfere: a SIGKILL would clear the scratch for us and the
    // drill would prove nothing.
    config.ping_interval = Duration::from_secs(60);
    let wm = WorkerManager::spawn(config);
    assert!(wm.wait_ready(Duration::from_secs(3)).await);

    let tl = one_extrude_timeline();
    {
        let plan = plan_request(&tl, 0, 1);
        let engine = AdoptingEngine::new(Arc::new(wm.clone()), HashSet::new());
        let executor = RegenExecutor::new(engine);
        let mut session = RegenSession {
            timeline: tl.clone(),
            ..Default::default()
        };
        let publisher = SnapshotPublisher::new();
        let cancel = CancelToken::new();
        let gate = move || (DocumentRevision(0), WorkerEpoch(1));
        let run = executor.run(plan, &mut session, &gate, &cancel, &publisher);
        tokio::select! {
            outcome = run => panic!("the 600 ms plan must still be in flight: {outcome:?}"),
            () = tokio::time::sleep(Duration::from_millis(150)) => {}
        }
    } // dropped: the guard's DiscardPrepared is now a detached task

    // No settling window on purpose — the ordering must come from the dispatch gate.
    let started = std::time::Instant::now();
    let outcome = drive(&wm, &tl, 1, 1).await;
    let label = match &outcome {
        Outcome::Published(_) => "Published".to_string(),
        Outcome::EngineFailed(e) => format!("EngineFailed({e})"),
        other => format!("{other:?}"),
    };
    eprintln!(
        "discard-ordering drill: fresh plan resolved in {} ms as {label}",
        started.elapsed().as_millis()
    );
    match outcome {
        Outcome::Published(snap) => assert_eq!(snap.bodies.len(), 1, "the fresh plan published"),
        Outcome::EngineFailed(err) => panic!(
            "the fresh plan overtook the abandoned prepare's DiscardPrepared and was refused: \
             {err}"
        ),
        other => panic!("the fresh plan must publish, got {other:?}"),
    }
    wm.shutdown().await;
}

// ─────────────────────────────────────────────────────────────────────────────
// WP-H drill (e): a dropped prepared-regen future must not strand a scratch
// ─────────────────────────────────────────────────────────────────────────────

/// Dropping the executor future mid-`ExecutePlan` (a cancelled/superseded regen, a
/// dropped `PreparedRegen::drive`) leaves the worker to finish the plan and install
/// the scratch regardless. Measured red-first: without a `Drop`-driven
/// `DiscardPrepared` the scratch is stranded and the worker head reports
/// `hasScratch: true` for the rest of the session, refusing every later
/// `ExecutePlan` (SCHEMA §7.2 Rust-side guarantee, finding session-executor-4).
/// `RegenExecutor::run` now holds a guard that issues the discard from a detached
/// task when — and only when — its future is dropped mid-flight.
///
/// The load-bearing assertion is the SUBJECT run's `hasScratch == false`. It is
/// kept honest by a CONTROL run first: the same abandoned plan against a stub that
/// answers `DiscardPrepared` but keeps the scratch anyway — a worker with no
/// Rust-side guarantee — where `hasScratch` must be TRUE. That control is what
/// proves the plan really prepared and that a stranded scratch is observable at
/// all; polling for it on the subject run cannot work, because with the guard in
/// place the scratch exists only between the prepare and the `DiscardPrepared`
/// queued directly behind it on the kernel lane.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_prepared_future_does_not_strand_scratch() {
    let Some(bin) = stub_binary() else {
        return;
    };

    /// Spawns a worker, drives one regen, DROPS the future 300 ms into the 1500 ms
    /// plan, waits out the plan plus a grace window for the discard, and reports
    /// the head's `hasScratch`.
    async fn abandon_a_prepare(
        bin: PathBuf,
        extra: Vec<(String, String)>,
    ) -> (WorkerManager, bool) {
        let mut envs = vec![
            ("ONECAD_STUB_SLOW_ON".to_string(), "ExecutePlan".to_string()),
            ("ONECAD_STUB_SLOW_MS".to_string(), "1500".to_string()),
        ];
        envs.extend(extra);
        let mut config = fast_config(bin, envs);
        // A long ping interval: this drill is about the DROP, not about liveness — a
        // SIGKILL would take the stranded scratch with it and make it vacuous.
        config.ping_interval = Duration::from_secs(60);
        let wm = WorkerManager::spawn(config);
        assert!(wm.wait_ready(Duration::from_secs(3)).await);

        let tl = one_extrude_timeline();
        // Drive the regen exactly as `drive()` does, then DROP the future in flight.
        {
            let plan = plan_request(&tl, 0, 1);
            let engine = AdoptingEngine::new(Arc::new(wm.clone()), HashSet::new());
            let executor = RegenExecutor::new(engine);
            let mut session = RegenSession {
                timeline: tl.clone(),
                ..Default::default()
            };
            let publisher = SnapshotPublisher::new();
            let cancel = CancelToken::new();
            let gate = move || (DocumentRevision(0), WorkerEpoch(1));
            let run = executor.run(plan, &mut session, &gate, &cancel, &publisher);
            tokio::select! {
                outcome = run => panic!("the 1500 ms plan must still be in flight: {outcome:?}"),
                () = tokio::time::sleep(Duration::from_millis(300)) => {}
            }
        } // the future is dropped here

        // The worker finishes the abandoned plan regardless (1500 ms from dispatch),
        // installs the scratch, and only then serves whatever is queued behind it.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let head = wm
            .get_worker_head()
            .await
            .expect("head readable after the drop");
        (wm, head.has_scratch)
    }

    // CONTROL: the worker keeps the scratch whatever Rust says. The abandoned plan
    // must be visible as a stranded scratch — otherwise the subject assertion below
    // would pass even if the plan had never prepared.
    let (control, control_scratch) = abandon_a_prepare(
        bin.clone(),
        vec![("ONECAD_STUB_IGNORE_DISCARD".into(), "1".into())],
    )
    .await;
    eprintln!("dropped-future control: hasScratch={control_scratch} (expected true)");
    assert!(
        control_scratch,
        "drill precondition: the abandoned plan must actually prepare and be observable as a \
         stranded scratch (else the assertion below is vacuous)"
    );
    control.shutdown().await;

    // SUBJECT: the same abandonment against a worker that honours DiscardPrepared.
    let (wm, scratch) = abandon_a_prepare(bin, Vec::new()).await;
    eprintln!("dropped-future subject: hasScratch={scratch} (expected false)");
    assert!(
        !scratch,
        "a dropped prepared regen left the worker scratch installed (hasScratch=true) — no \
         DiscardPrepared was issued, so the worker holds a prepared job for the rest of the \
         session"
    );

    // Companion: a fresh regen must still be accepted. The stub mirrors the §7.2
    // one-scratch rule, so a scratch that had survived the drop is exactly what
    // would refuse this plan — the same way the real worker refuses it.
    let tl = one_extrude_timeline();
    let outcome = drive(&wm, &tl, 1, 1).await;
    assert!(
        matches!(outcome, Outcome::Published(_)),
        "a fresh regen after an abandoned one must be accepted, got {outcome:?}"
    );
}
