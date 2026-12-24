//! Checkpoints nobody asked for (ONECAD-374).
//!
//! A checkpoint used to come only from an explicit save or a published rollback, so
//! every commit of an unsaved session replayed the whole history. The regen driver now
//! asks for one after each published commit, undo or replay, once the result is out and
//! with the runtime lock released.
//!
//! The worker can snapshot only its CURRENT head, so a mint is admitted only while that
//! head is still the published document, and only when it can pay for itself:
//!
//! * the publish really replayed [`MIN_REPLAYED_STEPS`] or more. Below that, repeating
//!   the replay is cheap, and a snapshot per commit would push the useful older steps
//!   out of the ladder;
//! * nobody picked anything on that head yet. A pick binds its id in the worker's
//!   partition; a base holding it would resolve later references by that binding, where
//!   a replay asks the ladder;
//! * the head is not a sketch. The feature drawn on it consumes it, and the planner
//!   refuses a base that would swallow its producer (`suffix_sketches_stay_planned`);
//! * its geometry is expected to fit [`HOST_BUDGET`]. The store evicts first, so the
//!   retained steps named to the worker leave room for the new one on both sides.
//!
//! It is best effort like every checkpoint (Invariant 7). Whatever is refused,
//! discarded by the fence, evicted or lost with the worker costs a replay. An automatic
//! checkpoint of a dead worker is not even offered, so a restart replays exactly as it
//! did before there were any. Nothing here is saved: a container never carries
//! checkpoints (SCHEMA §7.7), so its bytes do not depend on what was minted.

use onecad_core::document::record::{KnownOperation, Operation, OperationRecord};
use onecad_core::regen::{
    history_prefix_hash, CheckpointArtifacts, CheckpointBudget, CheckpointMeta, CheckpointStore,
    HistoryPrefixHash, ModelSnapshot, Outcome,
};
use std::sync::Arc;

use super::{CheckpointTicket, DocumentRuntime, RegenReport};

/// The shortest replay worth a snapshot. A step costs about 10 to 20 ms in the measured
/// parts and a snapshot about 4 to 25 ms, so a longer replay than this always costs more
/// than the snapshot that ends it.
pub(super) const MIN_REPLAYED_STEPS: usize = 8;

/// A kernel dump also holds meshes, names and colours. The checkpoint of the measured
/// imports was 1.4 and 5.3 times smaller, so only a dump far beyond that is refused unseen.
const IMPORT_DUMP_RATIO: u64 = 8;

const MIB: u64 = 1 << 20;

/// What one document may retain, in serialized bytes. The worker's shapes behind them
/// take about 5.5 times as much memory (measured on 40 and 200 feature parts), which on
/// the iPad comes out of the app's own process, once per open document.
pub(super) const HOST_BUDGET: CheckpointBudget = if cfg!(target_os = "ios") {
    IPAD_BUDGET
} else {
    DESKTOP_BUDGET
};

const DESKTOP_BUDGET: CheckpointBudget = CheckpointBudget {
    total: 16 * MIB,
    automatic: 4 * MIB,
};

const IPAD_BUDGET: CheckpointBudget = CheckpointBudget {
    total: 8 * MIB,
    automatic: 2 * MIB,
};

impl DocumentRuntime {
    /// Admits a snapshot of the head `report` published, or `None` to skip it: the next
    /// long replay asks again.
    pub(crate) fn prepare_automatic_checkpoint(
        &mut self,
        report: &RegenReport,
    ) -> Option<CheckpointTicket> {
        let Outcome::Published(head) = &report.outcome else {
            return None;
        };
        // An explicit save's mint under way names the steps to retain without this one,
        // and the worker may serve it second.
        if self.checkpoints_are_in_use()
            || !self.is_still_the_head(head, report)
            || !self.is_worth_a_checkpoint(head)
        {
            return None;
        }
        let ticket = self.prepare_checkpoint()?;
        self.checkpoints.make_room_for_automatic();
        let through_head = &self.regen.timeline.records()[..=ticket.step];
        Some(CheckpointTicket {
            automatic: Some(history_prefix_hash(through_head)),
            retain_steps: self.checkpoint_steps(),
            ..ticket
        })
    }

    /// No edit, restart or later publish since `report`, and nothing left to build.
    fn is_still_the_head(&self, head: &ModelSnapshot, report: &RegenReport) -> bool {
        self.matches_runtime_session(&report.runtime_session)
            && self.revision().0 == report.revision
            && self.head_snapshot_id() == Some(head.id)
            && head.step_index.map(|step| step + 1) == Some(self.regen.timeline.cursor())
    }

    fn is_worth_a_checkpoint(&self, head: &ModelSnapshot) -> bool {
        // The snapshot names the steps that ran, so a restore that failed and fell back
        // to step 0 counts in full.
        head.step_states.len() >= MIN_REPLAYED_STEPS
            && !head.bodies.is_empty()
            && !self.head_is_a_sketch()
            && !self.has_picks_on(head)
            && self
                .checkpoints
                .admits_automatic(self.imported_bytes() / IMPORT_DUMP_RATIO)
    }

    fn has_picks_on(&self, head: &ModelSnapshot) -> bool {
        self.promoted
            .keys()
            .any(|(snapshot, _, _)| *snapshot == head.id)
    }

    fn head_is_a_sketch(&self) -> bool {
        let applied = self.regen.timeline.cursor();
        let head = self.regen.timeline.records()[..applied].last();
        head.is_some_and(|record| matches!(&record.op, Operation::Known(KnownOperation::Sketch(_))))
    }

    /// The kernel dumps this document replays its imports from: known before the worker
    /// has to serialize a huge import only to be told that it does not fit.
    fn imported_bytes(&self) -> u64 {
        self.imports
            .values()
            .filter(|blob| blob.codec.is_converted())
            .map(|blob| blob.bytes.len() as u64)
            .sum()
    }

    /// Stores what the worker answered, if it is the history the ticket named: the
    /// planner would reject anything else, and the ladder would keep it all the same.
    pub(super) fn adopt_automatic_checkpoint(
        &mut self,
        step: usize,
        expected: &HistoryPrefixHash,
        artifacts: CheckpointArtifacts,
    ) {
        let picked_since = self
            .latest_snapshot
            .as_ref()
            .is_some_and(|head| self.has_picks_on(head));
        if artifacts.history_prefix_hash != *expected || artifacts.context.is_none() || picked_since
        {
            tracing::info!("checkpoint: DISCARDED at step {step}: not what a replay would build");
            return;
        }
        let size = artifacts.charged_bytes();
        let epoch = self.fencing.get().1;
        let kept = self.checkpoints.save_automatic(step, artifacts, epoch);
        tracing::debug!(
            step,
            size,
            kept = kept.is_some(),
            retained = self.checkpoints.retained_bytes(),
            "checkpoint: automatic"
        );
    }

    /// Memory pressure: Rust offers no checkpoint any more, and the mint admitted here
    /// makes the worker erase its own. What that mint leaves there is a copy of the
    /// head, whose shapes the worker holds anyway. The next long replay starts over.
    pub(crate) fn release_checkpoints(&mut self) -> Option<CheckpointTicket> {
        // Serializing an oversized head would cost memory first.
        if self.checkpoints_are_in_use()
            || self.checkpoints.retained_bytes() == 0
            || !self.checkpoints.admits_automatic(0)
        {
            return None;
        }
        let ticket = self.prepare_checkpoint()?;
        self.checkpoints.invalidate_from(0);
        Some(CheckpointTicket {
            retain_steps: Vec::new(),
            ..ticket
        })
    }

    /// The worker erased its checkpoints from the first step of an accepted plan that ran
    /// an import (SCHEMA §7.7). Offering one would replace it by the replay that stands in
    /// for a failed restore, which binds references less readily than an ordinary one.
    pub(super) fn drop_checkpoints_of_earlier_imports(
        &mut self,
        head: &ModelSnapshot,
        records: &[OperationRecord],
    ) {
        let ran = || head.step_states.iter().map(|(step, _)| *step);
        let is_import = |step: usize| {
            records.get(step).is_some_and(|record| {
                matches!(&record.op, Operation::Known(KnownOperation::ImportStep(_)))
            })
        };
        if let (true, Some(first)) = (ran().any(is_import), ran().min()) {
            self.checkpoints.invalidate_from(first);
        }
    }

    #[cfg(test)]
    pub(crate) fn checkpoint_store(&mut self) -> &mut onecad_core::regen::InMemoryCheckpointStore {
        &mut self.checkpoints
    }

    fn checkpoints_are_in_use(&self) -> bool {
        Arc::strong_count(&self.checkpoint_users) > 1
    }

    /// The checkpoints a plan may start from.
    pub(super) fn offered_checkpoints(&mut self) -> Vec<CheckpointMeta> {
        self.checkpoints.retain_automatic_of(self.fencing.get().1);
        self.checkpoints.list()
    }
}
