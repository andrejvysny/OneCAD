//! Operation inputs whose stored anchor an edit may have outdated, remembered so
//! that a later claim-free replay of the SAME history resolves them under the §10
//! veto again (SCHEMA §7.2).
//!
//! `editedFrom` describes one plan. Once the edit is published, an undo, redo,
//! restart, reopen or roll-forward claims nothing, and an anchor that a congruent
//! twin now occupies would bind the input to that twin. Two kinds are remembered:
//!
//! * an input the veto refused as `ambiguous` on a step that halted;
//! * every input of a step that was hidden (rolled back or suppressed) when the
//!   edit was made: it is resolved for the first time when the step returns.
//!
//! The key is the operation, the history BELOW it and the reference itself.
//! Undoing the edit or re-picking the input changes the key and lifts it; a replay
//! of the same records, another parameter of the operation and the decision for
//! another input do not.
//!
//! An input is accepted once its operation was built from that very key with no
//! edit left unclaimed, or once the user picked it on the current head. An accepted
//! key is never remembered again: an edit that types the original value back is
//! refused like any other, but it leaves nothing behind on the original history.

use std::collections::{BTreeSet, HashSet};

use sha2::{Digest, Sha256};

use onecad_core::document::record::{KnownOperation, Operation, OperationRecord};
use onecad_core::document::refs::ElementRef;
use onecad_core::document::repair::{RepairItem, RepairReason};
use onecad_core::document::Document;
use onecad_core::edit::{EditCommand, InputRef};
use onecad_core::history::{StepState, Timeline};
use onecad_core::ids::RecordId;
use onecad_core::regen::{record_content_hash, ModelSnapshot};

use super::anchor_staleness::RebindContext;
use super::{element_ref_input, parse_input_ref_id, DocumentRuntime};

type Digest32 = [u8; 32];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    record: RecordId,
    /// The unsuppressed records below the operation.
    below: Digest32,
    evidence: Digest32,
}

#[derive(Debug, Clone, Default)]
pub(super) struct RefusedInputs {
    refused: HashSet<Key>,
    accepted: HashSet<Key>,
}

/// One input a command decides explicitly.
#[derive(Debug, Clone)]
pub(super) struct Repick {
    record: RecordId,
    /// `None` when the new input is not an element reference.
    evidence: Option<Digest32>,
}

/// One operation's keys under the timeline they were computed on.
struct StepKeys<'a> {
    record: &'a OperationRecord,
    /// The key of each typed element reference, by its `inputs[]` slot.
    slots: Vec<(usize, Key)>,
    /// Stands for an input that stores no reference of its own.
    whole: Key,
}

impl StepKeys<'_> {
    fn all(&self) -> impl Iterator<Item = &Key> {
        self.slots.iter().map(|(_, key)| key).chain([&self.whole])
    }

    fn of_item(&self, item: &RepairItem) -> &Key {
        parse_input_ref_id(&item.ref_id)
            .filter(|(record, _)| *record == self.record.record_id)
            .and_then(|(_, input)| self.slots.iter().find(|(slot, _)| *slot == input))
            .map_or(&self.whole, |(_, key)| key)
    }

    /// The inputs an unseen edit may have outdated. A pattern resolves references
    /// its source operations store.
    fn anchored(&self) -> impl Iterator<Item = &Key> {
        let pattern = matches!(
            self.record.op,
            Operation::Known(KnownOperation::FeaturePattern(_))
        );
        let slots = self.slots.iter().map(|(_, key)| key);
        slots.chain(pattern.then_some(&self.whole))
    }
}

fn step_keys(timeline: &Timeline) -> Vec<StepKeys<'_>> {
    let mut below = Sha256::new();
    timeline
        .records()
        .iter()
        .map(|record| {
            let content = record_content_hash(record);
            let key = |evidence| Key {
                record: record.record_id,
                below: below.clone().finalize().into(),
                evidence,
            };
            let keys = StepKeys {
                record,
                slots: input_refs(&record.op)
                    .map(|(slot, reference)| (slot, key(ref_evidence(reference))))
                    .collect(),
                whole: key(digest(b"operation", content.as_str().as_bytes())),
            };
            if !record.suppressed {
                below.update(content.as_str().as_bytes());
            }
            keys
        })
        .collect()
}

fn digest(domain: &[u8], bytes: &[u8]) -> Digest32 {
    Sha256::new()
        .chain_update(domain)
        .chain_update([0])
        .chain_update(bytes)
        .finalize()
        .into()
}

/// Identity and anchor only: an edit of another parameter may fill in a missing
/// descriptor, which is no new decision.
fn ref_evidence(reference: &ElementRef) -> Digest32 {
    let stored = serde_json::to_vec(&(&reference.primary, &reference.anchor));
    digest(b"reference", &stored.unwrap_or_default())
}

/// The typed element references of `op` by `inputs[]` slot.
fn input_refs(op: &Operation) -> impl Iterator<Item = (usize, &ElementRef)> {
    let slots = match op {
        Operation::Known(KnownOperation::Fillet(p)) => p.edges.len(),
        Operation::Known(KnownOperation::Chamfer(p)) => {
            p.edge_ids.len().max(p.edges.len()) + p.reference_face_refs.len()
        }
        Operation::Known(KnownOperation::Shell(p)) => p.faces.len(),
        Operation::Known(KnownOperation::OffsetFace(p)) => p.faces.len() + 1,
        Operation::Known(_) => 2,
        Operation::Opaque(_) => 0,
    };
    let reference = move |slot| match op {
        Operation::Known(KnownOperation::Sketch(p)) if slot == 0 => p.host_face.as_ref(),
        Operation::Known(KnownOperation::Gear(p)) if slot == 0 => p.placement.face.as_ref(),
        _ => element_ref_input(op, slot),
    };
    (0..slots).filter_map(move |slot| Some((slot, reference(slot)?)))
}

/// The save-time marks of a document's records, by timeline step.
pub(super) struct SavedMarks(Vec<Option<Vec<usize>>>);

impl SavedMarks {
    /// Takes the marks off the records: an open document keeps them in memory.
    pub(super) fn take(document: &mut Document) -> Self {
        let timeline = &mut document.timeline;
        let steps = 0..timeline.len();
        Self(
            steps
                .map(|step| timeline.replace_refused_inputs(step, None))
                .collect(),
        )
    }
}

impl RefusedInputs {
    /// The refusals a file carried, keyed on the EFFECTIVE timeline it opened with.
    pub(super) fn from_marks(marks: SavedMarks, effective: &Timeline) -> Self {
        let mut refused = Self::default();
        if marks.0.iter().all(Option::is_none) {
            return refused;
        }
        for (keys, marks) in step_keys(effective).iter().zip(marks.0) {
            let Some(marks) = marks else { continue };
            let typed = |input: &usize| keys.slots.iter().any(|(slot, _)| slot == input);
            if marks.is_empty() || !marks.iter().all(typed) {
                refused.refused.extend(keys.all().cloned());
                continue;
            }
            let marked = keys.slots.iter().filter(|(slot, _)| marks.contains(slot));
            refused.refused.extend(marked.map(|(_, key)| key.clone()));
        }
        refused
    }

    /// The refusals `document` must carry for a reopen to honour them, whether or
    /// not the operation is shown now.
    fn stamp(&self, effective: &Timeline, document: &mut Document) {
        if self.refused.is_empty() {
            return;
        }
        for (step, keys) in step_keys(effective).iter().enumerate() {
            let marked = keys.slots.iter().filter(|(_, key)| self.holds(key));
            let mut inputs: Vec<usize> = marked.map(|(slot, _)| *slot).collect();
            let whole = self.holds(&keys.whole);
            if whole {
                inputs.clear();
            }
            let mark = (whole || !inputs.is_empty()).then_some(inputs);
            document.timeline.replace_refused_inputs(step, mark);
        }
    }

    fn holds(&self, key: &Key) -> bool {
        self.refused.contains(key)
    }

    fn remember(&mut self, key: &Key) {
        if !self.accepted.contains(key) {
            self.refused.insert(key.clone());
        }
    }

    fn accept(&mut self, key: &Key) {
        self.refused.remove(key);
        self.accepted.insert(key.clone());
    }

    /// Remembers the inputs of every hidden step an edit at `floor` lies below.
    fn owe_hidden(&mut self, timeline: &Timeline, floor: usize) {
        let hidden = |(step, record): (usize, &OperationRecord)| {
            step > floor && (step >= timeline.cursor() || record.suppressed)
        };
        if !timeline.records().iter().enumerate().any(hidden) {
            return;
        }
        for (step, keys) in step_keys(timeline).iter().enumerate() {
            if hidden((step, keys.record)) {
                keys.anchored().for_each(|key| self.remember(key));
            }
        }
    }

    /// The `editedFrom` that resolves the first remembered input a plan over
    /// `timeline` would reach under the veto. `excluded` names the records it skips.
    pub(super) fn claim(
        &self,
        timeline: &Timeline,
        target: usize,
        excluded: &BTreeSet<RecordId>,
    ) -> Option<usize> {
        if self.refused.is_empty() {
            return None;
        }
        let end = timeline.cursor().min(target.saturating_add(1));
        step_keys(timeline)[..end].iter().skip(1).position(|keys| {
            !keys.record.suppressed
                && !excluded.contains(&keys.record.record_id)
                && keys.all().any(|key| self.holds(key))
        })
    }

    /// A re-picked input is current evidence even when it reads exactly like the
    /// refused one, for example a twin picked at the very point of the old anchor.
    /// `outstanding` is the floor of an edit no publish had covered at the pick:
    /// above it the pick was made on geometry that edit is about to replace.
    pub(super) fn accept_repicked(
        &mut self,
        timeline: &Timeline,
        repicks: &[Repick],
        outstanding: Option<usize>,
    ) {
        if repicks.is_empty() {
            return;
        }
        for (step, keys) in step_keys(timeline).iter().enumerate() {
            for repick in repicks {
                if repick.record != keys.record.record_id {
                    continue;
                }
                let picked = |(_, key): &&(usize, Key)| Some(key.evidence) == repick.evidence;
                let key = keys.slots.iter().find(picked);
                let key = key.map_or(&keys.whole, |(_, key)| key);
                self.refused.remove(key);
                if outstanding.is_none_or(|floor| floor >= step) {
                    self.accepted.insert(key.clone());
                }
            }
        }
    }
}

#[cfg(test)]
impl RefusedInputs {
    /// Refusals of the operations at `steps` of `timeline`, each as a whole.
    pub(super) fn refusing(timeline: &Timeline, steps: &[usize]) -> Self {
        let keys = step_keys(timeline);
        Self {
            refused: steps.iter().map(|&step| keys[step].whole.clone()).collect(),
            accepted: HashSet::new(),
        }
    }
}

/// The lower of two `editedFrom` floors.
pub(super) fn lower_claim(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    a.into_iter().chain(b).min()
}

impl DocumentRuntime {
    /// The refusals this runtime's plans honour: none in a component working
    /// runtime, which replays symmetric definitions context-free.
    pub(super) fn refusals_in_force(&self) -> RefusedInputs {
        let refused = match self.rebind_context {
            RebindContext::PerEntry => self.refused_inputs.refused.clone(),
            RebindContext::ContextFree => HashSet::new(),
        };
        RefusedInputs {
            refused,
            accepted: HashSet::new(),
        }
    }

    /// Edit hook, after the records changed: what the edit's publish will not
    /// resolve is owed the veto when it returns, also from a file saved meanwhile.
    pub(super) fn owe_hidden_inputs(&mut self, floor: Option<usize>) {
        if let (Some(floor), RebindContext::PerEntry) = (floor, self.rebind_context) {
            self.refused_inputs.owe_hidden(&self.regen.timeline, floor);
        }
    }

    /// Fenced-publish hook, after the derived writebacks. `edited_from` is the claim
    /// of the request; remembered inputs were resolved under a lower one.
    pub(super) fn settle_refused_inputs(
        &mut self,
        snap: &ModelSnapshot,
        edited_from: Option<usize>,
    ) {
        if self.rebind_context == RebindContext::ContextFree {
            return;
        }
        let outstanding = self.unaccepted_edit.map(|edit| edit.floor);
        let steps = step_keys(&self.regen.timeline);
        for (step, state) in &snap.step_states {
            let Some(keys) = steps.get(*step).filter(|keys| !keys.record.suppressed) else {
                continue;
            };
            let claimed = edited_from.is_some_and(|floor| floor < *step);
            let settled = claimed || outstanding.is_none_or(|floor| floor >= *step);
            let items = self.regen.repair.items_for_step(*step);
            let items: Vec<_> = items.into_iter().filter(|item| !item.seeded).collect();
            let halted = *state == StepState::NeedsRepair;
            // Only the ladder lists candidates, and it reports every input of the
            // step it could not bind: the others were bound.
            let bound = *state == StepState::Valid
                || (halted && items.iter().any(|item| !item.candidates.is_empty()));
            let reported: HashSet<&Key> = items.iter().map(|item| keys.of_item(item)).collect();
            if settled && bound {
                for key in keys.all().filter(|key| !reported.contains(key)) {
                    self.refused_inputs.accept(key);
                }
            }
            if claimed && halted {
                for item in &items {
                    if item.reason == RepairReason::Ambiguous {
                        self.refused_inputs.remember(keys.of_item(item));
                    }
                }
            }
        }
        if let Some(floor) = edited_from {
            self.refused_inputs.owe_hidden(&self.regen.timeline, floor);
        }
    }

    /// Writes the refusals onto the records of a document about to be saved.
    pub(super) fn stamp_refused_inputs(&self, document: &mut Document) {
        self.refused_inputs.stamp(&self.regen.timeline, document);
    }
}

/// The inputs `commands` decide explicitly.
pub(super) fn repicked_inputs(commands: &[EditCommand]) -> Vec<Repick> {
    let repick = |command: &EditCommand| match command {
        EditCommand::EditOperationInput {
            record, reference, ..
        } => Some(Repick {
            record: *record,
            evidence: match reference {
                InputRef::Element(reference) => Some(ref_evidence(reference)),
                _ => None,
            },
        }),
        _ => None,
    };
    commands.iter().filter_map(repick).collect()
}
