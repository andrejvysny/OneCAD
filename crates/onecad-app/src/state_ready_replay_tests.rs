//! ONECAD-536: geometry a regen owed while no worker was connected is replayed
//! ONCE when the worker becomes Ready, on its first Ready as well as after a
//! restart, and the accepted feature is never rolled back.
//!
//! The readiness barrier is a [`WorkerHost`] whose every `launch` waits for a
//! permit the test hands out, so "the commit ran before Ready" is a fact of the
//! setup, not a timing bet. The real-worker drills resolve the worker like every
//! other one (`ONECAD_WORKER_PATH`, then the dev build); with
//! `ONECAD_REQUIRE_WORKER=1` a missing binary fails instead of skipping.

use super::*;
use crate::regen_driver::{regen_driver_with_started, BoxFut, RegenEmitter};
use crate::worker::host::{KillOutcome, Launched, WorkerHost, WorkerInstance};
use crate::worker::SidecarHost;
use crate::worker::SupervisorConfig;
use onecad_core::document::record::{
    BooleanMode, ExtrudeMode, ExtrudeParams, KnownOperation, Operation, OperationRecord, PlaneKind,
    SketchOpParams, SketchPlaneRef,
};
use onecad_core::document::refs::SketchRegionRef;
use onecad_core::document::variables::Scalar;
use onecad_core::edit::EditCommand;
use onecad_core::ids::{EntityId, RecordId, RegionId, SketchId};
use onecad_core::math::{Vec2, Vec3};
use onecad_core::regen::{CancelToken, RegenDirective, RegenScheduler, SchedulerStatus};
use onecad_core::sketch::{Sketch, SketchEntity, WorldPlane};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::{Notify, Semaphore};
use uuid::Uuid;

/// Bound on every wait: a broken replay fails the test instead of hanging it.
const WAIT: Duration = Duration::from_secs(60);

/// Holds every launch until the test releases one, and lets the test kill the
/// current worker process on demand (the supervisor then sees an ordinary exit).
#[derive(Debug)]
struct GatedHost {
    inner: SidecarHost,
    launches: Arc<Semaphore>,
    kill: Arc<Notify>,
}

#[async_trait::async_trait]
impl WorkerHost for GatedHost {
    async fn launch(&self, epoch: u64) -> Result<Launched, String> {
        let permit = self.launches.acquire().await.map_err(|e| e.to_string())?;
        permit.forget();
        let mut launched = self.inner.launch(epoch).await?;
        launched.instance = Box::new(Killable {
            inner: launched.instance,
            kill: self.kill.clone(),
        });
        Ok(launched)
    }
}

struct Killable {
    inner: Box<dyn WorkerInstance>,
    kill: Arc<Notify>,
}

#[async_trait::async_trait]
impl WorkerInstance for Killable {
    async fn exited(&mut self) {
        tokio::select! {
            () = self.inner.exited() => {}
            // SIGKILLs and reaps the real child.
            () = self.kill.notified() => {
                self.inner.force_kill().await;
            }
        }
    }

    async fn terminate(&mut self, grace: Duration) {
        self.inner.terminate(grace).await;
    }

    async fn force_kill(&mut self) -> KillOutcome {
        self.inner.force_kill().await
    }
}

/// One `regen-finished`, reduced to what the provisional-rollback rule reads.
#[derive(Debug)]
struct Finished {
    outcome: &'static str,
    worker_unavailable: bool,
    source_revision: u64,
    changed: usize,
}

/// Runs once, synchronously, right after the next job began and released the lock.
type OnBegin = Box<dyn FnOnce() + Send>;

struct Harness {
    state: AppState,
    wm: WorkerManager,
    launches: Arc<Semaphore>,
    kill: Arc<Notify>,
    reports: UnboundedReceiver<Finished>,
    /// Every job the scheduler handed the production driver.
    jobs: UnboundedReceiver<(RegenRequest, CancelToken)>,
    status: watch::Receiver<SchedulerStatus>,
    on_begin: Arc<StdMutex<Option<OnBegin>>>,
    /// Jobs that began (got a prepared plan).
    begun: Arc<AtomicUsize>,
    scheduler_task: tokio::task::JoinHandle<()>,
}

fn real_worker() -> Option<PathBuf> {
    let path = crate::worker::resolve_worker_path();
    if path.is_none() {
        assert_ne!(std::env::var("ONECAD_REQUIRE_WORKER").as_deref(), Ok("1"));
    }
    path
}

/// The production hooks, driver and scheduler over a gated real worker, with a
/// blank document bound to it. No launch is allowed yet.
async fn harness(binary: PathBuf) -> Harness {
    let launches = Arc::new(Semaphore::new(0));
    let kill = Arc::new(Notify::new());
    let host = GatedHost {
        inner: SidecarHost::new(binary.clone(), Vec::new()),
        launches: launches.clone(),
        kill: kill.clone(),
    };
    let wm = WorkerManager::spawn_with_host(SupervisorConfig::production(binary), Arc::new(host));
    let state = AppState::new(Arc::new(pending_bundle));
    install_restart_hook(
        &wm,
        state.runtime.clone(),
        state.scheduler.clone(),
        state.restart_owner.clone(),
    );
    *state.live.lock().unwrap() = Some(wm.clone());
    let (report_tx, reports) = unbounded_channel();
    let emit: RegenEmitter = Arc::new(move |report, _| {
        let _ = report_tx.send(Finished {
            outcome: report.outcome_str(),
            worker_unavailable: report.worker_unavailable(),
            source_revision: report.source_revision,
            changed: report.changed.len(),
        });
    });
    let on_begin: Arc<StdMutex<Option<OnBegin>>> = Arc::default();
    let begun = Arc::new(AtomicUsize::new(0));
    let (hook, counted) = (on_begin.clone(), begun.clone());
    let driver = regen_driver_with_started(
        state.runtime.clone(),
        emit,
        Arc::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            let hook = hook.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }),
        Arc::new(|_: CancelToken| Box::pin(async {})),
        state.autosave_tick.clone(),
    );
    let (job_tx, jobs) = unbounded_channel();
    let (scheduler, handle) = RegenScheduler::new(move |directive: RegenDirective| -> BoxFut {
        let _ = job_tx.send((directive.request, directive.cancel.clone()));
        driver(directive)
    });
    let status = handle.subscribe_status();
    let scheduler_task = tokio::spawn(scheduler.run());
    assert!(state.scheduler.set(handle).is_ok());
    let (engine, meshes, solver, ..) = bundle_from(wm.clone());
    {
        let mut guard = state.runtime.lock().await;
        *guard = Some(DocumentRuntime::new_blank(engine, meshes, solver));
        state.bind_restart_owner(guard.as_ref().unwrap());
    }
    Harness {
        state,
        wm,
        launches,
        kill,
        reports,
        jobs,
        status,
        on_begin,
        begun,
        scheduler_task,
    }
}

fn circle_sketch(sketch_id: SketchId, seed: u128, x: f64) -> Operation {
    let mut sketch = Sketch::on_world_plane(sketch_id, "Circle", WorldPlane::XY);
    let center = EntityId(Uuid::from_u128(seed + 1));
    sketch
        .add_entity(SketchEntity::point(
            center,
            Vec2::new(x, 0.).unwrap(),
            false,
            false,
        ))
        .unwrap();
    sketch
        .add_entity(
            SketchEntity::circle(EntityId(Uuid::from_u128(seed + 2)), center, 5., false).unwrap(),
        )
        .unwrap();
    let (_, entities, constraints) = crate::worker::wire::sketch_wire(&sketch);
    Operation::Known(KnownOperation::Sketch(SketchOpParams {
        sketch: sketch_id,
        plane: SketchPlaneRef {
            kind: PlaneKind::Xy,
            origin: Vec3::new_unchecked(0., 0., 0.),
            x_axis: Vec3::new_unchecked(1., 0., 0.),
            y_axis: Vec3::new_unchecked(0., 1., 0.),
            normal: Vec3::new_unchecked(0., 0., 1.),
            extra: Default::default(),
        },
        entities: entities.as_array().unwrap().clone(),
        constraints: constraints.as_array().unwrap().clone(),
        host_face: None,
        extra: Default::default(),
    }))
}

fn new_body_extrude(sketch_id: SketchId) -> Operation {
    Operation::Known(KnownOperation::Extrude(ExtrudeParams {
        profile: Some(SketchRegionRef {
            sketch: sketch_id,
            region: RegionId::new(""),
            region_identity_version: None,
            region_anchor: None,
            extra: Default::default(),
        }),
        distance: Scalar::new(3.),
        draft_angle_deg: Scalar::new(0.),
        mode: ExtrudeMode::Blind,
        boolean_mode: BooleanMode::NewBody,
        target_body: None,
        target_face: None,
        two_directions: false,
        mode2: ExtrudeMode::Blind,
        distance2: Scalar::new(0.),
        target_face2: None,
        extra: Default::default(),
    }))
}

/// Commits a sketch + new-body extrude as one feature, the way the app does
/// (one transaction, its outcome handed to the scheduler). Returns the extrude's
/// record and the revision the commit was accepted at.
async fn commit_feature(h: &Harness, seed: u128, x: f64) -> (RecordId, u64) {
    let (extrude, revision, outcome) = accept_feature(h, seed, x).await;
    h.state.scheduler.get().unwrap().handle(&outcome);
    (extrude, revision)
}

/// The accepting half of [`commit_feature`]: the transaction lands and the lock
/// is released, but its regen is not requested yet (the production commit paths
/// call `handle` after unlocking).
async fn accept_feature(
    h: &Harness,
    seed: u128,
    x: f64,
) -> (RecordId, u64, onecad_core::edit::CommandOutcome) {
    let mut guard = h.state.runtime.lock().await;
    let accepted = accept_on(guard.as_mut().unwrap(), seed, x);
    (accepted.extrude, accepted.revision, accepted.outcome)
}

/// A feature commit whose regen is not requested yet.
struct Accepted {
    extrude: RecordId,
    revision: u64,
    outcome: onecad_core::edit::CommandOutcome,
    /// The receipt the native host rolls a failed commit back with.
    receipt: String,
}

fn accept_on(rt: &mut DocumentRuntime, seed: u128, x: f64) -> Accepted {
    let sketch_id = SketchId(Uuid::from_u128(seed));
    let extrude = RecordId(Uuid::from_u128(seed + 4));
    let undo_position = rt.undo_position();
    let outcome = rt
        .apply_transaction(
            "Extrude",
            vec![
                EditCommand::AddOperation {
                    record: OperationRecord::new(
                        RecordId(Uuid::from_u128(seed + 3)),
                        0,
                        "Sketch",
                        circle_sketch(sketch_id, seed, x),
                    ),
                    at_cursor: true,
                },
                EditCommand::AddOperation {
                    record: OperationRecord::new(
                        extrude,
                        0,
                        "Extrude",
                        new_body_extrude(sketch_id),
                    ),
                    at_cursor: true,
                },
            ],
        )
        .unwrap();
    Accepted {
        extrude,
        revision: rt.fencing().get().0 .0,
        outcome,
        receipt: rt
            .arm_operation_rollback(vec![extrude], undo_position)
            .unwrap(),
    }
}

async fn next_report(h: &mut Harness) -> Finished {
    tokio::time::timeout(WAIT, h.reports.recv())
        .await
        .expect("a regen-finished within the bound")
        .expect("the emitter stays open")
}

/// Waits for the scheduler to go idle (a failed job leaves it in the sticky
/// `LastError`), then returns every job it ran since the last call. Called only
/// after a terminal was observed, so idle means the pipeline drained, not that
/// it has not started.
async fn drained_jobs(h: &mut Harness) -> Vec<RegenRequest> {
    tokio::time::timeout(
        WAIT,
        h.status.wait_for(|status| {
            matches!(
                status,
                SchedulerStatus::Idle | SchedulerStatus::LastError { .. }
            )
        }),
    )
    .await
    .expect("the scheduler drains within the bound")
    .expect("the scheduler stays alive");
    let mut jobs = Vec::new();
    while let Ok((job, _)) = h.jobs.try_recv() {
        jobs.push(job);
    }
    jobs
}

/// Hook and gate deliveries whose locked section ran on the open runtime. Each
/// one enqueues inside that section, so a counted delivery has already sent
/// whatever it was going to send.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Deliveries {
    ready: usize,
    restart: usize,
    gate: usize,
}

async fn deliveries(runtime: &Mutex<Option<DocumentRuntime>>) -> Deliveries {
    let guard = runtime.lock().await;
    let rt = guard.as_ref().unwrap();
    Deliveries {
        ready: rt.ready_hooks_delivered(),
        restart: rt.restart_hooks_delivered(),
        gate: rt.initial_claims_seen(),
    }
}

/// Waits until at least `expected` was delivered.
async fn wait_for_deliveries(h: &Harness, expected: Deliveries) {
    let reached = tokio::time::timeout(WAIT, async {
        loop {
            let seen = deliveries(&h.state.runtime).await;
            if seen.ready >= expected.ready
                && seen.restart >= expected.restart
                && seen.gate >= expected.gate
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "{expected:?} never reached the runtime");
}

const READY_ONCE: Deliveries = Deliveries {
    ready: 1,
    restart: 0,
    gate: 0,
};
const READY_AND_GATE: Deliveries = Deliveries {
    gate: 1,
    ..READY_ONCE
};
const READY_THEN_RESTART: Deliveries = Deliveries {
    restart: 1,
    ..READY_ONCE
};

/// A request no document owns: the driver drops it before `begin_regen`.
const SENTINEL: RegenRequest = RegenRequest::ToEnd { from: usize::MAX };

/// After [`drained_jobs`]: asserts nothing else was ever going to arrive.
///
/// Every expected delivery has run, and each one enqueues before it is counted.
/// The request queue is FIFO and an idle scheduler starts a request before it
/// reads the next one, so a duplicate replay would be handed to the driver
/// before the sentinel, and its terminal emitted before the sentinel starts.
async fn assert_settled(h: &mut Harness, expected: Deliveries) {
    wait_for_deliveries(h, expected).await;
    h.state
        .scheduler
        .get()
        .unwrap()
        .request_for_runtime(SENTINEL, Some("no such runtime".into()));
    assert_eq!(next_job(h).await.0, SENTINEL, "no late job");
    if let Ok(late) = h.reports.try_recv() {
        panic!("no late terminal, got {late:?}");
    }
    assert_eq!(deliveries(&h.state.runtime).await, expected);
    assert!(!h
        .state
        .runtime
        .lock()
        .await
        .as_ref()
        .unwrap()
        .owes_geometry());
}

/// The next job handed to the driver, with its cancel token.
async fn next_job(h: &mut Harness) -> (RegenRequest, CancelToken) {
    tokio::time::timeout(WAIT, h.jobs.recv())
        .await
        .expect("a job within the bound")
        .expect("the scheduler stays alive")
}

async fn wait_for_state(wm: &WorkerManager, wanted: WorkerState) {
    let reached = tokio::time::timeout(WAIT, async {
        while wm.state() != wanted {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(reached.is_ok(), "worker never reached {wanted:?}");
}

/// Asserts the document still holds `features` and shows `bodies` bodies.
async fn assert_kept(h: &Harness, features: &[RecordId], bodies: usize) {
    let guard = h.state.runtime.lock().await;
    let rt = guard.as_ref().unwrap();
    let projection = rt.projection();
    for feature in features {
        assert!(
            projection
                .features
                .iter()
                .any(|f| f.id == feature.to_string()),
            "feature {feature} was rolled back: {:?}",
            projection.features
        );
    }
    assert_eq!(rt.head_body_ids().len(), bodies);
    assert!(!rt.owes_geometry(), "the replay paid the debt");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_that_failed_before_the_first_ready_publishes_once_ready() {
    let Some(binary) = real_worker() else {
        return;
    };
    let mut h = harness(binary).await;

    let (extrude, revision) = commit_feature(&h, 0x5360_0000, 0.).await;
    let failed = next_report(&mut h).await;
    assert_eq!(failed.outcome, "failed", "{failed:?}");
    assert!(failed.worker_unavailable, "{failed:?}");
    assert_eq!(failed.source_revision, revision);
    assert_ne!(
        h.wm.state(),
        WorkerState::Ready,
        "the barrier holds the launch"
    );
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 0 }]
    );
    assert!(h
        .state
        .runtime
        .lock()
        .await
        .as_ref()
        .unwrap()
        .owes_geometry());

    h.launches.add_permits(1);
    let replayed = next_report(&mut h).await;
    assert_eq!(replayed.outcome, "published", "{replayed:?}");
    assert_eq!(replayed.changed, 1, "{replayed:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::RevertToEnd { from: 0 }],
        "exactly one replay, without further input"
    );
    assert_settled(&mut h, READY_ONCE).await;
    assert_kept(&h, &[extrude], 1).await;
    h.wm.retire();
}

/// The commit-vs-Ready race: a commit accepted while geometry is owed, whose
/// regen request (sent after the lock is released) trails the first Ready's
/// hook. A replay enqueued by the hook would be cancelled by that request, or
/// cancel it, at the commit's own revision, and the commit's awaiter would roll
/// the feature back. The hook must leave the debt to the commit's job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_ready_between_a_commits_accept_and_its_request_leaves_the_debt_to_it() {
    let Some(binary) = real_worker() else {
        return;
    };
    commit_races_the_first_ready(binary, false).await;
}

/// The same race while an opened document's readiness-gated first build is
/// still waiting: it resolves on that Ready too, and must stand down the same
/// way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_gated_first_build_also_leaves_the_debt_to_a_waiting_commit() {
    let Some(binary) = real_worker() else {
        return;
    };
    commit_races_the_first_ready(binary, true).await;
}

async fn commit_races_the_first_ready(binary: PathBuf, gated: bool) {
    let mut h = harness(binary).await;
    if gated {
        *h.state.readiness.write().unwrap() = Arc::new(h.wm.clone());
        crate::api::schedule_initial_regen(&h.state).await;
    }

    let (first, _) = commit_feature(&h, 0x5365_0000, 0.).await;
    let failed = next_report(&mut h).await;
    assert!(failed.worker_unavailable, "{failed:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 0 }]
    );

    // Accepted, its request not yet sent; then the first Ready's hook (and
    // gate) run.
    let (second, revision, outcome) = accept_feature(&h, 0x5366_0000, 20.).await;
    h.launches.add_permits(1);
    let delivered = if gated { READY_AND_GATE } else { READY_ONCE };
    wait_for_deliveries(&h, delivered).await;
    h.state.scheduler.get().unwrap().handle(&outcome);

    let finished = next_report(&mut h).await;
    assert_eq!(finished.source_revision, revision, "{finished:?}");
    assert_eq!(finished.outcome, "published", "{finished:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 2 }],
        "the commit's own regen is the only one, and it covers the debt"
    );
    assert_settled(&mut h, delivered).await;
    assert_kept(&h, &[first, second], 2).await;
    h.wm.retire();
}

/// The readiness-gated first build of an opened document resolves on the same
/// first Ready as the ready hook; between them they enqueue ONE replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_gated_first_build_and_the_ready_hook_enqueue_one_replay() {
    let Some(binary) = real_worker() else {
        return;
    };
    let mut h = harness(binary).await;
    *h.state.readiness.write().unwrap() = Arc::new(h.wm.clone());
    crate::api::schedule_initial_regen(&h.state).await;

    let (extrude, revision) = commit_feature(&h, 0x5364_0000, 0.).await;
    let failed = next_report(&mut h).await;
    assert!(failed.worker_unavailable, "{failed:?}");
    assert_eq!(failed.source_revision, revision);
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 0 }]
    );

    h.launches.add_permits(1);
    let replayed = next_report(&mut h).await;
    assert_eq!(replayed.outcome, "published", "{replayed:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::RevertToEnd { from: 0 }],
        "one replay between the gate and the hook"
    );
    assert_settled(&mut h, READY_AND_GATE).await;
    assert_kept(&h, &[extrude], 1).await;
    h.wm.retire();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_replays_a_not_connected_commit_exactly_once() {
    let Some(binary) = real_worker() else {
        return;
    };
    let mut h = harness(binary).await;
    h.launches.add_permits(1);
    wait_for_state(&h.wm, WorkerState::Ready).await;
    let (first, _) = commit_feature(&h, 0x5361_0000, 0.).await;
    assert_eq!(next_report(&mut h).await.outcome, "published");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 0 }]
    );

    h.kill.notify_one();
    wait_for_state(&h.wm, WorkerState::Restarting).await;
    let (second, revision) = commit_feature(&h, 0x5362_0000, 20.).await;
    let failed = next_report(&mut h).await;
    assert_eq!(failed.outcome, "failed", "{failed:?}");
    assert!(failed.worker_unavailable, "{failed:?}");
    assert_eq!(failed.source_revision, revision);
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 2 }]
    );

    h.launches.add_permits(1);
    let replayed = next_report(&mut h).await;
    assert_eq!(replayed.outcome, "published", "{replayed:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::RevertToEnd { from: 0 }],
        "the restart replay is the only one"
    );
    assert_settled(&mut h, READY_THEN_RESTART).await;
    assert_kept(&h, &[first, second], 2).await;
    h.wm.retire();
}

/// A manager that never connects: every plan fails `NotConnected`.
fn unconnectable() -> WorkerManager {
    let mut config = SupervisorConfig::production(PathBuf::from("/nonexistent/onecad-worker"));
    config.backoff = vec![Duration::from_secs(3600)];
    config.max_rapid_deaths = u32::MAX;
    WorkerManager::spawn(config)
}

/// An accepted edit appended after [`runtime_with_feature`]'s sketch.
fn add_second_sketch(rt: &mut DocumentRuntime) {
    rt.apply(EditCommand::AddOperation {
        record: OperationRecord::new(
            RecordId(Uuid::from_u128(0x5367_0003)),
            0,
            "Sketch",
            circle_sketch(SketchId(Uuid::from_u128(0x5367_0000)), 0x5367_0000, 20.),
        ),
        at_cursor: true,
    })
    .unwrap();
}

fn runtime_with_feature(wm: &WorkerManager) -> DocumentRuntime {
    let (engine, meshes, solver, ..) = bundle_from(wm.clone());
    let mut rt = DocumentRuntime::new_blank(engine, meshes, solver);
    let sketch_id = SketchId(Uuid::from_u128(0x5363_0000));
    rt.apply(EditCommand::AddOperation {
        record: OperationRecord::new(
            RecordId(Uuid::from_u128(0x5363_0003)),
            0,
            "Sketch",
            circle_sketch(sketch_id, 0x5363_0000, 0.),
        ),
        at_cursor: true,
    })
    .unwrap();
    rt
}

/// The ordering half no process drill can pin: the plan failed before Ready, but
/// its `finish_regen` landed after the ready hook had already found nothing owed.
#[tokio::test]
async fn a_failure_recorded_after_the_ready_hook_retries_instead_of_waiting() {
    let wm = unconnectable();
    let mut rt = runtime_with_feature(&wm);

    // Failure first, Ready second: the hook takes the debt, nothing retries.
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    assert!(report.worker_unavailable(), "{:?}", report.outcome);
    assert!(!rt.take_ready_retry());
    assert_eq!(
        rt.on_worker_ready(),
        Some(RegenRequest::RevertToEnd { from: 0 })
    );
    assert_eq!(rt.on_worker_ready(), None, "a debt is paid once");

    // Ready while the plan is out: the finish asks for an immediate retry, and
    // the retry's own begin absorbs the debt so no later Ready repeats it.
    let prepared = rt.begin_regen(RegenRequest::ToEnd { from: 0 }).unwrap();
    assert_eq!(rt.on_worker_ready(), None);
    let report = rt.finish_regen(prepared.drive(CancelToken::new()).await);
    assert!(report.worker_unavailable(), "{:?}", report.outcome);
    assert!(rt.take_ready_retry());
    assert!(rt.begin_regen(RegenRequest::ToEnd { from: 0 }).is_some());
    assert!(!rt.owes_geometry());
    wm.retire();
}

#[tokio::test]
async fn a_restart_or_a_covering_regen_settles_the_debt_but_a_preview_does_not() {
    let wm = unconnectable();
    let mut rt = runtime_with_feature(&wm);
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    assert!(report.worker_unavailable());
    rt.on_worker_restart(onecad_core::ids::WorkerEpoch(2));
    assert_eq!(rt.on_worker_ready(), None, "the restart replay covers it");

    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    assert!(report.worker_unavailable());
    assert!(rt.begin_regen(RegenRequest::ToStep(0)).is_some());
    assert!(rt.owes_geometry(), "a preview does not rebuild the head");
    assert!(rt
        .begin_regen(RegenRequest::RevertToEnd { from: 0 })
        .is_some());
    assert!(!rt.owes_geometry(), "a covering regen carries the debt");
    wm.retire();
}

#[tokio::test]
async fn the_ready_hook_reaches_only_the_runtime_bound_to_its_manager() {
    let state = AppState::new(Arc::new(pending_bundle));
    let (owner, foreign) = (unconnectable(), unconnectable());
    for wm in [&owner, &foreign] {
        install_restart_hook(
            wm,
            state.runtime.clone(),
            state.scheduler.clone(),
            state.restart_owner.clone(),
        );
    }
    *state.live.lock().unwrap() = Some(owner.clone());
    let mut rt = runtime_with_feature(&owner);
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    assert!(report.worker_unavailable());
    {
        let mut guard = state.runtime.lock().await;
        *guard = Some(rt);
        state.bind_restart_owner(guard.as_ref().unwrap());
    }
    let delivered = || async {
        state
            .runtime
            .lock()
            .await
            .as_ref()
            .unwrap()
            .ready_hooks_delivered()
    };

    let hook_of = |wm: &WorkerManager| {
        ReadyTarget::bound_to(
            wm,
            state.runtime.clone(),
            state.scheduler.clone(),
            state.restart_owner.clone(),
        )
        .deliver(DocumentRuntime::on_worker_ready)
    };
    assert!(!hook_of(&foreign).await.unwrap(), "not the bound manager");
    assert_eq!(delivered().await, 0, "a foreign manager's Ready never does");
    owner.invoke_ready_hook(onecad_core::ids::WorkerEpoch(1));
    let reached = tokio::time::timeout(WAIT, async {
        while delivered().await == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(reached.is_ok(), "the bound manager's Ready reaches it");
    let guard = state.runtime.lock().await;
    assert!(
        guard.as_ref().unwrap().owes_geometry(),
        "owed until the replay begins (no scheduler here)"
    );
    drop(guard);
    state.retire_all();
    foreign.retire();
}

/// The hook's stand-down (review of ONECAD-536): an accepted edit whose regen
/// has not begun pays the debt itself; a hook replay would race its request.
#[tokio::test]
async fn a_ready_hook_leaves_the_debt_to_an_edit_awaiting_its_regen() {
    let wm = unconnectable();
    let mut rt = runtime_with_feature(&wm);
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    assert!(report.worker_unavailable());
    add_second_sketch(&mut rt);

    assert_eq!(rt.on_worker_ready(), None, "the edit's own regen pays it");
    assert!(rt.owes_geometry(), "deferred, not dropped");
    assert!(rt.begin_regen(RegenRequest::ToEnd { from: 1 }).is_some());
    assert!(!rt.owes_geometry(), "the edit's job absorbed the debt");
    wm.retire();
}

/// The edit the hook deferred to planned nothing (it removed the tail): its
/// begin runs the deferred replay instead, or the debt would wait forever.
#[tokio::test]
async fn an_empty_plan_the_ready_hook_deferred_to_runs_the_replay() {
    let wm = unconnectable();
    let mut rt = runtime_with_feature(&wm);
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    assert!(report.worker_unavailable());
    let past_the_end = RegenRequest::ToEnd { from: 99 };
    assert!(
        rt.begin_regen(past_the_end).is_none(),
        "without a deferral an empty plan stays empty"
    );

    add_second_sketch(&mut rt);
    assert_eq!(rt.on_worker_ready(), None);
    assert!(rt.begin_regen(past_the_end).is_some());
    assert!(!rt.owes_geometry());
    wm.retire();
}

/// A covering job that absorbed the debt and then ended `superseded` without
/// publishing hands it back.
#[tokio::test]
async fn a_superseded_covering_job_hands_the_debt_back() {
    let wm = unconnectable();
    let mut rt = runtime_with_feature(&wm);
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    assert!(report.worker_unavailable());

    let prepared = rt
        .begin_regen(RegenRequest::RevertToEnd { from: 0 })
        .unwrap();
    assert!(!rt.owes_geometry());
    let driven = prepared.drive(CancelToken::new()).await;
    add_second_sketch(&mut rt);
    let report = rt.finish_regen(driven);
    assert_eq!(report.outcome_str(), "superseded");
    assert!(rt.owes_geometry(), "nothing was published");
    wm.retire();
}

/// The production driver's half of the ordering race: a Ready delivered between
/// `begin_regen` and the `NotConnected` finish makes the driver re-prepare the
/// SAME directive at once, exactly once; a second failure is left owed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_driver_re_prepares_once_when_ready_lands_mid_plan() {
    let wm = unconnectable();
    let runtime = Arc::new(Mutex::new(Some(runtime_with_feature(&wm))));
    let (report_tx, mut reports) = unbounded_channel();
    let emit: RegenEmitter = Arc::new(move |report, _| {
        let _ = report_tx.send((report.outcome_str(), report.worker_unavailable()));
    });
    let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (on_ready_runtime, counted) = (runtime.clone(), starts.clone());
    // Runs after phase 1 released the lock and before the plan is driven: the
    // ready hook's exact window in the race.
    let on_started: crate::regen_driver::RegenStartEmitter = Arc::new(move |_| {
        if counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            let mut guard = on_ready_runtime
                .try_lock()
                .expect("phase 1 released the lock");
            assert_eq!(guard.as_mut().unwrap().on_worker_ready(), None);
        }
    });
    let driver = regen_driver_with_started(
        runtime.clone(),
        emit,
        on_started,
        Arc::new(|_: CancelToken| Box::pin(async {})),
        Arc::new(watch::channel(0u64).0),
    );
    let (job_tx, mut jobs) = unbounded_channel();
    let (scheduler, handle) = RegenScheduler::new(move |directive: RegenDirective| -> BoxFut {
        let _ = job_tx.send(directive.request);
        driver(directive)
    });
    let mut status = handle.subscribe_status();
    tokio::spawn(scheduler.run());

    handle.request(RegenRequest::ToEnd { from: 0 });
    for _ in 0..2 {
        let report = tokio::time::timeout(WAIT, reports.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report, ("failed", true));
    }
    tokio::time::timeout(
        WAIT,
        status.wait_for(|s| matches!(s, SchedulerStatus::LastError { .. })),
    )
    .await
    .unwrap()
    .unwrap();
    // `LastError` is published only after the driver's future returned, so no
    // further attempt can start.
    assert_eq!(jobs.try_recv(), Ok(RegenRequest::ToEnd { from: 0 }));
    assert!(
        jobs.try_recv().is_err(),
        "one directive, re-prepared in place"
    );
    assert!(reports.try_recv().is_err(), "re-prepared once, not again");
    assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(
        runtime.lock().await.as_ref().unwrap().owes_geometry(),
        "the second failure waits for the next Ready"
    );
    handle.shutdown();
    wm.retire();
}

#[path = "state_ready_replay_tests/automatic_checkpoints.rs"]
mod automatic_checkpoints;
#[path = "state_ready_replay_tests/owed_debt.rs"]
mod owed_debt;
#[path = "state_ready_replay_tests/restart_drills.rs"]
mod restart_drills;
#[path = "state_ready_replay_tests/superseded_jobs.rs"]
mod superseded_jobs;
