//! Per-body evidence that a published body is unchanged (ONECAD-542).
//!
//! A stored world-point anchor may decide a congruent-twin tie only while its
//! body is the one it was captured on. Geometry signatures cannot prove that: the
//! published `BodySnapshot::signature` is one whole-model value, and the worker's
//! counts, bounding box and volume are blind to a symmetric rotation or mirror.
//! This module digests what the body was BUILT FROM instead. Two heads give a
//! body the same [`BodyEvidence`] only when the same record contents, applied to
//! equally proven inputs in the same order, produced and modified it.
//!
//! The digest fails closed. An operation whose inputs the record does not fully
//! name (a frozen node, an intent-only reference, a bare element id, an input body
//! or sketch no executed step produced) absorbs everything that ran before it.
//! Over-inclusion only marks an anchor stale; an omission would let a moved body
//! pass as unchanged.
//!
//! `stepIndex` is deliberately left out: inserting or deleting an unrelated record
//! renumbers a step without changing what it builds.

use std::collections::{BTreeMap, HashMap};

use sha2::{Digest, Sha256};

use crate::document::body::BodyLifecycleEvent;
use crate::document::record::{BooleanMode, KnownOperation, Operation, OperationRecord};
use crate::ids::{BodyId, RecordId, SketchId};

use super::planner::{record_content_hash, HistoryPrefixHash};

/// One step of a head's lineage: the record and what it did to the bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageStep {
    pub record: RecordId,
    /// Its lifecycle events, in order; `None` for a step the head does not
    /// contain (halted or isolated), which still taints unbounded operations.
    pub events: Option<Vec<BodyLifecycleEvent>>,
}

/// An opaque digest of everything one body was built from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyEvidence([u8; 32]);

/// The evidence of every body live after `steps`, computed from the CURRENT
/// content of their `records`. A step whose record is gone contributes nothing,
/// so every body it touched or fed comes out different or missing.
#[must_use]
pub fn body_evidence(
    records: &[OperationRecord],
    steps: &[LineageStep],
) -> BTreeMap<BodyId, BodyEvidence> {
    let by_id: HashMap<RecordId, &OperationRecord> = records
        .iter()
        .filter(|record| !record.suppressed)
        .map(|record| (record.record_id, record))
        .collect();
    let mut fold = Fold::default();
    for step in steps {
        if let Some(record) = by_id.get(&step.record) {
            fold.step(record, step.events.as_deref());
        }
    }
    fold.bodies
}

#[derive(Default)]
struct Fold {
    bodies: BTreeMap<BodyId, BodyEvidence>,
    sketches: HashMap<SketchId, BodyEvidence>,
    /// Everything folded so far: what an operation with unnamed inputs depends on.
    all: Option<BodyEvidence>,
}

impl Fold {
    fn step(&mut self, record: &OperationRecord, events: Option<&[BodyLifecycleEvent]>) {
        let content = record_content_hash(record);
        let Some(events) = events else {
            self.all = Some(digest("skipped", &content, [self.all.as_ref()]));
            return;
        };
        let step = self.step_evidence(record, &content);
        for event in events {
            self.apply(event, &step);
        }
        if let Operation::Known(KnownOperation::Sketch(params)) = &record.op {
            self.sketches.insert(params.sketch, step.clone());
        }
        self.all = Some(digest("all", &content, [self.all.as_ref(), Some(&step)]));
    }

    /// The record's content plus the evidence of every input it names, or of the
    /// whole prefix when it does not name them all.
    fn step_evidence(&self, record: &OperationRecord, content: &HistoryPrefixHash) -> BodyEvidence {
        match self.named_inputs(&record.op) {
            Some(inputs) => digest("named", content, inputs.into_iter().map(Some)),
            None => digest("prefix", content, [self.all.as_ref()]),
        }
    }

    /// The evidence of the operation's inputs in declared order; `None` when any
    /// input is unnamed or was not produced by a folded step.
    fn named_inputs(&self, op: &Operation) -> Option<Vec<&BodyEvidence>> {
        let Operation::Known(known) = op else {
            return None;
        };
        if !names_every_input(known) {
            return None;
        }
        let inputs = op.derive_inputs();
        if !inputs.elements.is_empty() && inputs.bodies.is_empty() {
            return None;
        }
        let mut bodies = inputs.bodies;
        for reference in known.stored_element_refs() {
            bodies.push(reference.primary.as_ref()?.body);
        }
        let bodies = bodies.iter().map(|body| self.bodies.get(body));
        let sketches = inputs.sketches.iter().map(|id| self.sketches.get(id));
        bodies.chain(sketches).collect()
    }

    fn apply(&mut self, event: &BodyLifecycleEvent, step: &BodyEvidence) {
        match event {
            BodyLifecycleEvent::Created { body } | BodyLifecycleEvent::Modified { body } => {
                self.touch(*body, &[*body], step);
            }
            BodyLifecycleEvent::Split { parent, children } => {
                let parents = [*parent];
                let evidence = self.touched(&parents, step);
                self.bodies.remove(parent);
                for child in children {
                    self.bodies.insert(*child, evidence.clone());
                }
            }
            BodyLifecycleEvent::Merged { inputs, winner } => {
                self.touch(*winner, inputs, step);
                for input in inputs.iter().filter(|input| *input != winner) {
                    self.bodies.remove(input);
                }
            }
            BodyLifecycleEvent::Deleted { body } => {
                self.bodies.remove(body);
            }
        }
    }

    fn touch(&mut self, body: BodyId, sources: &[BodyId], step: &BodyEvidence) {
        let evidence = self.touched(sources, step);
        self.bodies.insert(body, evidence);
    }

    fn touched(&self, sources: &[BodyId], step: &BodyEvidence) -> BodyEvidence {
        let mut hasher = Sha256::new();
        hasher.update(b"touch");
        absorb(&mut hasher, Some(step));
        for source in sources {
            absorb(&mut hasher, self.bodies.get(source));
        }
        BodyEvidence(hasher.finalize().into())
    }
}

/// Whether the record itself names every body and sketch the operation reads.
/// Exhaustive on purpose: a new operation must be judged here, not default to yes.
fn names_every_input(op: &KnownOperation) -> bool {
    let has_target = |mode: BooleanMode, target: Option<BodyId>| {
        mode == BooleanMode::NewBody || target.is_some()
    };
    match op {
        KnownOperation::Extrude(p) => {
            p.profile.is_some() && has_target(p.boolean_mode, p.target_body)
        }
        KnownOperation::Revolve(p) => {
            p.profile.is_some() && p.axis.is_some() && has_target(p.boolean_mode, p.target_body)
        }
        // Bare ids beside the typed refs name no body of their own.
        KnownOperation::Fillet(p) => !p.edges.is_empty() && p.edge_ids.len() <= p.edges.len(),
        KnownOperation::Chamfer(p) => !p.edges.is_empty() && p.edge_ids.len() <= p.edges.len(),
        KnownOperation::Shell(p) => p.target_body.is_some(),
        KnownOperation::LinearPattern(p) => p.source_body.is_some(),
        KnownOperation::CircularPattern(p) => p.source_body.is_some(),
        KnownOperation::MirrorBody(p) => p.source_body.is_some(),
        KnownOperation::Loft(p) => !p.profiles.is_empty() && has_target(p.boolean_mode, None),
        KnownOperation::Sweep(p) => {
            p.profile.is_some() && p.path_edge.is_none() && has_target(p.boolean_mode, None)
        }
        // Re-executes other records' tools, which name bodies of their own.
        KnownOperation::FeaturePattern(_) => false,
        KnownOperation::Sketch(_)
        | KnownOperation::Boolean(_)
        | KnownOperation::ImportStep(_)
        | KnownOperation::TransformBody(_)
        | KnownOperation::Hole(_)
        | KnownOperation::Gear(_)
        | KnownOperation::OffsetFace(_)
        | KnownOperation::PlaceComponent(_)
        | KnownOperation::DetachComponent(_) => true,
    }
}

fn digest<'a>(
    domain: &str,
    content: &HistoryPrefixHash,
    parts: impl IntoIterator<Item = Option<&'a BodyEvidence>>,
) -> BodyEvidence {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update([0]);
    hasher.update(content.as_str().as_bytes());
    for part in parts {
        absorb(&mut hasher, part);
    }
    BodyEvidence(hasher.finalize().into())
}

fn absorb(hasher: &mut Sha256, part: Option<&BodyEvidence>) {
    match part {
        Some(evidence) => {
            hasher.update([1]);
            hasher.update(evidence.0);
        }
        None => hasher.update([0]),
    }
}

#[cfg(test)]
mod tests;
