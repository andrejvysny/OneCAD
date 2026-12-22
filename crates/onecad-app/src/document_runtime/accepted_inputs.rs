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
//! * or it was authored on a published head that shows the geometry of that history
//!   ([`Head::shows`]);
//! * or the file it was opened or inserted from does not mark it.
//!
//! The key is the operation, the history BELOW it and the reference itself, so
//! undoing an edit returns to an accepted key, while another parameter of the
//! operation or the decision for another input changes nothing. What a build derives
//! for a mated component stays out of it ([`StepContent`]).
//!
//! An edit outdates only operations whose history it changed: its own claim leaves out
//! those that are accepted and still stand on the records they were last published on.

use std::collections::{BTreeSet, HashMap, HashSet};

use sha2::{Digest, Sha256};

use onecad_core::document::record::{
    ComponentMate, FrozenPlacement, KnownOperation, MateSidedness, Operation, OperationRecord,
};
use onecad_core::document::refs::ElementRef;
use onecad_core::document::repair::RepairItem;
use onecad_core::document::variables::Scalar;
use onecad_core::document::Document;
use onecad_core::edit::{EditCommand, InputRef};
use onecad_core::history::{StepState, Timeline};
use onecad_core::ids::{BodyId, RecordId};
use onecad_core::math::Vec3;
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
    /// The history below each operation at the last publish here, or in the project file
    /// it was inserted from.
    published: HashMap<RecordId, Digest32>,
    head: Head,
    content: StepContent,
}

/// The content digest of a record as the user authored it. The seat a publish writes
/// back on a mated component follows from the records below, and an undo does not
/// restore it. The target axis the first build freezes is lost again by a redo.
#[derive(Debug, Clone, Default)]
struct StepContent {
    /// The mate evidence this session's builds froze.
    adopted: HashMap<RecordId, MateEvidence>,
}

type MateEvidence = (Option<Vec3>, Option<MateSidedness>);

fn mate_evidence(mate: &ComponentMate) -> MateEvidence {
    (mate.target_axis, mate.target_sidedness)
}

fn mate_of(record: &OperationRecord) -> Option<&ComponentMate> {
    match &record.op {
        Operation::Known(KnownOperation::PlaceComponent(p)) => p.mate.as_ref(),
        _ => None,
    }
}

impl StepContent {
    fn digest(&self, record: &OperationRecord) -> Digest32 {
        let mut authored = None;
        if mate_of(record).is_some() {
            let mut record = record.clone();
            self.strip_derived(&mut record);
            authored = Some(record);
        }
        let hash = record_content_hash(authored.as_ref().unwrap_or(record));
        digest(b"operation", hash.as_str().as_bytes())
    }

    fn strip_derived(&self, record: &mut OperationRecord) {
        let adopted = self.adopted.get(&record.record_id);
        let Operation::Known(KnownOperation::PlaceComponent(params)) = &mut record.op else {
            return;
        };
        let Some(mate) = params.mate.as_mut() else {
            return;
        };
        if adopted == Some(&mate_evidence(mate)) {
            (mate.target_axis, mate.target_sidedness) = (None, None);
        }
        params.placement = FrozenPlacement {
            translate: [0.0; 3].map(Scalar::new),
            rotate: Default::default(),
        };
    }
}

/// The records the published head was built from.
#[derive(Debug, Clone, Default)]
struct Head {
    built: Vec<Built>,
    /// Shown to nobody: halted, excluded by an isolation pass, or rolled back.
    unbuilt: HashSet<RecordId>,
}

#[derive(Debug, Clone)]
struct Built {
    record: RecordId,
    content: Digest32,
    moved: Vec<BodyId>,
}

/// The bodies whose existing faces `op` takes to another place. Every other
/// operation leaves the faces it does not consume where they are.
fn moved_bodies(op: &Operation) -> &[BodyId] {
    match op {
        Operation::Known(KnownOperation::TransformBody(p)) if !p.copy => &p.targets,
        Operation::Known(KnownOperation::OffsetFace(p)) => std::slice::from_ref(&p.target_body),
        _ => &[],
    }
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

/// The shown steps of one timeline above step 0, and what is known of each. Empty for a runtime that keeps no accepted inputs.
#[derive(Debug, Clone, Default)]
pub(super) struct ShownSteps(Vec<ShownStep>);

#[derive(Debug, Clone)]
struct ShownStep {
    step: usize,
    record: RecordId,
    /// All its inputs.
    accepted: bool,
    /// The history below it is the one last published.
    unchanged: bool,
}

impl ShownSteps {
    /// The `editedFrom` that resolves every step up to `target` with an input not
    /// accepted under the veto, and every step above `edit` that edit outdated.
    /// `excluded` names the records the plan skips.
    ///
    /// `edit` is the floor of the edits the plan carries. A plan that reaches no step
    /// above it claims it as it is.
    pub(super) fn claim(
        &self,
        edit: Option<usize>,
        target: usize,
        excluded: &BTreeSet<RecordId>,
    ) -> Option<usize> {
        let reached = |s: &&ShownStep| s.step <= target && !excluded.contains(&s.record);
        let mut steps = self.0.iter().filter(reached);
        let above = |s: &ShownStep| edit.is_some_and(|floor| s.step > floor);
        let bare = edit.filter(|_| !steps.clone().any(above));
        let outdated = steps.find(|s| !s.accepted || (above(s) && !s.unchanged));
        bare.into_iter().chain(outdated.map(|s| s.step - 1)).min()
    }
}

/// One operation's keys under the timeline they were computed on.
struct StepKeys<'a> {
    record: &'a OperationRecord,
    below: Digest32,
    content: Digest32,
    /// Each typed element reference by its `inputs[]` slot, or one entry without a
    /// slot for an operation that stores none (a pattern resolves the references of
    /// its sources).
    inputs: Vec<(Option<usize>, Key)>,
}

fn step_keys<'a>(records: &'a [OperationRecord], content: &StepContent) -> Vec<StepKeys<'a>> {
    let mut below = Sha256::new();
    records
        .iter()
        .map(|record| {
            let content = content.digest(record);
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
                below: below_here,
                content,
                inputs,
            }
        })
        .collect()
}

fn histories<'a>(steps: &'a [StepKeys<'_>]) -> impl Iterator<Item = (RecordId, Digest32)> + 'a {
    steps.iter().map(|keys| (keys.record.record_id, keys.below))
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
    /// The bodies the input at `slot` may resolve on, `None` when it names none. An
    /// operation without references depends on the bodies it operates on.
    fn input_bodies(&self, slot: Option<usize>) -> Option<Vec<BodyId>> {
        let op = &self.record.op;
        let Some(slot) = slot else {
            // It resolves the references of its sources.
            let pattern = matches!(op, Operation::Known(KnownOperation::FeaturePattern(_)));
            return (!pattern).then(|| op.derive_inputs().bodies);
        };
        let (_, reference) = input_refs(op).find(|(own, _)| *own == slot)?;
        Some(vec![reference.primary.as_ref()?.body])
    }

    /// The inputs a file with `mark` on this operation vouches for. A mark that names
    /// no input of the step covers it all.
    fn unmarked(&self, mark: Option<&Vec<usize>>) -> Vec<&Key> {
        let named = |mark: &usize| self.inputs.iter().any(|(slot, _)| *slot == Some(*mark));
        if mark.is_some_and(|m| m.is_empty() || !m.iter().all(named)) {
            return Vec::new();
        }
        let marked =
            |slot: &Option<usize>| slot.is_some_and(|s| mark.is_some_and(|m| m.contains(&s)));
        let inputs = self.inputs.iter().filter(|(slot, _)| !marked(slot));
        inputs.map(|(_, key)| key).collect()
    }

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

/// The inputs an inserted project vouches for, taken off its records before they
/// join the timeline.
pub(super) struct ImportedInputs {
    records: Vec<OperationRecord>,
    marks: Vec<Option<Vec<usize>>>,
}

impl ImportedInputs {
    pub(super) fn take(imported: &mut [OperationRecord]) -> Self {
        let marks = imported.iter_mut().map(|r| r.refused_inputs.take());
        let marks = marks.collect();
        let mut records = imported.to_vec();
        let applied = records.len();
        // Errors stay with the timeline the records join.
        onecad_core::regen::lower_feature_patterns(&mut records, applied);
        Self { records, marks }
    }
}

impl Head {
    fn of(steps: &[StepKeys<'_>], built: impl Fn(usize) -> bool) -> Self {
        let mut head = Self::default();
        let shown = steps.iter().enumerate();
        for (step, keys) in shown.filter(|(_, keys)| !keys.record.suppressed) {
            if built(step) {
                head.built.push(Built {
                    record: keys.record.record_id,
                    content: keys.content,
                    moved: moved_bodies(&keys.record.op).to_vec(),
                });
            } else {
                head.unbuilt.insert(keys.record.record_id);
            }
        }
        head
    }

    /// Whether this head shows what `bodies` (all, when `None`) look like in the
    /// history below `step`, so that a pick made on it is one for that history. The
    /// two may differ by operations that leave those bodies where they are:
    ///
    /// * records below the step the head lacks, as long as nothing built stands on
    ///   them;
    /// * records of the step and above it that the head has.
    ///
    /// A built record that changed or is gone shaped the head in ways the timeline no
    /// longer tells. A head nothing was built on yet contradicts nothing.
    fn shows(&self, steps: &[StepKeys<'_>], step: usize, bodies: Option<&[BodyId]>) -> bool {
        if self.built.is_empty() && self.unbuilt.is_empty() {
            return true;
        }
        let moves = |moved: &[BodyId]| match bodies {
            Some(bodies) => moved.iter().any(|body| bodies.contains(body)),
            None => !moved.is_empty(),
        };
        let (below, above) = steps.split_at(step);
        let mut built = self.built.iter().peekable();
        let mut inserted = false;
        for keys in below.iter().filter(|keys| !keys.record.suppressed) {
            let id = keys.record.record_id;
            if let Some(same) = built.next_if(|built| built.record == id) {
                if inserted || same.content != keys.content {
                    return false;
                }
                continue;
            }
            if moves(moved_bodies(&keys.record.op)) {
                return false;
            }
            inserted |= !self.unbuilt.contains(&id);
        }
        let mut above = above.iter().filter(|keys| !keys.record.suppressed);
        built.all(|built| {
            let stands = above.any(|keys| keys.record.record_id == built.record);
            stands && !moves(&built.moved)
        })
    }
}

impl AcceptedInputs {
    /// What a file vouches for: every input it does not mark, keyed on the EFFECTIVE
    /// timeline it opened with.
    pub(super) fn from_marks(marks: SavedMarks, effective: &Timeline) -> Self {
        let content = StepContent::default();
        let steps = step_keys(effective.records(), &content);
        let vouched = steps.iter().zip(&marks.0);
        let vouched = vouched.flat_map(|(keys, mark)| keys.unmarked(mark.as_ref()));
        Self {
            accepted: vouched.cloned().collect(),
            // Nothing was published here yet, so the first edit claims all it reaches.
            published: HashMap::new(),
            head: Head::of(&steps, |step| step < effective.cursor()),
            content,
        }
    }

    fn step_keys<'a>(&self, timeline: &'a Timeline) -> Vec<StepKeys<'a>> {
        step_keys(timeline.records(), &self.content)
    }

    /// The same for a project inserted into `timeline`. Up to the first record that
    /// reads differently here (it uses a variable this document defines otherwise)
    /// the inserted steps rebuild what the file was published with.
    fn accept_imported(&mut self, imported: &ImportedInputs, timeline: &Timeline) {
        let source = step_keys(&imported.records, &self.content);
        let steps = self.step_keys(timeline);
        let mut vouched = Vec::new();
        for (source, mark) in source.iter().zip(&imported.marks) {
            let id = source.record.record_id;
            let Some(keys) = steps.iter().find(|keys| keys.record.record_id == id) else {
                break;
            };
            vouched.extend(keys.unmarked(mark.as_ref()).into_iter().cloned());
            self.published.insert(id, keys.below);
            if !source.record.suppressed && source.content != keys.content {
                break;
            }
        }
        self.accepted.extend(vouched);
    }

    /// Marks every input a reopen must not trust, shown or hidden.
    fn stamp(&self, effective: &Timeline, document: &mut Document) {
        for (step, keys) in self.step_keys(effective).iter().enumerate() {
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
    fn shown_steps(&self, timeline: &Timeline, authored: &[Key]) -> ShownSteps {
        let steps = self.step_keys(timeline);
        // Nothing lies below step 0, so no edit can have outdated it.
        let shown = steps.iter().enumerate().take(timeline.cursor()).skip(1);
        let shown = shown.filter(|(_, keys)| !keys.record.suppressed);
        let trusted = |(_, key): &(_, Key)| self.accepts(key) || authored.contains(key);
        let shown = shown.map(|(step, keys)| ShownStep {
            step,
            record: keys.record.record_id,
            accepted: keys.inputs.iter().all(trusted),
            unchanged: self.published.get(&keys.record.record_id) == Some(&keys.below),
        });
        ShownSteps(shown.collect())
    }

    /// The inputs of `timeline` a command authored on the published head: evidence
    /// that was not stored `before`, and each re-picked input even when it reads
    /// exactly like the old one (a twin picked at the very point of its anchor).
    fn authored(&self, before: &Evidence, timeline: &Timeline, repicks: &[Repick]) -> Vec<Key> {
        let steps = self.step_keys(timeline);
        let authored = |slot: &Option<usize>, key: &Key| {
            !before.contains(&(key.record, key.evidence))
                || repicks.iter().any(|repick| {
                    let decided = repick
                        .evidence
                        .map_or(slot.is_none(), |e| e == key.evidence);
                    repick.record == key.record && decided
                })
        };
        let mut keys = Vec::new();
        for (step, own) in steps.iter().enumerate() {
            let inputs = own.inputs.iter().filter(|(slot, key)| authored(slot, key));
            for (slot, key) in inputs {
                let bodies = own.input_bodies(*slot);
                if self.head.shows(&steps, step, bodies.as_deref()) {
                    keys.push(key.clone());
                }
            }
        }
        keys
    }
}

#[cfg(test)]
impl AcceptedInputs {
    /// Everything on `timeline` accepted, except the operations at `steps`.
    pub(super) fn all_but(timeline: &Timeline, steps: &[usize]) -> Self {
        let content = StepContent::default();
        let keys = step_keys(timeline.records(), &content);
        let trusted = keys.iter().enumerate();
        let trusted = trusted.filter(|(step, _)| !steps.contains(step));
        let inputs = trusted.flat_map(|(_, keys)| &keys.inputs);
        Self {
            accepted: inputs.map(|(_, key)| key.clone()).collect(),
            published: HashMap::new(),
            head: Head::default(),
            content,
        }
    }
}

/// A component working runtime replays symmetric definitions context-free: it keeps
/// no accepted inputs and claims for none.
impl DocumentRuntime {
    fn trusts_every_input(&self) -> bool {
        self.rebind_context == RebindContext::ContextFree
    }

    pub(super) fn shown_steps(&self) -> ShownSteps {
        self.shown_steps_of(&self.regen.timeline, &[])
    }

    /// The same for a candidate timeline that differs from the live one by a command
    /// that re-picks `repicks`.
    pub(super) fn shown_steps_after(&self, candidate: &Timeline, repicks: &[Repick]) -> ShownSteps {
        let before = self.stored_evidence();
        let authored = self.accepted_inputs.authored(&before, candidate, repicks);
        self.shown_steps_of(candidate, &authored)
    }

    fn shown_steps_of(&self, timeline: &Timeline, authored: &[Key]) -> ShownSteps {
        if self.trusts_every_input() {
            return ShownSteps::default();
        }
        self.accepted_inputs.shown_steps(timeline, authored)
    }

    /// Taken before a command, for [`accept_authored`](Self::accept_authored).
    pub(super) fn stored_evidence(&self) -> Evidence {
        if self.trusts_every_input() {
            return Evidence::new();
        }
        let steps = self.accepted_inputs.step_keys(&self.regen.timeline);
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

    /// Edit hook for an inserted project: its file, not the head, vouches for its inputs.
    pub(super) fn accept_imported(&mut self, imported: &ImportedInputs) {
        if !self.trusts_every_input() {
            let timeline = &self.regen.timeline;
            self.accepted_inputs.accept_imported(imported, timeline);
        }
    }

    /// Notes the mate evidence a publish froze on `records`, before
    /// [`settle_accepted_inputs`](Self::settle_accepted_inputs).
    pub(super) fn note_adopted_mates(&mut self, records: &[RecordId]) {
        for id in records {
            let record = self.regen.timeline.record_by_id(*id);
            if let Some(mate) = record.and_then(mate_of) {
                let evidence = mate_evidence(mate);
                self.accepted_inputs.content.adopted.insert(*id, evidence);
            }
        }
    }

    /// Fenced-publish hook, after the derived writebacks. The plan claimed from below
    /// every input that was not accepted, so what it bound was bound under the veto.
    pub(super) fn settle_accepted_inputs(&mut self, snap: &ModelSnapshot) {
        if self.trusts_every_input() {
            return;
        }
        let steps = self.accepted_inputs.step_keys(&self.regen.timeline);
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
        self.accepted_inputs.published = histories(&steps).collect();
        // A plan on a checkpoint base reports only the steps above it.
        let base = snap.step_states.iter().map(|(step, _)| *step).min();
        let below = |step| base.is_some_and(|first| step < first) || snap.step_index >= Some(step);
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
