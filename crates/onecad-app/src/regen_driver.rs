use crate::{
    document_runtime::{adopt_isolated, CheckpointTicket, DocumentRuntime, RegenReport},
    dto::DocumentProjection,
};
use onecad_core::regen::{CancelToken, Outcome, RegenDirective, RegenRequest};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::{watch, Mutex};
/// The boxed future the regen driver hands the scheduler (the driver closure is a
/// distinct type per call, so it is type-erased for the scheduler's `select!`).
pub type BoxFut = Pin<Box<dyn Future<Output = Outcome> + Send>>;

/// A post-regen completion sink: called once per finished regen with the
/// [`RegenReport`] + refreshed [`DocumentProjection`]. The production wrapper
/// forwards typed events through [`crate::api::emit_regen_events`]; tests inject
/// a channel sink to assert the real scheduler/driver wiring without a UI.
pub type RegenEmitter = Arc<dyn Fn(&RegenReport, &DocumentProjection) + Send + Sync>;

/// A regen START sink: called once per job that actually got a prepared plan,
/// before the unlocked drive phase. The production wrapper emits
/// [`crate::events::REGEN_STARTED`] so the frontend can show a busy indicator; every
/// other caller passes the no-op ([`regen_driver_with_emitter`]).
pub type RegenStartEmitter = Arc<dyn Fn(&str) + Send + Sync>;

/// A post-PUBLISH sink, awaited after the driver's own post-publish work (the
/// DI-4 element re-bind) and therefore after the resolution ladder has had its
/// chance to re-bind persisted element ids.
///
/// Ordering is the whole reason this is a hook rather than a spawn inside the
/// completion sink: WP-P's projection staleness check re-projects from persisted
/// `ElementId`s, and probing before the re-bind would report a freshly-republished
/// projection as stale purely because its source had not been re-bound yet.
///
/// It takes the job's [`CancelToken`] and is SKIPPED outright when that has
/// already fired: a superseding regen is queued, its own publish will re-probe,
/// and paying for this one's worker round-trips would only delay it. Same
/// best-effort gate as [`mint_checkpoint`].
///
/// Every test harness passes the no-op ([`regen_driver_with_emitter`]).
pub type RegenPostPublish =
    Arc<dyn Fn(CancelToken) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// Builds the app-layer regen driver over an explicit completion [`RegenEmitter`]
/// (plan "app layer runs the executor"), with NO start sink — the shape every
/// test harness wants. See [`regen_driver_with_started`] for the full seam.
///
/// **Fencing goes live (R-WP11):** the driver holds the single-writer lock only
/// for the two short phases that mutate the document — phase 1
/// ([`begin_regen`](DocumentRuntime::begin_regen): compile the plan + clone a
/// scratch session) and phase 3 ([`finish_regen`](DocumentRuntime::finish_regen):
/// commit or supersede). The slow worker IO (phase 2,
/// [`PreparedRegen::drive`](crate::document_runtime::PreparedRegen::drive)) runs
/// with the lock **released**, so an edit can land during it, advance the fencing
/// tokens, and supersede the stale prepare via the executor's revision gate.
/// Debounce/coalesce/preview-priority stay in the [`onecad_core::regen::RegenScheduler`] (policy only).
pub fn regen_driver_with_emitter(
    runtime: Arc<Mutex<Option<DocumentRuntime>>>,
    emit: RegenEmitter,
    autosave_tick: Arc<watch::Sender<u64>>,
) -> impl Fn(RegenDirective) -> BoxFut + Send + Sync + 'static {
    regen_driver_with_started(
        runtime,
        emit,
        Arc::new(|_| {}),
        Arc::new(|_| Box::pin(async {})),
        autosave_tick,
    )
}

/// [`regen_driver_with_emitter`] plus a [`RegenStartEmitter`] fired right after
/// [`begin_regen`](DocumentRuntime::begin_regen) hands back a prepared plan — the
/// ONE point where "a regen is really going to run" is known, and the lock is
/// already released. A no-op regen never reaches it (it has no work to be busy
/// about), which is why the pairing with the completion sink is one-directional.
pub fn regen_driver_with_started(
    runtime: Arc<Mutex<Option<DocumentRuntime>>>,
    emit: RegenEmitter,
    on_started: RegenStartEmitter,
    post_publish: RegenPostPublish,
    autosave_tick: Arc<watch::Sender<u64>>,
) -> impl Fn(RegenDirective) -> BoxFut + Send + Sync + 'static {
    move |directive: RegenDirective| {
        let runtime = runtime.clone();
        let emit = emit.clone();
        let on_started = on_started.clone();
        let post_publish = post_publish.clone();
        let autosave_tick = autosave_tick.clone();
        Box::pin(async move {
            let mut retry: Option<StrandedRetry> = None;
            let mut ready_retried = false;
            let (report, cancel) = loop {
                // Phase 1 (locked): compile the plan + clone the scratch session. An EMPTY
                // plan (a no-op-producing request — a rolled-back append, an already-current
                // timeline) still emits exactly ONE NoOp completion so the frontend awaiter's
                // `regen-finished{noop}` anti-hang terminal fires in production (finding 4):
                // returning silently here would strand the awaiter until its 8 s fallback.
                let prepared = {
                    let mut guard = runtime.lock().await;
                    let Some(rt) = guard.as_mut() else {
                        return Outcome::NoOp; // document closed while the job was queued.
                    };
                    if directive
                        .runtime_session
                        .as_deref()
                        .is_some_and(|expected| !rt.matches_runtime_session(expected))
                    {
                        return Outcome::NoOp;
                    }
                    // A retry belongs to the runtime that owed the work. If the slot was
                    // swapped meanwhile, the replacement's own open lane regenerates it.
                    if retry
                        .as_ref()
                        .is_some_and(|retry| !rt.matches_runtime_session(&retry.runtime_session))
                    {
                        return Outcome::Superseded;
                    }
                    // ONECAD-547: overtaken while it waited for the lock. Beginning
                    // now would prepare at the successor's revision and absorb the
                    // debt the successor must carry. It has no terminal: whoever
                    // awaits this request ends on the successor's.
                    if directive.cancel.is_cancelled() {
                        return Outcome::Superseded;
                    }
                    match rt.begin_regen(directive.request) {
                        Some(prepared) => prepared,
                        None => {
                            let report = rt.noop_report();
                            let projection = rt.projection();
                            drop(guard);
                            emit(&report, &projection);
                            return Outcome::NoOp;
                        }
                    }
                };
                // The job has real work: announce it BEFORE the (slow) drive phase, so
                // the busy indicator is up for the whole time the worker is out.
                let runtime_session = prepared.runtime_session();
                on_started(&runtime_session);
                // Phase 2 (UNLOCKED): drive the worker; concurrent edits may supersede.
                let cancel = directive.cancel.clone();
                let mut driven = prepared.drive(cancel.clone()).await;
                // Phase 2.5 (locked) + 2.6 (UNLOCKED), WP-D1: a regen that HALTED at some
                // record gets ONE further from-0 pass that excludes that record's
                // unprovable closure, so a broken feature cannot wipe bodies outside it.
                // Only the second result is finished — the truncated one is never
                // published, so the user never sees it flash and no awaiter settles twice.
                let isolation = {
                    let mut guard = runtime.lock().await;
                    let Some(rt) = guard.as_mut() else {
                        return Outcome::NoOp; // document closed during the worker IO.
                    };
                    rt.begin_isolation_regen(&driven)
                };
                if let Some(prepared) = isolation {
                    // Adopt the isolation pass ONLY if it published: a worker that dies
                    // or is cancelled inside its window must cost the isolation benefit,
                    // never the halted pass's own publish (`adopt_isolated`).
                    driven = adopt_isolated(driven, prepared.drive(cancel.clone()).await);
                }
                // Phase 3 (locked): commit iff still current, then emit events.
                let attempts = retry.as_ref().map_or(0, |retry| retry.attempts);
                let (report, projection, stranded, ready_retry) = {
                    let mut guard = runtime.lock().await;
                    let Some(rt) = guard.as_mut() else {
                        return Outcome::NoOp; // document closed during the worker IO.
                    };
                    let mut report = rt.finish_regen(driven);
                    let stranded = rt.take_stranded_regen();
                    let ready_retry = rt.take_ready_retry();
                    // The scheduler fires the token only for a newer request (or
                    // at shutdown, which drops this future), so a successor owns
                    // the terminal. This job may have begun at the revision of the
                    // very commit that request belongs to (ONECAD-547): `cancelled`
                    // here would settle that commit's awaiter and roll it back.
                    if cancel.is_cancelled() && matches!(report.outcome, Outcome::Cancelled) {
                        report.outcome = Outcome::Superseded;
                    }
                    let projection = rt.projection();
                    (report, projection, stranded, ready_retry)
                };
                emit(&report, &projection);
                // ONECAD-536: the worker became Ready while this plan was failing
                // `NotConnected`, and its ready hook found nothing owed yet. No
                // later Ready will replay it, so re-prepare now — once: a second
                // `NotConnected` means the worker died again, and the restart hook
                // owns that replay. Its own flag bounds it, so it never spends
                // one of the stranded retries.
                if ready_retry && !ready_retried && !cancel.is_cancelled() {
                    tracing::info!(
                        target: "onecad_lib::regen",
                        "worker became ready during a not-connected regen; re-preparing it"
                    );
                    ready_retried = true;
                    retry = Some(StrandedRetry {
                        runtime_session,
                        attempts,
                    });
                    continue;
                }
                if stranded && owes_stranded_retry(&report, &cancel, attempts) {
                    tracing::info!(
                        target: "onecad_lib::regen",
                        attempt = attempts + 1,
                        "regen superseded with no successor queued; re-preparing the owed request"
                    );
                    retry = Some(StrandedRetry {
                        runtime_session,
                        attempts: attempts + 1,
                    });
                    continue;
                }
                break (report, cancel);
            };
            // A published regen produced new geometry outputs worth autosaving
            // (the debounce coalesces the edit-tick + this publish-tick).
            if report.published() {
                autosave_tick.send_modify(|v| *v = v.wrapping_add(1));
                // BEFORE the re-bind: it installs ids in the partition the checkpoint
                // would copy, and a head restored from it would then bind them where a
                // replay leaves them to the ladder.
                if !cancel.is_cancelled() {
                    let rollback = matches!(directive.request, RegenRequest::ToStep(_));
                    mint_checkpoint(&runtime, |rt| {
                        if rollback {
                            rt.prepare_checkpoint()
                        } else {
                            rt.prepare_automatic_checkpoint(&report)
                        }
                    })
                    .await;
                }
                // DI-4: a freshly opened document's persisted ElementIds are not in
                // the worker's partition — it is minted on demand and died with the
                // last process — so an authored face colour has nothing to paint.
                // This is the first moment a head snapshot exists to resolve
                // against. It is a no-op once the ids are bound, and deliberately
                // off the LOCKED phases: it does worker round trips of its own and
                // must never sit in the edit path.
                // Skipped once a newer request is queued: its own publish
                // replaces this partition and re-arms the pass.
                let rebind = if cancel.is_cancelled() {
                    None
                } else {
                    let mut guard = runtime.lock().await;
                    guard.as_mut().and_then(|rt| {
                        rt.has_unbound_persisted_elements()
                            .then(|| rt.prepare_persisted_rebind())
                            .flatten()
                    })
                };
                if let Some(ticket) = rebind {
                    let result = ticket.drive().await;
                    let (bound, unresolved) = {
                        let mut guard = runtime.lock().await;
                        guard
                            .as_mut()
                            .map(|rt| rt.adopt_persisted_rebind(result))
                            .unwrap_or_default()
                    };
                    tracing::debug!(
                        target: "onecad_lib::regen",
                        bound,
                        unresolved,
                        "rebind: persisted element ids re-bound after publish"
                    );
                }
                // AFTER the re-bind, and with the lock released: the WP-P
                // projection staleness pass. It is the last thing a publish owes
                // and the first that must not hold anything up — so a job that
                // has already been superseded skips it entirely and lets the
                // queued regen's own publish re-probe (the `mint_checkpoint`
                // gate, for the same reason).
                if !cancel.is_cancelled() {
                    post_publish(cancel.clone()).await;
                }
            }
            report.outcome
        })
    }
}

/// Bound on consecutive re-preparations of one directive. Each retry needs a
/// fresh document mutation to be superseded again, so this only stops a
/// pathological mutator from pinning the regen lane.
const MAX_STRANDED_RETRIES: usize = 16;

/// Identity of the runtime whose superseded regen is being re-prepared.
struct StrandedRetry {
    runtime_session: String,
    attempts: usize,
}

/// `true` when a `Superseded` terminal left the document owing this regen.
///
/// The caller has already asked the runtime whether the supersede came only
/// from mutations that queue no regen (`take_stranded_regen`): an edit that
/// needs none (rename, colour, visibility) still advances the fencing revision,
/// so it supersedes the in-flight result while queueing nothing. Without a retry
/// the accepted history would never receive geometry, and a hard failure
/// relabelled `Superseded` would never be reported. A fired cancel token means
/// a newer request arrived meanwhile and owns the work.
fn owes_stranded_retry(report: &RegenReport, cancel: &CancelToken, attempts: usize) -> bool {
    if !matches!(report.outcome, Outcome::Superseded) || cancel.is_cancelled() {
        return false;
    }
    if attempts >= MAX_STRANDED_RETRIES {
        tracing::error!(
            target: "onecad_lib::regen",
            attempts,
            "regen kept being superseded without a successor; giving up on this directive"
        );
        return false;
    }
    true
}

/// Best-effort checkpoint mint at the head a just-published regen settled on. `admit`
/// decides under the lock whether this head gets one:
///
/// * after a commit, an undo or a replay, only when that replayed many steps
///   (`document_runtime::automatic_checkpoint`, ONECAD-374);
/// * after a **rollback**, whatever it cost to replay (HISTORY-HARDEN H8).
///
/// ## What the rollback mint actually accelerates
///
/// It does NOT speed up repeat rollbacks — a `ToStep(k)` preview picks a checkpoint
/// at `≤ k − 1`, so a checkpoint AT `k` is invisible to it. What it accelerates is the
/// **next step of the rollback workflow**: rolling back to cursor `c` and then
/// inserting a feature at the cursor dirties `[c, len)`, which schedules
/// `ToEnd { from: c }`, whose checkpoint ceiling is exactly `c − 1 == k` — the
/// checkpoint minted here. The roll-back → insert → roll-forward loop is the whole
/// point of the rollback bar, and it used to replay from 0 on every iteration.
///
/// **Strictly best-effort (Invariant 7).** Skipped when another request is already
/// queued (the cancel token fired) so an interactive scrub of the rollback bar does not
/// pay a `SaveCheckpoint` per row; skipped when `admit` refuses; and dropped by
/// [`adopt_checkpoint`](DocumentRuntime::adopt_checkpoint)'s fencing recheck if an edit
/// or a worker restart landed during the round-trip. A failed mint costs a replay,
/// never correctness.
///
/// The worker round-trip runs **unlocked** (the `save_document` five-phase pattern), so
/// the mint never stalls an edit; the re-lock re-checks the runtime identity because a
/// close/open can interleave.
async fn mint_checkpoint(
    runtime: &Arc<Mutex<Option<DocumentRuntime>>>,
    admit: impl FnOnce(&mut DocumentRuntime) -> Option<CheckpointTicket>,
) {
    let (ticket, engine, session) = {
        let mut guard = runtime.lock().await;
        let Some(rt) = guard.as_mut() else {
            return;
        };
        let Some(ticket) = admit(rt) else {
            return;
        };
        (ticket, rt.engine_arc(), rt.runtime_session())
    };
    let Ok(artifacts) = engine
        .save_checkpoint(ticket.step(), ticket.retain_steps())
        .await
    else {
        return;
    };
    let mut guard = runtime.lock().await;
    if let Some(rt) = guard
        .as_mut()
        .filter(|rt| rt.matches_runtime_session(&session))
    {
        rt.adopt_checkpoint(ticket, artifacts);
    }
}

/// Memory pressure: the document gives up its checkpoints, in Rust and in its worker.
/// Best effort, like the mints, and skipped while a regen or a mint relies on them.
pub async fn release_checkpoints(runtime: &Arc<Mutex<Option<DocumentRuntime>>>) {
    let (ticket, engine) = {
        let mut guard = runtime.lock().await;
        let Some(rt) = guard.as_mut() else {
            return;
        };
        let Some(ticket) = rt.release_checkpoints() else {
            return;
        };
        (ticket, rt.engine_arc())
    };
    let erased = engine
        .save_checkpoint(ticket.step(), ticket.retain_steps())
        .await;
    if let Err(error) = erased {
        tracing::info!("checkpoint: the worker keeps its own until the next mint: {error}");
    }
}
