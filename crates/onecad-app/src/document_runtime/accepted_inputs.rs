//! Which operation inputs are known to bind on the evidence they store (SCHEMA §7.2).
//!
//! `editedFrom` describes one plan. A later undo, restart, reopen or roll-forward
//! names no edit of its own, and an anchor that a congruent twin now occupies would
//! bind the input to that twin. So trust is what has to be earned: an input is
//! accepted for ONE history, and every plan claims from below the lowest shown
//! operation that has an input not accepted. No sequence of edits needs a rule of
//! its own, because a history nobody accepted is simply not in the set.
//!
//! An input is accepted for the history below it when
//!
//! * its operation was built on exactly that history;
//! * or it was authored on a published head that agrees with that history;
//! * or the file it was opened from does not mark it.
//!
//! The key is the operation, the history BELOW it and the reference itself, so
//! undoing an edit returns to an accepted key, while another parameter of the
//! operation or the decision for another input changes nothing.

use std::collections::{BTreeSet, HashSet};

use sha2::{Digest, Sha256};

use onecad_core::document::record::{KnownOperation, Operation, OperationRecord};
use onecad_core::document::refs::ElementRef;
use onecad_core::document::repair::RepairItem;
use onecad_core::document::Document;
use onecad_core::edit::{EditCommand, InputRef};
use onecad_core::history::{StepState, Timeline};
use onecad_core::ids::RecordId;
use onecad_core::regen::{record_content_hash, ModelSnapshot};

use super::anchor_staleness::RebindContext;
use super::{element_ref_input, parse_input_ref_id, DocumentRuntime};

type Digest32 = [u8; 32];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Key {
    record: RecordId,
    /// The unsuppressed records below the operation.
    below: Digest32,
    evidence: Digest32,
}

#[derive(Debug, Clone, Default)]
pub(super) struct AcceptedInputs {
    accepted: HashSet<Key>,
    head: Head,
}

/// The records the published head was built from.
#[derive(Debug, Clone, Default)]
struct Head {
    built: Vec<Digest32>,
    /// Shown to nobody: halted, excluded by an isolation pass, or rolled back.
    unbuilt: HashSet<RecordId>,
}

/// One input a command decides explicitly.
#[derive(Debug, Clone)]
pub(super) struct Repick {
    record: RecordId,
    /// `None` when the new input is not an element reference.
    evidence: Option<Digest32>,
}

/// The evidence a timeline stores, to tell what a command authored.
pub(super) type Evidence = HashSet<(RecordId, Digest32)>;

/// The shown steps of one timeline that have an input not accepted.
#[derive(Debug, Clone, Default)]
pub(super) struct UnacceptedSteps(Vec<(usize, RecordId)>);

impl UnacceptedSteps {
    /// The `editedFrom` that resolves every such step up to `target` under the veto.
    /// `excluded` names the records the plan skips.
    pub(super) fn claim(&self, target: usize, excluded: &BTreeSet<RecordId>) -> Option<usize> {
        let mut steps = self.0.iter();
        steps
            .find(|(step, record)| *step <= target && !excluded.contains(record))
            .map(|(step, _)| step - 1)
    }
}

/// One operation's keys under the timeline they were computed on.
struct StepKeys<'a> {
    record: &'a OperationRecord,
    content: Digest32,
    /// Each typed element reference by its `inputs[]` slot, or one entry without a
    /// slot for an operation that stores none (a pattern resolves the references of
    /// its sources).
    inputs: Vec<(Option<usize>, Key)>,
}

fn step_keys(timeline: &Timeline) -> Vec<StepKeys<'_>> {
    let mut below = Sha256::new();
    timeline
        .records()
        .iter()
        .map(|record| {
            let hash = record_content_hash(record);
            let content = digest(b"operation", hash.as_str().as_bytes());
            let below_here: Digest32 = below.clone().finalize().into();
            let key = |evidence| Key {
                record: record.record_id,
                below: below_here,
                evidence,
            };
            let mut inputs: Vec<_> = input_refs(&record.op)
                .map(|(slot, reference)| (Some(slot), key(ref_evidence(reference))))
                .collect();
            if inputs.is_empty() {
                inputs.push((None, key(content)));
            }
            if !record.suppressed {
                below.update(content);
            }
            StepKeys {
                record,
                content,
                inputs,
            }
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

impl StepKeys<'_> {
    /// The inputs a build that reported `items` bound: all it did not report. An item
    /// that names no input of this step proves nothing about any of them.
    fn bound_beside(&self, items: &[&RepairItem]) -> Vec<&Key> {
        let mut reported = HashSet::new();
        for item in items {
            let slot = parse_input_ref_id(&item.ref_id)
                .filter(|(record, _)| *record == self.record.record_id)
                .map(|(_, slot)| Some(slot));
            match slot.filter(|slot| self.inputs.iter().any(|(own, _)| own == slot)) {
                Some(slot) => reported.insert(slot),
                None => return Vec::new(),
            };
        }
        let bound = self.inputs.iter();
        bound
            .filter(|(slot, _)| !reported.contains(slot))
            .map(|(_, key)| key)
            .collect()
    }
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

impl Head {
    fn of(steps: &[StepKeys<'_>], built: impl Fn(usize) -> bool) -> Self {
        let mut head = Self::default();
        let shown = steps.iter().enumerate();
        for (step, keys) in shown.filter(|(_, keys)| !keys.record.suppressed) {
            if built(step) {
                head.built.push(keys.content);
            } else {
                head.unbuilt.insert(keys.record.record_id);
            }
        }
        head
    }

    /// How many leading steps have a history this head agrees with: of the records
    /// below and the records built, one list continues the other. A pick for a step
    /// further up was made on geometry its history does not have.
    fn agrees_up_to(&self, steps: &[StepKeys<'_>]) -> usize {
        let mut built = self.built.iter();
        let differs = |keys: &StepKeys<'_>| {
            !keys.record.suppressed
                && !self.unbuilt.contains(&keys.record.record_id)
                && built.next().is_some_and(|content| *content != keys.content)
        };
        let first = steps.iter().position(differs);
        first.map_or(steps.len(), |step| step + 1)
    }
}

impl AcceptedInputs {
    /// What a file vouches for: every input it does not mark, keyed on the EFFECTIVE
    /// timeline it opened with. A mark that names no input of the step covers it all.
    pub(super) fn from_marks(marks: SavedMarks, effective: &Timeline) -> Self {
        let steps = step_keys(effective);
        let mut accepted = HashSet::new();
        for (keys, marks) in steps.iter().zip(marks.0) {
            let marks: Option<Vec<_>> = marks.map(|m| m.into_iter().map(Some).collect());
            let own = |mark: &Option<usize>| keys.inputs.iter().any(|(slot, _)| slot == mark);
            if marks
                .as_ref()
                .is_some_and(|m| m.is_empty() || !m.iter().all(own))
            {
                continue;
            }
            let marks = marks.unwrap_or_default();
            let unmarked = keys.inputs.iter().filter(|(slot, _)| !marks.contains(slot));
            accepted.extend(unmarked.map(|(_, key)| key.clone()));
        }
        Self {
            accepted,
            head: Head::of(&steps, |step| step < effective.cursor()),
        }
    }

    /// Marks every input a reopen must not trust, shown or hidden.
    fn stamp(&self, effective: &Timeline, document: &mut Document) {
        for (step, keys) in step_keys(effective).iter().enumerate() {
            let unaccepted = keys.inputs.iter().filter(|(_, key)| !self.accepts(key));
            let slots: Vec<Option<usize>> = unaccepted.map(|(slot, _)| *slot).collect();
            // An operation without typed inputs is marked by the empty list.
            let mark = (!slots.is_empty()).then(|| slots.into_iter().flatten().collect());
            document.timeline.replace_refused_inputs(step, mark);
        }
    }

    fn accepts(&self, key: &Key) -> bool {
        self.accepted.contains(key)
    }

    /// `authored` holds keys accepted for `timeline` only.
    fn unaccepted(&self, timeline: &Timeline, authored: &[Key]) -> UnacceptedSteps {
        let steps = step_keys(timeline);
        // Nothing lies below step 0, so no edit can have outdated it.
        let shown = steps.iter().enumerate().take(timeline.cursor()).skip(1);
        let unaccepted = shown.filter(|(_, keys)| {
            let trusted = |(_, key): &(_, Key)| self.accepts(key) || authored.contains(key);
            !keys.record.suppressed && !keys.inputs.iter().all(trusted)
        });
        UnacceptedSteps(
            unaccepted
                .map(|(step, keys)| (step, keys.record.record_id))
                .collect(),
        )
    }

    /// The inputs of `timeline` a command authored on the published head: evidence
    /// that was not stored `before`, and each re-picked input even when it reads
    /// exactly like the old one (a twin picked at the very point of its anchor).
    fn authored(&self, before: &Evidence, timeline: &Timeline, repicks: &[Repick]) -> Vec<Key> {
        let steps = step_keys(timeline);
        let current = &steps[..self.head.agrees_up_to(&steps)];
        let authored = |(slot, key): &&(Option<usize>, Key)| {
            !before.contains(&(key.record, key.evidence))
                || repicks.iter().any(|repick| {
                    let decided = repick
                        .evidence
                        .map_or(slot.is_none(), |e| e == key.evidence);
                    repick.record == key.record && decided
                })
        };
        let inputs = current.iter().flat_map(|keys| &keys.inputs);
        inputs
            .filter(authored)
            .map(|(_, key)| key.clone())
            .collect()
    }
}

#[cfg(test)]
impl AcceptedInputs {
    /// Everything on `timeline` accepted, except the operations at `steps`.
    pub(super) fn all_but(timeline: &Timeline, steps: &[usize]) -> Self {
        let keys = step_keys(timeline);
        let trusted = keys.iter().enumerate();
        let trusted = trusted.filter(|(step, _)| !steps.contains(step));
        let inputs = trusted.flat_map(|(_, keys)| &keys.inputs);
        Self {
            accepted: inputs.map(|(_, key)| key.clone()).collect(),
            head: Head::default(),
        }
    }
}

/// The lower of two `editedFrom` floors.
pub(super) fn lower_claim(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    a.into_iter().chain(b).min()
}

/// A component working runtime replays symmetric definitions context-free: it keeps
/// no accepted inputs and claims for none.
impl DocumentRuntime {
    fn trusts_every_input(&self) -> bool {
        self.rebind_context == RebindContext::ContextFree
    }

    pub(super) fn unaccepted_steps(&self) -> UnacceptedSteps {
        self.unaccepted_steps_of(&self.regen.timeline, &[])
    }

    /// The same for a candidate timeline that differs from the live one by a command
    /// that re-picks `repicks`.
    pub(super) fn unaccepted_steps_after(
        &self,
        candidate: &Timeline,
        repicks: &[Repick],
    ) -> UnacceptedSteps {
        let before = self.stored_evidence();
        let authored = self.accepted_inputs.authored(&before, candidate, repicks);
        self.unaccepted_steps_of(candidate, &authored)
    }

    fn unaccepted_steps_of(&self, timeline: &Timeline, authored: &[Key]) -> UnacceptedSteps {
        if self.trusts_every_input() {
            return UnacceptedSteps::default();
        }
        self.accepted_inputs.unaccepted(timeline, authored)
    }

    /// Taken before a command, for [`accept_authored`](Self::accept_authored).
    pub(super) fn stored_evidence(&self) -> Evidence {
        if self.trusts_every_input() {
            return Evidence::new();
        }
        let steps = step_keys(&self.regen.timeline);
        let keys = steps.iter().flat_map(|keys| &keys.inputs);
        keys.map(|(_, key)| (key.record, key.evidence)).collect()
    }

    /// Edit hook, after the records changed.
    pub(super) fn accept_authored(&mut self, before: &Evidence, repicks: &[Repick]) {
        if self.trusts_every_input() {
            return;
        }
        let inputs = &mut self.accepted_inputs;
        let authored = inputs.authored(before, &self.regen.timeline, repicks);
        inputs.accepted.extend(authored);
    }

    /// Fenced-publish hook, after the derived writebacks. The plan claimed from below
    /// every input that was not accepted, so what it bound was bound under the veto.
    pub(super) fn settle_accepted_inputs(&mut self, snap: &ModelSnapshot) {
        if self.trusts_every_input() {
            return;
        }
        let steps = step_keys(&self.regen.timeline);
        let mut valid = HashSet::new();
        for (step, state) in &snap.step_states {
            let Some(keys) = steps.get(*step).filter(|keys| !keys.record.suppressed) else {
                continue;
            };
            let items = self.regen.repair.items_for_step(*step);
            let items: Vec<_> = items.into_iter().filter(|item| !item.seeded).collect();
            let bound = match state {
                // Also an operation that publishes beside a refused input (a mate):
                // withholding it would refuse every later tie on every replay.
                StepState::Valid => {
                    valid.insert(*step);
                    keys.bound_beside(&[])
                }
                // Only the ladder lists candidates, and it reports every input of
                // the step it could not bind: the others were bound.
                StepState::NeedsRepair if items.iter().any(|i| !i.candidates.is_empty()) => {
                    keys.bound_beside(&items)
                }
                _ => continue,
            };
            let bound = bound.into_iter().cloned();
            self.accepted_inputs.accepted.extend(bound);
        }
        let below = |step| snap.step_index.is_some_and(|last| step <= last);
        self.accepted_inputs.head = Head::of(&steps, |step| below(step) || valid.contains(&step));
    }

    /// Marks the records of a document about to be saved.
    pub(super) fn stamp_refused_inputs(&self, document: &mut Document) {
        if !self.trusts_every_input() {
            self.accepted_inputs.stamp(&self.regen.timeline, document);
        }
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
