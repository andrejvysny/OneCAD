//! Retain replay-minted topology identities with the edit that produced them.
use super::*;
use crate::document::{
    component::ComponentDef,
    element_index::{ElementEntry, ElementIndex},
};
use onecad_assembly::occurrence::ComponentDefId;
use sha2::{Digest, Sha256};
#[path = "component_outputs.rs"]
mod outputs;

#[derive(Debug, Clone)]
pub(crate) struct ComponentRedoState {
    id: ComponentDefId,
    inputs: [u8; 32],
    baseline: Option<[u8; 32]>,
    lifecycle: [u8; 32],
    upsert: Vec<(crate::ids::ElementId, ElementEntry)>,
    removed: Vec<crate::ids::ElementId>,
    outputs: Vec<outputs::OutputReplay>,
    copied_marks: Vec<(usize, Vec<usize>)>,
}

#[derive(serde::Serialize)]
struct TimelineView<'a> {
    records: outputs::RecordsView<'a>,
    cursor: usize,
}

#[derive(serde::Serialize)]
struct ComponentView<'a> {
    id: ComponentDefId,
    name: &'a str,
    variables: &'a VariableTable,
    sketches: &'a BTreeMap<SketchId, Sketch>,
    sketch_visibility: &'a BTreeMap<SketchId, bool>,
    datum_planes: &'a BTreeMap<crate::ids::DatumPlaneId, DatumPlane>,
    timeline: TimelineView<'a>,
    named_selections: &'a [crate::document::NamedSelection],
    extra: &'a crate::document::refs::Extra,
    bodies: Option<&'a BodyRegistry>,
    elements: Option<&'a ElementIndex>,
    repair: Option<&'a crate::document::repair::RepairState>,
}
struct HashWriter(Sha256);
impl std::io::Write for HashWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn component_hash(definition: &ComponentDef, derived: bool) -> Result<[u8; 32], DomainError> {
    component_hash_with_outputs(definition, derived, &[])
}
fn component_hash_with_outputs(
    definition: &ComponentDef,
    derived: bool,
    outputs: &[outputs::OutputReplay],
) -> Result<[u8; 32], DomainError> {
    let view = ComponentView {
        id: definition.id,
        name: &definition.name,
        variables: &definition.variables,
        sketches: &definition.sketches,
        sketch_visibility: &definition.sketch_visibility,
        datum_planes: &definition.datum_planes,
        timeline: TimelineView {
            records: outputs::RecordsView {
                records: definition.timeline.records(),
                outputs,
            },
            cursor: definition.timeline.cursor(),
        },
        named_selections: &definition.named_selections,
        extra: &definition.extra,
        bodies: derived.then_some(&definition.bodies),
        elements: derived.then_some(&definition.elements),
        repair: derived.then_some(&definition.repair),
    };
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, &view)
        .map_err(|error| DomainError::Validation(error.to_string()))?;
    Ok(writer.0.finalize().into())
}

fn lifecycle_hash(definition: &ComponentDef) -> Result<[u8; 32], DomainError> {
    let mut writer = HashWriter(Sha256::new());
    serde_json::to_writer(&mut writer, &(&definition.bodies, &definition.repair))
        .map_err(|error| DomainError::Validation(error.to_string()))?;
    Ok(writer.0.finalize().into())
}

fn prior_definitions<'a>(
    inverse: &'a Inverse,
    out: &mut BTreeMap<ComponentDefId, Option<&'a ComponentDef>>,
) {
    match inverse {
        Inverse::RestoreAssembly {
            definition: Some((id, definition)),
            ..
        } => {
            out.entry(*id).or_insert(definition.as_deref());
        }
        Inverse::Composite(items) => {
            for item in items {
                prior_definitions(item, out);
            }
        }
        _ => {}
    }
}

impl DocumentSession {
    /// Finds an authored history baseline without cloning component geometry or metadata.
    /// The predicate must verify all evidence needed by its continuation policy.
    pub fn find_prior_component_definition(
        &self,
        id: ComponentDefId,
        mut accepts: impl FnMut(&ComponentDef) -> bool,
    ) -> Option<&ComponentDef> {
        if self.transaction_open() {
            return None;
        }
        for txn in self.undo.undo_transactions() {
            let mut prior = BTreeMap::new();
            for edit in &txn.edits {
                prior_definitions(&edit.inverse, &mut prior);
            }
            if let Some(Some(definition)) = prior.get(&id) {
                if accepts(definition) {
                    return Some(definition);
                }
            }
        }
        None
    }

    pub(super) fn capture_component_identities(
        &self,
        txn: &Txn,
    ) -> Result<Vec<ComponentRedoState>, DomainError> {
        let mut prior = BTreeMap::new();
        for edit in &txn.edits {
            prior_definitions(&edit.inverse, &mut prior);
        }
        let mut states = Vec::new();
        for (id, before) in prior {
            let Some(after) = self.document.definitions.get(&id) else {
                continue;
            };
            let empty = ElementIndex::new();
            let old = before.map_or(&empty, |definition| &definition.elements);
            let upsert: Vec<_> = after
                .elements
                .iter()
                .filter(|(id, entry)| old.get(id) != Some(*entry))
                .map(|(id, entry)| (id.clone(), entry.clone()))
                .collect();
            let removed: Vec<_> = old
                .iter()
                .filter(|(id, _)| !after.elements.contains(id))
                .map(|(id, _)| id.clone())
                .collect();
            let outputs = outputs::capture(before, after, txn);
            // A root copy snapshots the runtime's input acceptance state. Redo
            // has only the authored root timeline, which has no save-time marks.
            let mut copied_marks = Vec::new();
            if before.is_none() {
                for (step, record) in after.timeline.records().iter().enumerate() {
                    if let Some(mark) = &record.refused_inputs {
                        copied_marks.push((step, mark.clone()));
                    }
                }
            }
            if !upsert.is_empty()
                || !removed.is_empty()
                || !outputs.is_empty()
                || !copied_marks.is_empty()
            {
                states.push(ComponentRedoState {
                    id,
                    inputs: component_hash_with_outputs(after, false, &outputs)?,
                    baseline: before
                        .map(|definition| component_hash(definition, true))
                        .transpose()?,
                    lifecycle: lifecycle_hash(after)?,
                    upsert,
                    removed,
                    outputs,
                    copied_marks,
                });
            }
        }
        Ok(states)
    }

    pub(super) fn check_undone_component_identities(
        &self,
        states: &[ComponentRedoState],
    ) -> Result<(), DomainError> {
        for state in states {
            let current = self
                .document
                .definitions
                .get(&state.id)
                .map(|definition| component_hash(definition, true))
                .transpose()?;
            if current != state.baseline {
                return Err(DomainError::Validation(
                    "redo component state changed while undone".into(),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn restore_component_identities(
        &mut self,
        states: &[ComponentRedoState],
    ) -> Result<(), DomainError> {
        for state in states {
            let definition = self
                .document
                .definitions
                .get_mut(&state.id)
                .ok_or_else(|| DomainError::Validation("redo component is missing".into()))?;
            // Reinstate only missing marks before checking the complete input
            // hash. The enclosing redo rolls back the candidate on any mismatch.
            for (step, mark) in &state.copied_marks {
                if definition
                    .timeline
                    .records()
                    .get(*step)
                    .is_some_and(|r| r.refused_inputs.is_none())
                {
                    definition
                        .timeline
                        .replace_refused_inputs(*step, Some(mark.clone()));
                }
            }
            if component_hash(definition, false)? != state.inputs {
                return Err(DomainError::Validation(
                    "redo component inputs changed before identity restoration".into(),
                ));
            }
            outputs::validate(definition, &state.outputs)?;
            // A copied definition may inherit newer replay identities from its source.
            // Never combine those with evidence captured before the copy was undone.
            if state.baseline.is_none()
                && (lifecycle_hash(definition)? != state.lifecycle
                    || definition.elements.iter().any(|(id, entry)| {
                        state
                            .upsert
                            .binary_search_by(|(saved_id, _)| saved_id.cmp(id))
                            .map_or(true, |index| state.upsert[index].1 != *entry)
                    }))
            {
                return Err(DomainError::Validation(
                    "redo copied component identities changed while undone".into(),
                ));
            }
        }
        // Only verified derived evidence/output writeback is restored; authored fields remain current.
        for state in states {
            let definition = self
                .document
                .definitions
                .get_mut(&state.id)
                .expect("preflighted component");
            outputs::restore(definition, &state.outputs);
            for id in &state.removed {
                definition.elements.remove(id);
            }
            for (id, entry) in &state.upsert {
                definition.elements.insert(id.clone(), entry.clone());
            }
        }
        self.rebuild_graph();
        Ok(())
    }
}

#[cfg(test)]
#[path = "component_history_tests.rs"]
mod tests;
