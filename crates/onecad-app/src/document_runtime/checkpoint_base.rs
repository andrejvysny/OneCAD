//! What a head published from a checkpoint inherits from the steps below it.
//!
//! The worker restores shapes and its partition. Everything else a replay of those steps
//! would report again is taken from the Rust state of the head the checkpoint was
//! saved at, so no reader can tell which way a head was built.

use onecad_core::regen::{CheckpointContext, Diagnostic, ModelSnapshot, Outcome};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::DocumentRuntime;

/// SCHEMA §7.2 diagnostics a snapshot lists in total, as the executor caps them.
const MAX_DIAGNOSTICS: usize = 64;

impl DocumentRuntime {
    /// The state of the published `head`, whose last step is `step`.
    pub(super) fn checkpoint_context(
        &self,
        head: &ModelSnapshot,
        step: usize,
    ) -> CheckpointContext {
        let elements = &self.regen.elements;
        let applied = self.regen.timeline.records()[..=step].iter();
        let ran = applied.filter(|record| !record.suppressed);
        let referenced = ran
            .flat_map(|record| record.op.derive_inputs().elements)
            .map(|id| {
                let left = elements.get(&id).map(|row| (row.body, row.kind));
                (id, left)
            })
            .collect();
        CheckpointContext {
            bodies: self.regen.bodies.clone(),
            diagnostics_by_step: head.diagnostics_by_step.clone(),
            referenced,
            elements: Default::default(),
        }
    }
}

/// Adds what the steps below the checkpoint reported to a head published from it.
/// Without this, every warning on an earlier feature would disappear with the next
/// commit.
pub(super) fn with_base_diagnostics(
    outcome: Outcome,
    base: Option<BTreeMap<usize, Vec<Diagnostic>>>,
) -> Outcome {
    let (Outcome::Published(head), Some(base)) = (&outcome, base) else {
        return outcome;
    };
    // A restore that failed replayed those steps itself.
    let ran: BTreeSet<usize> = head.step_states.iter().map(|(step, _)| *step).collect();
    let mut diagnostics_by_step = head.diagnostics_by_step.clone();
    diagnostics_by_step.extend(base.into_iter().filter(|(step, _)| !ran.contains(step)));
    if diagnostics_by_step == head.diagnostics_by_step {
        return outcome;
    }
    let all = diagnostics_by_step.values().flatten();
    Outcome::Published(Arc::new(ModelSnapshot {
        diagnostics: all.take(MAX_DIAGNOSTICS).cloned().collect(),
        diagnostics_by_step,
        ..(**head).clone()
    }))
}
