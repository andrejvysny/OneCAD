//! ONECAD-543 M2: which persisted ids the last rebind refused under the §7.5 edit
//! context, and the document notice that tells the user.
//!
//! Nothing else reports them. An operation input that does not resolve is a
//! `needs-repair` item and a projection source is a stale-projection warning, but
//! a face colour just stops being painted.

use onecad_core::document::element_index::ElementEntry;
use onecad_core::ids::ElementId;

use super::DocumentRuntime;

/// Ids one notice names before it only counts.
const MAX_NAMED: usize = 8;

/// The refusals of the last ANSWERED rebind. A transport failure keeps them: it
/// proves nothing about the ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct RefusedAnchors {
    /// The worker lacks `resolveRefs.editContext`, so nothing was asked.
    pub(super) unsupported: Vec<ElementId>,
    /// The ladder answered `ambiguous` under the context (§10 veto).
    pub(super) vetoed: Vec<ElementId>,
}

impl DocumentRuntime {
    /// The document's standing notices, for every lifecycle read.
    #[must_use]
    pub fn document_notices(&self) -> Vec<String> {
        self.parameter_correction_notice()
            .into_iter()
            .chain(self.refused_anchor_notices())
            .collect()
    }

    /// Re-checked on every read, so a face picked or painted anew drops out
    /// without waiting for the next rebind.
    ///
    /// A vetoed id is reported only while it carries a colour. Many vetoed ids
    /// have no visible consumer, such as an edge its own fillet consumed.
    pub(crate) fn refused_anchor_notices(&self) -> Vec<String> {
        let unsupported = self.still_refused(&self.refused_anchors.unsupported, |_, _| true);
        let unpainted = self.still_refused(&self.refused_anchors.vetoed, |id, entry| {
            let bodies = &self.session.document().bodies;
            bodies
                .get(entry.body)
                .is_some_and(|body| body.face_colors.contains_key(id))
        });
        let mut notices = Vec::new();
        if !unsupported.is_empty() {
            notices.push(format!(
                "The geometry worker is too old to re-check {} saved references on bodies that \
                 changed; they stay unbound: {}.",
                unsupported.len(),
                named(&unsupported)
            ));
        }
        if !unpainted.is_empty() {
            notices.push(format!(
                "Face colours not shown: {}. The body changed and each face now matches more than \
                 one candidate: {}. Paint the intended faces again.",
                unpainted.len(),
                named(&unpainted)
            ));
        }
        notices
    }

    /// Whether the host must be told now: some id is refused, or none is any more
    /// and the last push still said so.
    pub(crate) fn refused_notice_changed(&mut self) -> bool {
        let shown = !self.refused_anchor_notices().is_empty();
        std::mem::replace(&mut self.refused_notice_shown, shown) || shown
    }

    /// The ids whose anchor is still stale on a body that still exists, each with
    /// its body's name.
    fn still_refused(
        &self,
        ids: &[ElementId],
        reported: impl Fn(&ElementId, &ElementEntry) -> bool,
    ) -> Vec<String> {
        ids.iter()
            .filter_map(|id| {
                let entry = self.regen.elements.get(id)?;
                let body = self.regen.bodies.get(entry.body)?;
                let name = self
                    .session
                    .document()
                    .bodies
                    .get(entry.body)
                    .map_or(&body.name, |authored| &authored.name);
                (entry.anchor_stale && reported(id, entry)).then(|| format!("{id} on {name}"))
            })
            .collect()
    }
}

fn named(refused: &[String]) -> String {
    let mut text = refused[..refused.len().min(MAX_NAMED)].join(", ");
    if refused.len() > MAX_NAMED {
        text.push_str(&format!(" and {} more", refused.len() - MAX_NAMED));
    }
    text
}
