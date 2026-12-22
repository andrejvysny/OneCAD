//! Operation inputs the §10 veto refused after an edit, remembered so that a later
//! claim-free replay of the SAME history refuses them again (SCHEMA §7.2).
//!
//! `editedFrom` describes one plan. Once the edit is published, an undo, redo,
//! restart or reopen replay claims nothing, and a stored anchor that a congruent
//! twin now occupies would bind the refused input to that twin. The refusal is
//! therefore keyed by the history that produced it, up to and including the
//! refused operation: undoing the edit or re-picking the input changes the key and
//! lifts it, a replay of the same records does not.
//!
//! Only a step that HALTED is remembered. Nothing after it runs in that plan, so
//! claiming an edit just below it reaches no other operation.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use onecad_core::document::repair::{RepairReason, RepairState};
use onecad_core::edit::EditCommand;
use onecad_core::history::{StepState, Timeline};
use onecad_core::ids::RecordId;
use onecad_core::regen::{history_prefix_hash, HistoryPrefixHash};

use super::anchor_staleness::RebindContext;
use super::DocumentRuntime;

#[derive(Debug, Clone, Default)]
pub(super) struct RefusedInputs(BTreeMap<RecordId, HashSet<HistoryPrefixHash>>);

impl RefusedInputs {
    /// The refusals a file carries, re-keyed on the timeline it was opened with.
    pub(super) fn from_repair(repair: &RepairState, timeline: &Timeline) -> Self {
        let mut refused = Self::default();
        for item in repair.items().iter().filter(|item| item.refused_after_edit) {
            refused.remember(timeline, item.step_index);
        }
        refused
    }

    fn remember(&mut self, timeline: &Timeline, step: usize) {
        if let Some((record, key)) = key_at(timeline, step) {
            self.0.entry(record).or_default().insert(key);
        }
    }

    fn covers(&self, timeline: &Timeline, step: usize) -> bool {
        // The hash serializes the whole prefix, so ask for the record first.
        let record = timeline.records().get(step).map(|record| record.record_id);
        record.is_some_and(|record| self.0.contains_key(&record))
            && key_at(timeline, step).is_some_and(|(record, key)| self.0[&record].contains(&key))
    }

    /// The `editedFrom` that keeps the first remembered refusal a plan over
    /// `timeline` would reach refused. `excluded` names the records it skips.
    pub(super) fn claim(
        &self,
        timeline: &Timeline,
        target: usize,
        excluded: &BTreeSet<RecordId>,
    ) -> Option<usize> {
        if self.0.is_empty() {
            return None;
        }
        let end = timeline.cursor().min(target.saturating_add(1));
        (1..end)
            .find(|&step| {
                let record = &timeline.records()[step];
                !record.suppressed
                    && !excluded.contains(&record.record_id)
                    && self.covers(timeline, step)
            })
            .map(|step| step - 1)
    }

    fn forget(&mut self, timeline: &Timeline, record: RecordId) {
        let step = timeline
            .records()
            .iter()
            .position(|candidate| candidate.record_id == record);
        if let Some((_, key)) = step.and_then(|step| key_at(timeline, step)) {
            if let Some(keys) = self.0.get_mut(&record) {
                keys.remove(&key);
            }
        }
    }
}

fn key_at(timeline: &Timeline, step: usize) -> Option<(RecordId, HistoryPrefixHash)> {
    let prefix = timeline.records().get(..=step)?;
    Some((prefix[step].record_id, history_prefix_hash(prefix)))
}

/// The lower of two `editedFrom` floors.
pub(super) fn lower_claim(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    a.into_iter().chain(b).min()
}

impl DocumentRuntime {
    /// The refusals this runtime's plans honour: none in a component working
    /// runtime, which replays symmetric definitions context-free.
    pub(super) fn refusals_in_force(&self) -> RefusedInputs {
        match self.rebind_context {
            RebindContext::PerEntry => self.refused_inputs.clone(),
            RebindContext::ContextFree => RefusedInputs::default(),
        }
    }

    /// Fenced-publish hook, after the derived writebacks: remembers the halted
    /// inputs this publish refused as `ambiguous` under the edit claim it carried.
    pub(super) fn settle_refused_inputs(&mut self, edited_from: Option<usize>) {
        let Some(floor) = edited_from else {
            return;
        };
        let timeline = &self.regen.timeline;
        for item in self.regen.repair.items() {
            if item.reason == RepairReason::Ambiguous
                && !item.seeded
                && item.step_index > floor
                && timeline.state(item.step_index) == Some(&StepState::NeedsRepair)
            {
                self.refused_inputs.remember(timeline, item.step_index);
            }
        }
    }

    /// A re-picked input is current evidence even when it reads exactly like the
    /// refused one, for example a twin picked at the very point of the old anchor.
    pub(super) fn accept_repicked_inputs(&mut self, records: &[RecordId]) {
        for record in records {
            self.refused_inputs.forget(&self.regen.timeline, *record);
        }
    }

    /// The repair state a save writes: an item is marked only while the saved
    /// records are the ones it was refused under.
    pub(super) fn repair_for_persistence(&self) -> RepairState {
        let mut repair = self.regen.repair.clone();
        repair.mark_refused_after_edit(|item| {
            item.reason == RepairReason::Ambiguous
                && self
                    .refused_inputs
                    .covers(&self.regen.timeline, item.step_index)
        });
        repair
    }
}

/// The records whose input a command re-picks.
pub(super) fn repicked_records(commands: &[EditCommand]) -> Vec<RecordId> {
    commands
        .iter()
        .filter_map(|command| match command {
            EditCommand::EditOperationInput { record, .. } => Some(*record),
            _ => None,
        })
        .collect()
}
