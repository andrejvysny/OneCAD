//! ONECAD-536: the restart hook against a worker process that was really killed
//! (`SIGKILL`, reaped) and relaunched under a new epoch.

use super::*;

/// Two launches' worth of setup: a live worker and one published feature.
async fn seeded(binary: PathBuf) -> (Harness, RecordId) {
    let mut h = harness(binary).await;
    h.launches.add_permits(1);
    wait_for_deliveries(&h, READY_ONCE).await;
    let first = publish_feature(&mut h, 0x5460_0000, 0.).await;
    (h, first)
}

async fn publish_feature(h: &mut Harness, seed: u128, x: f64) -> RecordId {
    let (feature, _) = commit_feature(h, seed, x).await;
    assert_eq!(next_report(h).await.outcome, "published");
    assert_eq!(drained_jobs(h).await.len(), 1);
    feature
}

/// Kills the worker process; the next launch waits for a permit.
async fn kill(h: &Harness) -> onecad_core::ids::WorkerEpoch {
    let epoch = h.wm.epoch();
    h.kill.notify_one();
    wait_for_state(&h.wm, WorkerState::Restarting).await;
    epoch
}

async fn assert_restarted(h: &Harness, before: onecad_core::ids::WorkerEpoch) {
    let now = h.wm.epoch();
    assert!(now > before, "a new life: {before:?} -> {now:?}");
    let fenced = h
        .state
        .runtime
        .lock()
        .await
        .as_ref()
        .unwrap()
        .fencing()
        .get();
    assert_eq!(fenced.1, now, "the document fences against it");
}

/// Mints a checkpoint of the published head, as an explicit save does.
async fn mint_checkpoint(h: &Harness) {
    let (ticket, engine) = {
        let guard = h.state.runtime.lock().await;
        let rt = guard.as_ref().unwrap();
        (rt.prepare_checkpoint().unwrap(), rt.engine_arc())
    };
    let artifacts = engine
        .save_checkpoint(ticket.step(), ticket.retain_steps())
        .await
        .unwrap();
    h.state
        .runtime
        .lock()
        .await
        .as_mut()
        .unwrap()
        .adopt_checkpoint(ticket, artifacts);
}

/// The commit was accepted before the kill and requests its regen only after the
/// restart hook ran. Its own `ToEnd { from: 2 }` must rebuild the first feature
/// too: the new process has no head, and a checkpoint minted by the dead one can
/// only be restored from its artifacts or replayed from 0.
async fn a_commit_outlives_the_restart(binary: PathBuf, checkpoint: bool) {
    let (mut h, first) = seeded(binary).await;
    if checkpoint {
        mint_checkpoint(&h).await;
    }
    let (second, revision, outcome) = accept_feature(&h, 0x5461_0000, 20.).await;
    let before = kill(&h).await;
    h.launches.add_permits(1);
    wait_for_deliveries(&h, READY_THEN_RESTART).await;
    assert_restarted(&h, before).await;
    h.state.scheduler.get().unwrap().handle(&outcome);

    let finished = next_report(&mut h).await;
    assert_eq!(finished.outcome, "published", "{finished:?}");
    assert_eq!(finished.source_revision, revision, "{finished:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 2 }],
        "exactly one covering replay, and it is the commit's"
    );
    assert_eq!(
        h.state
            .runtime
            .lock()
            .await
            .as_ref()
            .unwrap()
            .last_regen_used_checkpoint(),
        checkpoint
    );
    assert_settled(&mut h, READY_THEN_RESTART).await;
    assert_kept(&h, &[first, second], 2).await;
    h.wm.retire();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_accepted_before_the_restart_hook_carries_the_replay() {
    let Some(binary) = real_worker() else {
        return;
    };
    a_commit_outlives_the_restart(binary, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_replayed_from_a_dead_workers_checkpoint_keeps_the_prefix() {
    let Some(binary) = real_worker() else {
        return;
    };
    a_commit_outlives_the_restart(binary, true).await;
}

/// The commit's job began before the restart hook reached the runtime. The hook's
/// replay is needed (the job is fenced to the dead epoch) and cancels it, but
/// must not roll the commit back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_hook_after_the_commit_began_supersedes_it() {
    let Some(binary) = real_worker() else {
        return;
    };
    let (mut h, first) = seeded(binary).await;
    let before = kill(&h).await;
    let (runtime, launches) = (h.state.runtime.clone(), h.launches.clone());
    *h.on_begin.lock().unwrap() = Some(Box::new(move || {
        // Holds the begun job here until the new worker is Ready and its hook ran.
        launches.add_permits(1);
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let hooked = runtime
                .try_lock()
                .is_ok_and(|guard| guard.as_ref().unwrap().restart_hooks_delivered() > 0);
            if hooked {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "no restart hook");
            std::thread::sleep(Duration::from_millis(1));
        }
    }));
    let (second, revision) = commit_feature(&h, 0x5462_0000, 20.).await;

    let mut finished = next_report(&mut h).await;
    assert_eq!(finished.outcome, "superseded", "{finished:?}");
    assert_eq!(finished.source_revision, revision, "{finished:?}");
    finished = next_report(&mut h).await;
    assert_eq!(finished.outcome, "published", "{finished:?}");
    assert_eq!(finished.source_revision, revision, "{finished:?}");
    assert_restarted(&h, before).await;
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![
            RegenRequest::ToEnd { from: 2 },
            RegenRequest::RevertToEnd { from: 0 }
        ]
    );
    assert_settled(&mut h, READY_THEN_RESTART).await;
    assert_kept(&h, &[first, second], 2).await;
    h.wm.retire();
}

/// No edit is waiting: the hook replays once by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_with_no_pending_edit_replays_exactly_once() {
    let Some(binary) = real_worker() else {
        return;
    };
    let (mut h, first) = seeded(binary).await;
    let before = kill(&h).await;
    h.launches.add_permits(1);
    let replayed = next_report(&mut h).await;
    assert_eq!(replayed.outcome, "published", "{replayed:?}");
    assert_restarted(&h, before).await;
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::RevertToEnd { from: 0 }]
    );
    assert_settled(&mut h, READY_THEN_RESTART).await;
    assert_kept(&h, &[first], 1).await;
    h.wm.retire();
}

/// Removes the document's last record (the second feature's extrude).
fn remove_last(rt: &mut DocumentRuntime, record: RecordId) -> onecad_core::edit::CommandOutcome {
    let outcome = rt.apply(EditCommand::RemoveOperation { record }).unwrap();
    assert_eq!(outcome.dirty.unwrap().from, 3, "nothing left to plan");
    outcome
}

/// The edit the hook stood down for plans nothing: its begin runs the replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_empty_plan_after_a_restart_still_runs_the_replay() {
    let Some(binary) = real_worker() else {
        return;
    };
    let (mut h, first) = seeded(binary).await;
    let second = publish_feature(&mut h, 0x5463_0000, 20.).await;
    let outcome = remove_last(h.state.runtime.lock().await.as_mut().unwrap(), second);
    let before = kill(&h).await;
    h.launches.add_permits(1);
    wait_for_deliveries(&h, READY_THEN_RESTART).await;
    assert_restarted(&h, before).await;
    h.state.scheduler.get().unwrap().handle(&outcome);

    let finished = next_report(&mut h).await;
    assert_eq!(finished.outcome, "published", "{finished:?}");
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![RegenRequest::ToEnd { from: 3 }]
    );
    assert_settled(&mut h, READY_THEN_RESTART).await;
    assert_kept(&h, &[first], 1).await;
    h.wm.retire();
}

/// The restart replay itself is cancelled while it runs, by an edit that plans
/// nothing: the successor inherits the replay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_running_restart_replay_passes_its_debt_to_an_empty_plan() {
    let Some(binary) = real_worker() else {
        return;
    };
    let (mut h, first) = seeded(binary).await;
    let second = publish_feature(&mut h, 0x5464_0000, 20.).await;
    let before = kill(&h).await;
    let (runtime, scheduler) = (h.state.runtime.clone(), h.state.scheduler.clone());
    *h.on_begin.lock().unwrap() = Some(Box::new(move || {
        let mut guard = runtime.try_lock().expect("phase 1 released the lock");
        let outcome = remove_last(guard.as_mut().unwrap(), second);
        scheduler.get().unwrap().handle(&outcome);
    }));
    h.launches.add_permits(1);

    assert_eq!(next_report(&mut h).await.outcome, "superseded");
    let finished = next_report(&mut h).await;
    assert_eq!(finished.outcome, "published", "{finished:?}");
    assert_restarted(&h, before).await;
    assert_eq!(
        drained_jobs(&mut h).await,
        vec![
            RegenRequest::RevertToEnd { from: 0 },
            RegenRequest::ToEnd { from: 3 }
        ]
    );
    assert_settled(&mut h, READY_THEN_RESTART).await;
    assert_kept(&h, &[first], 1).await;
    h.wm.retire();
}
