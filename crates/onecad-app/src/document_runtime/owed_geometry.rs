//! Geometry a regen owed while no worker was connected (ONECAD-536).
//!
//! A regen that fails [`NotConnected`](onecad_core::regen::EngineError::NotConnected)
//! leaves its accepted history in the timeline, unregenerated (it is never rolled
//! back: `RegenReport::worker_unavailable`). After a worker DEATH the restart hook
//! replays from 0 on the next Ready. A slow FIRST handshake has no death, so this
//! module remembers the debt and the manager's ready hook pays it.
//!
//! Every transition below runs under the runtime lock, which is what makes "one
//! replay per debt" hold whatever order the two sides land in:
//!
//! * failure recorded, then Ready: `finish_regen` marks the debt; the ready hook
//!   enqueues ONE replay. The debt stays marked until a job that covers the head
//!   BEGINS, and that job hands it back if it ends `cancelled` or `superseded`
//!   without publishing (a preview cancelled it, or nothing succeeded it).
//! * Ready, then failure recorded (the plan failed before the handshake finished,
//!   its `finish_regen` ran after the hook): the hook found nothing owed and left
//!   `ready_since_begin`; `finish_regen` sees it and asks the driver to
//!   re-prepare its own request at once, because no later Ready will come.
//! * a covering regen prepared meanwhile: `begin_regen` absorbs the debt, so a
//!   Ready cannot enqueue a replay that would cancel that job (a `cancelled`
//!   terminal for a fresh commit would roll the feature back). If it in turn fails
//!   `NotConnected`, its own finish re-marks the debt.
//! * an edit accepted but its regen not begun yet (the commit paths request it
//!   after releasing the lock): the hook stands down the same way, because that
//!   request would cancel the replay (or the replay would begin at the edit's
//!   revision and be cancelled there, with the same rollback). The edit's job
//!   absorbs the debt when it begins. If its own plan is empty (it deleted the
//!   last feature), that begin runs the from-0 replay instead; so does an empty
//!   plan that replaced a queued replay or a carrier that published nothing. A
//!   preview is left a preview: it shows the rolled-back prefix, and the debt
//!   waits for the next covering regen.
//! * a restart: the new worker has no head, so the whole head is owed again. The
//!   restart hook enqueues its from-0 replay, or stands down for an accepted edit
//!   whose regen has not begun, exactly like the ready hook (not fired for that
//!   Ready). Recording the debt in both cases is what lets a successor inherit
//!   the replay when something cancels it.
//! * a job the scheduler cancelled before it began (ONECAD-547): the driver skips
//!   it without calling `begin_regen`, so none of this state moves.
//! * an ordinary edit or undo whose job was overtaken (cancelled, superseded or never
//!   begun) by a request that plans nothing: nobody else will build it, so that
//!   begin replays from 0 too. No worker was missing, so `behind` tracks it apart
//!   from the debt: set by a change of an applied record, cleared by a publish that
//!   covers the applied prefix.
//! * the readiness-gated first build (`api::schedule_initial_regen`) resolves on
//!   the same first Ready as the ready hook. Whichever takes the lock first
//!   enqueues the from-0 replay; a replay queued by either makes the other stand
//!   down. While geometry is owed, the gate also stands down for an accepted
//!   edit whose regen has not begun, exactly like the hook (the debt's replay is
//!   a from-0 first build).
//!
//! The replay is `RevertToEnd { from: 0 }`. `from` only caps the planner's
//! checkpoint ceiling (`start_step` is a hash-validated checkpoint or 0), and no
//! checkpoint can come from a worker that has not been Ready yet, so a lower
//! floor would not shorten anything. `RevertToEnd` claims exactly the outstanding
//! `unaccepted_edit`, like the restart replay: a content edit that never published
//! is still claimed, and a pure append's own claim covers no later step.

use onecad_core::regen::{Outcome, RegenRequest};

use super::DocumentRuntime;

#[derive(Debug, Default)]
pub(super) struct OwedGeometry {
    /// A regen of the head failed `NotConnected` and no job covering the head
    /// has begun since (or the one that began handed it back).
    owed: bool,
    /// A ready hook reached this runtime after the last `begin_regen`.
    ready_since_begin: bool,
    /// The last `NotConnected` finish came after that ready hook.
    retry_now: bool,
    /// The ready or the restart hook enqueued a head replay on this runtime.
    hook_replayed: bool,
    /// The ready hook or the gated first build enqueued a from-0 replay that
    /// has not begun; the other one stands down.
    replay_queued: bool,
    /// No later Ready is due for the debt: a hook (or the gate) left it to an
    /// accepted edit's regen or to a queued replay, or its carrier published
    /// nothing. The next covering begin then pays it even if its own plan is
    /// empty. Held until a job that carried the debt settles.
    deferred: bool,
    /// Fencing revision of the last `begin_regen`.
    begun_at: u64,
    /// Fencing revision of the begun job that absorbed the debt, until it
    /// finishes.
    carried_by: Option<u64>,
    /// An applied record changed (an edit, an undo) and no publish has covered the
    /// applied prefix since: the job that was to build it may have been overtaken.
    behind: bool,
    /// Ready hooks delivered to this runtime (tests wait on it).
    #[cfg(test)]
    ready_hooks: usize,
    /// Restart hooks delivered to this runtime (tests wait on it).
    #[cfg(test)]
    restart_hooks: usize,
    /// Gated first-build claims that reached this runtime (tests wait on it).
    #[cfg(test)]
    initial_claims: usize,
}

impl OwedGeometry {
    /// `begin_regen` ran at fencing revision `revision`; `covers_head` when it
    /// prepared a job that regenerates the whole applied prefix (not a preview,
    /// not an empty plan).
    pub(super) fn note_begin(&mut self, revision: u64, covers_head: bool) {
        self.begun_at = revision;
        self.ready_since_begin = false;
        self.retry_now = false;
        // Either this is the queued replay, or a newer request replaced it.
        self.replay_queued = false;
        // A job that absorbed the debt and never reached `finish_regen`.
        if self.carried_by.take().is_some() {
            self.owed = true;
            self.deferred = true;
        }
        if covers_head && std::mem::take(&mut self.owed) {
            self.carried_by = Some(revision);
        }
    }

    /// `finish_regen` settled the job prepared at `source_revision` on this
    /// runtime.
    pub(super) fn note_finish(
        &mut self,
        source_revision: u64,
        outcome: &Outcome,
        worker_unavailable: bool,
    ) {
        let carried = self.carried_by == Some(source_revision);
        if carried {
            self.carried_by = None;
        }
        if !worker_unavailable
            && carried
            && matches!(outcome, Outcome::Cancelled | Outcome::Superseded)
        {
            // Nothing was published: whoever cancelled or superseded it (a
            // newer regen, a preview, the stranded retry) now carries the debt.
            // No later Ready is due, so even an empty plan must pay it.
            self.owed = true;
            self.deferred = true;
            return;
        }
        if carried {
            self.deferred = false;
        }
        if worker_unavailable {
            self.owed = true;
            self.retry_now = self.ready_since_begin;
        }
    }

    /// A mutation changed an applied record, so the head is behind the timeline.
    pub(super) fn note_applied_change(&mut self) {
        self.behind = true;
    }

    /// A publish covered the whole applied prefix of the current timeline.
    pub(super) fn note_head_published(&mut self) {
        self.behind = false;
    }

    /// The restarted worker holds no head, so the whole head is owed again,
    /// whatever was owed or carried before.
    fn note_restart(&mut self) {
        #[cfg(test)]
        {
            self.restart_hooks += 1;
        }
        self.owed = true;
        self.deferred = true;
        // A job begun in the previous life can neither pay nor hand back this debt.
        self.carried_by = None;
    }

    /// Whether a begin whose own plan came out empty runs the from-0 replay
    /// instead: for a debt nobody else will pay, or for an accepted change whose own
    /// job was overtaken. A debt that is not deferred stays with the ready hook.
    pub(super) fn empty_plan_replays(&self) -> bool {
        self.replays_deferred_debt() || (self.behind && !self.owed)
    }

    /// A carrier still marked here was abandoned by the scheduler
    /// (cancel grace): one job runs at a time.
    fn replays_deferred_debt(&self) -> bool {
        (self.deferred && self.owed) || self.carried_by.is_some()
    }
}

impl DocumentRuntime {
    /// The restart hook reached this runtime: the replay to enqueue, unless an
    /// accepted edit's regen has not begun. That request would cancel the replay,
    /// so its job carries the debt instead; the planner starts it at step 0 (or at
    /// a checkpoint it restores), because the new worker has no head.
    pub(super) fn replay_after_restart(&mut self) -> Option<RegenRequest> {
        let edit_awaiting_regen = self.edit_awaiting_regen();
        let state = &mut self.owed_geometry;
        state.note_restart();
        if edit_awaiting_regen {
            return None;
        }
        state.replay_queued = true;
        state.hook_replayed = true;
        Some(RegenRequest::RevertToEnd { from: 0 })
    }

    /// The manager's ready hook (a Ready no death preceded) reached this runtime:
    /// the replay to enqueue, if a worker-less regen owed one and no queued job
    /// will pay it.
    pub fn on_worker_ready(&mut self) -> Option<RegenRequest> {
        let edit_awaiting_regen = self.edit_awaiting_regen();
        let state = &mut self.owed_geometry;
        #[cfg(test)]
        {
            state.ready_hooks += 1;
        }
        state.ready_since_begin = true;
        if edit_awaiting_regen {
            state.deferred = state.owed || state.carried_by.is_some();
            return None;
        }
        if !state.owed || state.replay_queued {
            return None;
        }
        state.deferred = true;
        state.replay_queued = true;
        state.hook_replayed = true;
        Some(RegenRequest::RevertToEnd { from: 0 })
    }

    /// Whether the readiness-gated first build may enqueue its from-0 replay:
    /// `false` when a hook already enqueued one, or when geometry is
    /// owed and an accepted edit's regen (which pays it) has not begun. Its
    /// replay covers any owed geometry, so the hook will not enqueue a second.
    pub fn claim_initial_regen(&mut self) -> bool {
        let edit_awaiting_regen = self.edit_awaiting_regen();
        let state = &mut self.owed_geometry;
        #[cfg(test)]
        {
            state.initial_claims += 1;
        }
        if state.hook_replayed {
            return false;
        }
        state.deferred |= state.owed;
        if state.owed && edit_awaiting_regen {
            return false;
        }
        state.replay_queued = true;
        true
    }

    /// An edit was accepted whose caller queues a regen, and that regen has not
    /// begun: the commit paths request it after releasing the lock, so a
    /// Ready-time replay enqueued now would race it.
    fn edit_awaiting_regen(&self) -> bool {
        self.regen_requested_at > self.owed_geometry.begun_at
    }

    /// Consumes "the `NotConnected` failure just finished landed after the ready
    /// hook". The regen driver re-prepares its request when it is set; the
    /// re-prepare's `begin_regen` absorbs the debt.
    pub fn take_ready_retry(&mut self) -> bool {
        std::mem::take(&mut self.owed_geometry.retry_now)
    }

    #[cfg(test)]
    pub(crate) fn owes_geometry(&self) -> bool {
        self.owed_geometry.owed
    }

    /// Gated first-build claims so far (see [`Self::ready_hooks_delivered`]).
    #[cfg(test)]
    pub(crate) fn initial_claims_seen(&self) -> usize {
        self.owed_geometry.initial_claims
    }

    /// Restart hooks delivered so far (see [`Self::ready_hooks_delivered`]).
    #[cfg(test)]
    pub(crate) fn restart_hooks_delivered(&self) -> usize {
        self.owed_geometry.restart_hooks
    }

    /// Ready hooks delivered so far: the test's proof that a hook's locked
    /// section (and any enqueue in it) has run.
    #[cfg(test)]
    pub(crate) fn ready_hooks_delivered(&self) -> usize {
        self.owed_geometry.ready_hooks
    }
}

#[cfg(test)]
mod tests {
    use super::OwedGeometry;
    use onecad_core::regen::{EngineError, Outcome};

    fn owing() -> OwedGeometry {
        OwedGeometry {
            owed: true,
            ..OwedGeometry::default()
        }
    }

    #[test]
    fn a_covering_job_that_never_published_hands_the_debt_back() {
        for unpublished in [Outcome::Cancelled, Outcome::Superseded] {
            let mut state = owing();
            state.note_begin(5, true);
            assert!(!state.owed, "the covering job absorbed it");
            state.note_finish(5, &unpublished, false);
            assert!(state.owed, "{unpublished:?} published nothing");
            assert!(
                state.replays_deferred_debt(),
                "an empty-plan successor pays it"
            );
        }
    }

    #[test]
    fn only_the_job_that_carried_the_debt_hands_it_back() {
        let mut state = owing();
        state.note_begin(5, true);
        state.note_finish(5, &Outcome::NoOp, false);
        assert!(!state.owed, "settled without a cancel");
        state.note_begin(6, true);
        state.note_finish(6, &Outcome::Cancelled, false);
        assert!(!state.owed, "this job carried no debt");

        let mut state = owing();
        state.note_begin(7, false);
        state.note_finish(7, &Outcome::Cancelled, false);
        assert!(state.owed, "a preview never carried it");
    }

    #[test]
    fn a_deferral_passes_to_the_successor_of_a_cancelled_carrier() {
        let mut state = OwedGeometry {
            deferred: true,
            ..owing()
        };
        state.note_begin(5, true);
        state.note_finish(5, &Outcome::Cancelled, false);
        assert!(
            state.replays_deferred_debt(),
            "an empty-plan successor still runs the deferred replay"
        );
        state.note_begin(6, true);
        state.note_finish(6, &Outcome::NoOp, false);
        assert!(!state.deferred, "settled by the job that carried it");
    }

    #[test]
    fn a_job_of_the_previous_life_does_not_settle_a_restart_debt() {
        let mut state = owing();
        state.note_begin(5, true);
        state.note_restart();
        let crashed = Outcome::EngineFailed(EngineError::Crashed {
            message: "worker died".into(),
        });
        state.note_finish(5, &crashed, false);
        assert!(state.replays_deferred_debt());
    }

    #[test]
    fn a_carried_debt_whose_job_never_finished_is_owed_again() {
        let mut state = owing();
        state.note_begin(5, true);
        state.note_begin(6, false);
        assert!(state.owed);
    }
}
