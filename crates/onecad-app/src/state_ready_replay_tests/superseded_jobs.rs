//! ONECAD-547: a job the scheduler cancelled never speaks for a commit it was not
//! queued for. Every interleaving is held open by a barrier (the runtime lock, or
//! the callback that runs right after a job began), never by a sleep.

use super::*;

const SECOND: u128 = 0x5451_0000;

/// A live worker whose first Ready was delivered, and one published feature.
async fn seeded(binary: PathBuf) -> (Harness, RecordId) {
    let mut h = harness(binary).await;
    h.launches.add_permits(1);
    wait_for_deliveries(&h, READY_ONCE).await;
    let (first, _) = commit_feature(&h, 0x5450_0000, 0.).await;
    assert_eq!(next_report(&mut h).await.outcome, "published");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 0 }]
    );
    h.begun.store(0, Ordering::SeqCst);
    (h, first)
}

fn on_next_begin(h: &Harness, hook: impl FnOnce() + Send + 'static) {
    *h.on_begin.lock().unwrap() = Some(Box::new(hook));
}

/// Sends an accepted command's regen request, as the commit paths do.
fn sender(h: &Harness, outcome: onecad_core::edit::CommandOutcome) -> impl FnOnce() + Send {
    let scheduler = h.state.scheduler.clone();
    move || scheduler.get().unwrap().handle(&outcome)
}

/// The native host's waiter (`services::wait_regen`): the first terminal at or
/// after `revision` that is not `superseded`. Also returns what it skipped.
async fn await_terminal(h: &mut Harness, revision: u64) -> (Finished, Vec<Finished>) {
    let mut skipped = Vec::new();
    loop {
        let report = next_report(h).await;
        if report.outcome != "superseded" && report.source_revision >= revision {
            return (report, skipped);
        }
        skipped.push(report);
    }
}

/// Follows the commit to its terminal, applies the native host's rollback rule
/// (`provisional::should_rollback`), and asserts the feature published.
async fn assert_published_not_rolled_back(h: &mut Harness, commit: &Accepted) -> Vec<Finished> {
    let (terminal, skipped) = await_terminal(h, commit.revision).await;
    if matches!(terminal.outcome, "failed" | "cancelled")
        && !terminal.worker_unavailable
        && terminal.source_revision == commit.revision
    {
        let mut guard = h.state.runtime.lock().await;
        let attempt = guard
            .as_mut()
            .unwrap()
            .rollback_failed_operation(&commit.receipt);
        panic!(
            "commit at rev {} rolled back ({}) by {terminal:?}",
            commit.revision, attempt.rolled_back
        );
    }
    assert_eq!(terminal.outcome, "published", "{terminal:?}");
    assert_eq!(terminal.source_revision, commit.revision, "{terminal:?}");
    skipped
}

/// The token fired while the job waited for the lock: it must not begin at the
/// commit's revision, and it has no terminal of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_cancelled_before_it_began_leaves_the_commit_alone() {
    let Some(binary) = real_worker() else {
        return;
    };
    let (mut h, first) = seeded(binary).await;
    let runtime = h.state.runtime.clone();
    let mut guard = runtime.lock().await;
    h.state
        .scheduler
        .get()
        .unwrap()
        .request(RegenRequest::RevertToEnd { from: 0 });
    let (_, cancel) = next_job(&mut h).await;
    let commit = accept_on(guard.as_mut().unwrap(), SECOND, 20.);
    sender(&h, commit.outcome.clone())();
    cancel.cancelled().await;
    drop(guard);

    let skipped = assert_published_not_rolled_back(&mut h, &commit).await;
    assert!(skipped.is_empty(), "it never began: {skipped:?}");
    assert_eq!(h.begun.load(Ordering::SeqCst), 1, "only the commit's job");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 2 }]
    );
    assert_settled(&mut h, READY_ONCE).await;
    assert_kept(&h, &[first, commit.extrude], 2).await;
    h.wm.retire();
}

/// The commit released the lock but has not sent its request yet, so the waiting
/// job begins at the commit's revision with a clear token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replay_that_began_between_accept_and_request_leaves_the_commit_alone() {
    let Some(binary) = real_worker() else {
        return;
    };
    let (mut h, first) = seeded(binary).await;
    let runtime = h.state.runtime.clone();
    let mut guard = runtime.lock().await;
    h.state
        .scheduler
        .get()
        .unwrap()
        .request(RegenRequest::RevertToEnd { from: 0 });
    let (_, cancel) = next_job(&mut h).await;
    let commit = accept_on(guard.as_mut().unwrap(), SECOND, 20.);
    let send = sender(&h, commit.outcome.clone());
    on_next_begin(&h, move || {
        assert!(!cancel.is_cancelled(), "a check before begin sees nothing");
        send();
    });
    drop(guard);

    let skipped = assert_published_not_rolled_back(&mut h, &commit).await;
    assert_eq!(skipped.len(), 1, "the replay began and was superseded");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 2 }]
    );
    assert_settled(&mut h, READY_ONCE).await;
    assert_kept(&h, &[first, commit.extrude], 2).await;
    h.wm.retire();
}

/// ONECAD-536: the restart hook reaches the runtime between the accept and the
/// request. It leaves its from-0 replay to the commit's own job.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_hook_between_accept_and_request_stands_down() {
    let Some(binary) = real_worker() else {
        return;
    };
    let (mut h, first) = seeded(binary).await;
    let commit = accept_on(h.state.runtime.lock().await.as_mut().unwrap(), SECOND, 20.);
    h.wm.invoke_restart_hook(h.wm.epoch());
    wait_for_deliveries(&h, READY_THEN_RESTART).await;
    sender(&h, commit.outcome.clone())();

    let skipped = assert_published_not_rolled_back(&mut h, &commit).await;
    assert!(skipped.is_empty(), "{skipped:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 2 }],
        "the commit's job is the only covering replay"
    );
    assert_settled(&mut h, READY_THEN_RESTART).await;
    assert_kept(&h, &[first, commit.extrude], 2).await;
    h.wm.retire();
}

/// The readiness gate while nothing is owed: its replay races the commit in both
/// orders, and neither may roll the commit back.
async fn gate_races_the_commit(binary: PathBuf, commit_began: bool) {
    let (mut h, first) = seeded(binary).await;
    let commit = accept_on(h.state.runtime.lock().await.as_mut().unwrap(), SECOND, 20.);
    let (runtime, scheduler) = (h.state.runtime.clone(), h.state.scheduler.clone());
    // The gate's locked body, run where the lock is known to be free.
    let gate = move || {
        let mut guard = runtime.try_lock().expect("nobody holds the lock here");
        let doc = guard.as_mut().unwrap();
        let session = doc.runtime_session();
        assert!(doc.claim_initial_regen());
        scheduler
            .get()
            .unwrap()
            .request_for_runtime(RegenRequest::RevertToEnd { from: 0 }, Some(session));
    };
    let send = sender(&h, commit.outcome.clone());
    if commit_began {
        on_next_begin(&h, gate);
        send();
    } else {
        on_next_begin(&h, send);
        gate();
    }

    let skipped = assert_published_not_rolled_back(&mut h, &commit).await;
    assert_eq!(skipped.len(), 1, "{skipped:?}");
    let mut jobs = vec![
        RegenRequest::RevertToEnd { from: 0 },
        RegenRequest::ToEnd { from: 2 },
    ];
    if commit_began {
        jobs.reverse();
    }
    assert_eq!(drained_jobs(&mut h).await, jobs);
    assert_settled(&mut h, READY_AND_GATE).await;
    assert_kept(&h, &[first, commit.extrude], 2).await;
    h.wm.retire();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gated_first_build_that_began_leaves_the_commit_alone() {
    let Some(binary) = real_worker() else {
        return;
    };
    gate_races_the_commit(binary, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gated_first_build_after_the_commit_began_leaves_it_alone() {
    let Some(binary) = real_worker() else {
        return;
    };
    gate_races_the_commit(binary, true).await;
}

/// The cancelled job is itself a commit: its waiter ends on the successor's
/// terminal, whether the job never began or began and was superseded.
async fn an_overtaken_commit_ends_on_its_successor(binary: PathBuf, began: bool) {
    let (mut h, first) = seeded(binary).await;
    let runtime = h.state.runtime.clone();
    let mut guard = runtime.lock().await;
    let overtaken = accept_on(guard.as_mut().unwrap(), SECOND, 20.);
    sender(&h, overtaken.outcome.clone())();
    let (_, cancel) = next_job(&mut h).await;
    let commit = if began {
        let later: Arc<StdMutex<Option<Accepted>>> = Arc::default();
        let (slot, runtime) = (later.clone(), runtime.clone());
        let scheduler = h.state.scheduler.clone();
        on_next_begin(&h, move || {
            let mut guard = runtime.try_lock().expect("phase 1 released the lock");
            let accepted = accept_on(guard.as_mut().unwrap(), SECOND + 0x100, 40.);
            scheduler.get().unwrap().handle(&accepted.outcome);
            *slot.lock().unwrap() = Some(accepted);
        });
        drop(guard);
        cancel.cancelled().await;
        let accepted = later.lock().unwrap().take();
        accepted.expect("accepted before the token fired")
    } else {
        let accepted = accept_on(guard.as_mut().unwrap(), SECOND + 0x100, 40.);
        sender(&h, accepted.outcome.clone())();
        cancel.cancelled().await;
        drop(guard);
        accepted
    };

    let (terminal, skipped) = await_terminal(&mut h, overtaken.revision).await;
    assert_eq!(terminal.outcome, "published", "{terminal:?}");
    assert_eq!(terminal.source_revision, commit.revision, "{terminal:?}");
    assert_eq!(skipped.len(), usize::from(began), "{skipped:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 4 }]
    );
    assert_settled(&mut h, READY_ONCE).await;
    assert_kept(&h, &[first, overtaken.extrude, commit.extrude], 3).await;
    h.wm.retire();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_waiter_of_a_skipped_commit_ends_on_its_successor() {
    let Some(binary) = real_worker() else {
        return;
    };
    an_overtaken_commit_ends_on_its_successor(binary, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_waiter_of_a_superseded_commit_ends_on_its_successor() {
    let Some(binary) = real_worker() else {
        return;
    };
    an_overtaken_commit_ends_on_its_successor(binary, true).await;
}

/// A rollback preview cancels the commit's job. The commit's waiter ends on the
/// preview's terminal, and returning to the head builds the committed feature.
async fn a_preview_overtakes_the_commit(binary: PathBuf, began: bool) {
    let (mut h, first) = seeded(binary).await;
    let runtime = h.state.runtime.clone();
    let mut guard = runtime.lock().await;
    let commit = accept_on(guard.as_mut().unwrap(), SECOND, 20.);
    sender(&h, commit.outcome.clone())();
    let (_, cancel) = next_job(&mut h).await;
    let roll_back =
        |rt: &mut DocumentRuntime| rt.apply(EditCommand::SetRollback { cursor: 2 }).unwrap();
    if began {
        let (runtime, scheduler) = (runtime.clone(), h.state.scheduler.clone());
        on_next_begin(&h, move || {
            let mut guard = runtime.try_lock().expect("phase 1 released the lock");
            let outcome = roll_back(guard.as_mut().unwrap());
            scheduler.get().unwrap().handle(&outcome);
        });
    } else {
        let outcome = roll_back(guard.as_mut().unwrap());
        sender(&h, outcome)();
        cancel.cancelled().await;
    }
    drop(guard);

    let (preview, skipped) = await_terminal(&mut h, commit.revision).await;
    assert_eq!(preview.outcome, "published", "{preview:?}");
    assert_eq!(preview.source_revision, commit.revision + 1, "{preview:?}");
    assert_eq!(skipped.len(), usize::from(began), "{skipped:?}");
    assert_kept(&h, &[first, commit.extrude], 1).await;

    let to_head = h
        .state
        .runtime
        .lock()
        .await
        .as_mut()
        .unwrap()
        .apply(EditCommand::SetRollback { cursor: 4 })
        .unwrap();
    sender(&h, to_head)();
    let rebuilt = next_report(&mut h).await;
    assert_eq!(rebuilt.outcome, "published", "{rebuilt:?}");
    assert_kept(&h, &[first, commit.extrude], 2).await;
    h.wm.retire();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preview_that_cancels_a_waiting_commit_loses_no_geometry() {
    let Some(binary) = real_worker() else {
        return;
    };
    a_preview_overtakes_the_commit(binary, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_preview_that_cancels_a_running_commit_loses_no_geometry() {
    let Some(binary) = real_worker() else {
        return;
    };
    a_preview_overtakes_the_commit(binary, true).await;
}

/// Shutdown fires the token with no successor: nobody will emit a terminal, so
/// the event stream must close (which ends every waiter) and history stays.
async fn shutdown_cancels_the_commit(binary: PathBuf, began: bool) {
    let (mut h, first) = seeded(binary).await;
    let runtime = h.state.runtime.clone();
    let mut guard = runtime.lock().await;
    let commit = accept_on(guard.as_mut().unwrap(), SECOND, 20.);
    sender(&h, commit.outcome.clone())();
    let (_, cancel) = next_job(&mut h).await;
    let scheduler = h.state.scheduler.clone();
    let stop = move || scheduler.get().unwrap().shutdown();
    if began {
        on_next_begin(&h, stop);
        drop(guard);
        tokio::time::timeout(WAIT, &mut h.scheduler_task)
            .await
            .expect("the scheduler stops")
            .unwrap();
    } else {
        stop();
        tokio::time::timeout(WAIT, &mut h.scheduler_task)
            .await
            .expect("the scheduler stops")
            .unwrap();
        drop(guard);
    }

    assert!(cancel.is_cancelled());
    assert_eq!(h.begun.load(Ordering::SeqCst), usize::from(began));
    let end = tokio::time::timeout(WAIT, h.reports.recv())
        .await
        .expect("the stream closes, so no waiter hangs");
    assert!(end.is_none(), "no terminal speaks for the commit: {end:?}");
    assert_kept(&h, &[first, commit.extrude], 1).await;
    h.wm.retire();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_ends_the_waiter_of_a_job_that_never_began() {
    let Some(binary) = real_worker() else {
        return;
    };
    shutdown_cancels_the_commit(binary, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_ends_the_waiter_of_a_running_job() {
    let Some(binary) = real_worker() else {
        return;
    };
    shutdown_cancels_the_commit(binary, true).await;
}

/// The overtaken job was an ordinary edit and its successor plans nothing: the
/// successor must still build the edited geometry, or its `noop` tells the edit's
/// waiter that everything is up to date.
async fn an_empty_plan_overtakes(binary: PathBuf, undo: bool) {
    let (mut h, first) = seeded(binary).await;
    let (second, _) = commit_feature(&h, SECOND, 20.).await;
    assert_eq!(next_report(&mut h).await.outcome, "published");
    let edit = |rt: &mut DocumentRuntime| {
        let mut op = new_body_extrude(SketchId(Uuid::from_u128(0x5450_0000)));
        let Operation::Known(KnownOperation::Extrude(params)) = &mut op else {
            panic!("extrude");
        };
        params.distance = Scalar::new(9.);
        let update = EditCommand::UpdateOperationParams { record: first, op };
        rt.apply(update).unwrap()
    };
    let runtime = h.state.runtime.clone();
    if undo {
        let outcome = edit(runtime.lock().await.as_mut().unwrap());
        sender(&h, outcome)();
        assert_eq!(next_report(&mut h).await.outcome, "published");
    }
    drained_jobs(&mut h).await;
    h.begun.store(0, Ordering::SeqCst);

    let mut guard = runtime.lock().await;
    let rt = guard.as_mut().unwrap();
    if undo {
        let request = rt.undo().unwrap().regen.unwrap();
        h.state.scheduler.get().unwrap().request(request);
    } else {
        let outcome = edit(rt);
        sender(&h, outcome)();
    }
    let revision = rt.revision().0;
    let (_, cancel) = next_job(&mut h).await;
    let removed = rt.apply(EditCommand::RemoveOperation { record: second });
    sender(&h, removed.unwrap())();
    cancel.cancelled().await;
    drop(guard);

    let (terminal, skipped) = await_terminal(&mut h, revision).await;
    assert_eq!(terminal.outcome, "published", "{terminal:?}");
    assert!(skipped.is_empty(), "{skipped:?}");
    assert_eq!(h.begun.load(Ordering::SeqCst), 1, "one replay");
    assert_kept(&h, &[first], 1).await;
    // Paid once: the next request that plans nothing has nothing to build.
    let cursor = runtime
        .lock()
        .await
        .as_ref()
        .unwrap()
        .projection()
        .features
        .len();
    let request = RegenRequest::ToEnd { from: cursor };
    h.state.scheduler.get().unwrap().request(request);
    assert_eq!(next_report(&mut h).await.outcome, "noop");
    h.wm.retire();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_overtaken_by_an_empty_plan_is_still_built() {
    let Some(binary) = real_worker() else {
        return;
    };
    an_empty_plan_overtakes(binary, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_undo_overtaken_by_an_empty_plan_is_still_built() {
    let Some(binary) = real_worker() else {
        return;
    };
    an_empty_plan_overtakes(binary, true).await;
}
