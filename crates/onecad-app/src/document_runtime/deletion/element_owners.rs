//! Ownership of elements a legacy record names only by bare id (ONECAD-325).
//!
//! The persisted element index is the authority for which body an element belongs
//! to; the id text says nothing. An owner that index cannot prove refuses the
//! deletion instead of silently leaving a dependent feature behind.
use super::*;

impl DocumentRuntime {
    /// Whether `record` reads an element of a body this closure deletes or rebuilds.
    pub(super) fn bare_inputs_depend_on(
        &self,
        index: usize,
        record: &OperationRecord,
        closure: &Closure,
    ) -> bool {
        let earlier = &self.session.document().timeline.records()[..index];
        bare_elements(record)
            .into_iter()
            .filter_map(|id| self.indexed_owner(id))
            .any(|owner| {
                closure.bodies.contains(&owner)
                    || self
                        .body_creator(owner)
                        .is_some_and(|creator| closure.records.contains(&creator))
                    // The same edge a typed reference gets from its latest producer.
                    || earlier.iter().any(|producer| {
                        closure.records.contains(&producer.record_id)
                            && producer.outputs.contains(&owner)
                    })
            })
    }

    /// Refuses when a surviving record might depend on the closure and its element
    /// owner cannot be proved.
    pub(super) fn reject_unowned_elements(&self, closure: &Closure) -> Result<(), ApiError> {
        let records = self.session.document().timeline.records();
        let Some(first) = first_body_effect(records, closure) else {
            return Ok(());
        };
        for (index, record) in records.iter().enumerate().skip(first) {
            if closure.records.contains(&record.record_id) || names_modified_body(record) {
                continue;
            }
            for id in bare_elements(record) {
                let proven = self
                    .indexed_owner(id)
                    .is_some_and(|owner| !merged_later(&records[index..], closure, owner));
                if !proven {
                    return Err(ApiError::InvalidCommand(format!(
                        "Feature \"{}\" uses element {id}, but the document does not record \
                         which body owns it. Repair or delete that feature before deleting this \
                         item",
                        record.name
                    )));
                }
            }
        }
        Ok(())
    }

    /// The indexed owner of `id`, when that body is one the document knows. A
    /// quarantined row is reserved identity, not ownership evidence.
    fn indexed_owner(&self, id: &ElementId) -> Option<BodyId> {
        let entry = self.regen.elements.get(id)?;
        let document = self.session.document();
        let known = self.regen.bodies.contains(entry.body)
            || document.bodies.contains(entry.body)
            || document
                .timeline
                .records()
                .iter()
                .any(|record| record.outputs.contains(&entry.body));
        (known && !entry.is_quarantined()).then_some(entry.body)
    }

    fn body_creator(&self, body: BodyId) -> Option<RecordId> {
        let bodies = &self.session.document().bodies;
        bodies
            .get(body)
            .or_else(|| self.regen.bodies.get(body))
            .map(|body| body.created_by)
    }
}

fn bare_elements(record: &OperationRecord) -> Vec<&ElementId> {
    match &record.op {
        Operation::Known(operation) => operation.unowned_element_inputs(),
        Operation::Opaque(_) => Vec::new(),
    }
}

/// The first record from which body geometry depends on the closure. `None` when
/// only sketches go: no element belongs to a sketch.
fn first_body_effect(records: &[OperationRecord], closure: &Closure) -> Option<usize> {
    let produced = |body: &BodyId| records.iter().any(|record| record.outputs.contains(body));
    if !closure.bodies.iter().all(produced) {
        return Some(0);
    }
    records.iter().position(|record| {
        closure.records.contains(&record.record_id)
            && !matches!(record.op, Operation::Known(KnownOperation::Sketch(_)))
    })
}

/// An in-place edit publishes exactly the body whose elements it read, so its
/// outputs prove the owner even after the edit consumed the element.
fn names_modified_body(record: &OperationRecord) -> bool {
    let in_place = matches!(
        record.op,
        Operation::Known(
            KnownOperation::Fillet(_) | KnownOperation::Chamfer(_) | KnownOperation::Shell(_)
        )
    );
    in_place && !record.outputs.is_empty()
}

/// The index records the CURRENT owner. When a later Boolean in the closure fed
/// another body into it, the element may have come from that other body.
fn merged_later(later: &[OperationRecord], closure: &Closure, owner: BodyId) -> bool {
    later.iter().any(|record| {
        closure.records.contains(&record.record_id)
            && matches!(&record.op, Operation::Known(KnownOperation::Boolean(p))
                if p.target_body == owner)
    })
}
