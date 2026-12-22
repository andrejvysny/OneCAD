//! ONECAD-537: which persisted element anchors may predate an upstream content
//! edit, and how a rebind resolves them (SCHEMA §7.5 `editContext`, §10 veto).
//!
//! An element's `anchor` is a world point frozen on the head it was captured on.
//! Once an EXISTING timeline record changes (an edit, a delete or insert in the
//! middle, a suppression toggle, or the undo/redo of any of those) the geometry
//! may move under it, and a congruent twin can sit closer to the stale point
//! than the real element. Such an entry is marked `anchor_stale` — persisted, so
//! undo, redo, restart and reopen keep the veto — and every later `ResolveRefs`
//! for it carries the edit context. Appending or truncating records, and cursor
//! motion, move nothing that existed and mark nothing (SCHEMA §7.2 append rule).
//!
//! The flag is cleared only by fresh evidence (a new promotion). Resolution never
//! restamps: `ResolveRefs` returns no new anchor, and a post-publish pass may not
//! bump the persisted generation the UI capture fences on.

use std::collections::HashMap;
use std::sync::Arc;

use onecad_core::document::element_index::ElementEntry;
use onecad_core::history::Timeline;
use onecad_core::ids::{ElementId, SnapshotId};
use onecad_core::regen::{
    is_resolve_edit_context_refusal, record_fingerprints, EngineError, GeometryEngine,
    HistoryPrefixHash, RefResolution, ResolveRef, ResolveRequest,
};

use super::DocumentRuntime;

/// The effective-timeline lineage persisted anchors are judged against. Session
/// state only: the per-entry flags are what persists.
#[derive(Debug, Clone)]
pub(super) struct AnchorLineage {
    /// Content fingerprint per effective timeline record, as last observed.
    records: Vec<HistoryPrefixHash>,
    /// An existing record changed after the current head was published, so an
    /// anchor captured on that head already predates the edit.
    head_behind: bool,
}

impl AnchorLineage {
    pub(super) fn of(timeline: &Timeline) -> Self {
        Self {
            records: record_fingerprints(timeline.records()),
            head_behind: false,
        }
    }

    /// Re-observes `timeline`; true iff a record present in both changed.
    fn observe(&mut self, timeline: &Timeline) -> bool {
        let next = record_fingerprints(timeline.records());
        let common = self.records.len().min(next.len());
        let changed = self.records[..common] != next[..common];
        self.records = next;
        changed
    }
}

/// How a rebind decides each ref's §7.5 edit context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RebindContext {
    /// A stale anchor is resolved only under `editContext` (ONECAD-537).
    PerEntry,
    /// Component working runtimes keep their pre-537 context-free lane: a
    /// symmetric definition must keep replaying (open risk, see the report).
    ContextFree,
}

/// The validated answers of one rebind and the stale refs whose context the
/// engine refused (no `resolveRefs.editContext`: they stay unresolved).
pub(super) struct RebindAnswers {
    pub(super) resolutions: Vec<RefResolution>,
    pub(super) refused: usize,
}

impl DocumentRuntime {
    /// `after_mutation` hook: an existing record changed ⇒ every anchored entry,
    /// staged ones included, is stale, and so is anything captured before the
    /// next publish. A component working runtime marks nothing (context-free).
    pub(super) fn note_anchor_lineage(&mut self) {
        if self.rebind_context == RebindContext::ContextFree
            || !self.anchor_lineage.observe(&self.regen.timeline)
        {
            return;
        }
        self.mark_upstream_edit();
    }

    /// Marks every anchored entry stale, staged ones included, and anything
    /// captured before the next publish. Also called wherever the SCHEMA §7.2
    /// `editedFrom` claim is recorded, so ResolveRefs never treats as clean an
    /// edit ExecutePlan vetoes.
    pub(super) fn mark_upstream_edit(&mut self) {
        if self.rebind_context == RebindContext::ContextFree {
            return;
        }
        self.anchor_lineage.head_behind = true;
        let marked = self.regen.elements.mark_anchors_stale()
            + self
                .staged
                .values_mut()
                .map(ElementEntry::mark_anchor_stale)
                .filter(|marked| *marked)
                .count();
        tracing::debug!(
            target: "onecad_lib::document_runtime",
            marked,
            "rebind: an upstream edit landed; anchors captured before it are stale"
        );
    }

    /// Fenced-publish hook: the new head reflects the current timeline. The
    /// re-observation absorbs the publish's own derived writebacks.
    pub(super) fn settle_anchor_lineage(&mut self) {
        self.anchor_lineage = AnchorLineage::of(&self.regen.timeline);
    }

    /// Fresh evidence captured on the current head is stale already when an
    /// upstream edit has been applied but not yet published.
    pub(super) fn stamp_anchor_freshness(&self, entry: &mut ElementEntry) {
        if self.anchor_lineage.head_behind {
            entry.mark_anchor_stale();
        }
    }

    /// Resolves every pending entry: fresh anchors context-free, stale anchors in
    /// a second request under `editContext`. Each reply is validated against its
    /// own subset and both must share one revision. `Err(())` is a transport
    /// failure; a refused context is not one.
    pub(super) async fn resolve_rebind_refs(
        engine: &Arc<dyn GeometryEngine>,
        snapshot: SnapshotId,
        pending: &[(ElementId, ElementEntry)],
        by_entry: &HashMap<&str, &ElementEntry>,
        context: RebindContext,
    ) -> Result<RebindAnswers, ()> {
        let stale = |entry: &ElementEntry| context == RebindContext::PerEntry && entry.anchor_stale;
        let fresh: Vec<ResolveRef> = pending
            .iter()
            .filter(|(_, entry)| !stale(entry))
            .map(|(id, entry)| rebind_ref(id, entry))
            .collect();
        let post_edit: Vec<ResolveRef> = pending
            .iter()
            .filter(|(_, entry)| stale(entry))
            .map(|(id, entry)| rebind_ref(id, entry))
            .collect();
        let mut answers = RebindAnswers {
            resolutions: Vec::new(),
            refused: 0,
        };
        let mut revision = None;
        if !fresh.is_empty() {
            let reply = engine
                .resolve_refs(ResolveRequest {
                    snapshot_id: snapshot,
                    refs: fresh.clone(),
                })
                .await;
            answers.resolutions =
                Self::accept_rebind_reply(reply, &fresh, by_entry, snapshot, &mut revision)?;
        }
        if !post_edit.is_empty() {
            let reply = engine
                .resolve_refs_post_edit(ResolveRequest {
                    snapshot_id: snapshot,
                    refs: post_edit.clone(),
                })
                .await;
            if reply.as_ref().is_err_and(is_resolve_edit_context_refusal) {
                tracing::info!(
                    target: "onecad_lib::document_runtime",
                    stale = post_edit.len(),
                    "rebind: worker lacks resolveRefs.editContext; stale anchors stay unbound"
                );
                answers.refused = post_edit.len();
            } else {
                answers.resolutions.extend(Self::accept_rebind_reply(
                    reply,
                    &post_edit,
                    by_entry,
                    snapshot,
                    &mut revision,
                )?);
            }
        }
        Ok(answers)
    }

    /// Repair-dialog dry run (§7.5): a ref whose persisted entry's anchor is
    /// stale resolves under `editContext`, the rest context-free; answers come
    /// back in request order. A refused context is an error here, never a
    /// context-free fallback.
    pub(super) async fn dry_run_refs(
        &self,
        snapshot: SnapshotId,
        refs: Vec<ResolveRef>,
    ) -> Result<Vec<RefResolution>, EngineError> {
        let stale: Vec<bool> = refs.iter().map(|r| self.ref_anchor_is_stale(r)).collect();
        let count = refs.len();
        let (post_edit, fresh): (Vec<_>, Vec<_>) =
            refs.into_iter().enumerate().partition(|(i, _)| stale[*i]);
        let mut out: Vec<Option<RefResolution>> = vec![None; count];
        for (post_edit, group) in [(false, fresh), (true, post_edit)] {
            if group.is_empty() {
                continue;
            }
            let (indices, refs): (Vec<usize>, Vec<ResolveRef>) = group.into_iter().unzip();
            let request = ResolveRequest {
                snapshot_id: snapshot,
                refs,
            };
            let answers = if post_edit {
                self.engine.resolve_refs_post_edit(request).await?
            } else {
                self.engine.resolve_refs(request).await?
            };
            if answers.len() != indices.len() {
                return Err(EngineError::Protocol {
                    message: format!(
                        "ResolveRefs answered {} resolutions for {} refs",
                        answers.len(),
                        indices.len()
                    ),
                });
            }
            for (i, answer) in indices.into_iter().zip(answers) {
                out[i] = Some(answer);
            }
        }
        Ok(out.into_iter().flatten().collect())
    }

    fn ref_anchor_is_stale(&self, r: &ResolveRef) -> bool {
        self.rebind_context == RebindContext::PerEntry
            && r.element
                .primary
                .as_ref()
                .and_then(|primary| self.regen.elements.get(&primary.element))
                .is_some_and(|entry| entry.anchor_stale)
    }

    /// Validates one reply before any identity from it is installed. A malformed
    /// partial reply is not evidence that the omitted identities resolved.
    fn accept_rebind_reply(
        reply: Result<Vec<RefResolution>, EngineError>,
        requested: &[ResolveRef],
        by_entry: &HashMap<&str, &ElementEntry>,
        snapshot: SnapshotId,
        revision: &mut Option<u64>,
    ) -> Result<Vec<RefResolution>, ()> {
        let resolutions = reply.map_err(|err| {
            tracing::warn!(
                target: "onecad_lib::document_runtime",
                error = %err,
                pending = requested.len(),
                "rebind: ladder resolution failed; persisted element ids stay unbound"
            );
        })?;
        let expected =
            *revision.get_or_insert_with(|| resolutions.first().map_or(0, |r| r.revision));
        let mut seen = std::collections::HashSet::new();
        let valid = resolutions.len() == requested.len()
            && resolutions.iter().all(|resolution| {
                requested.iter().any(|r| r.ref_id == resolution.ref_id)
                    && seen.insert(resolution.ref_id.as_str())
                    && by_entry
                        .get(resolution.ref_id.as_str())
                        .is_some_and(|entry| {
                            Self::rebind_response_matches(resolution, entry, snapshot, expected)
                        })
            });
        if !valid {
            tracing::warn!("rebind: response identity inventory or provenance is invalid");
            return Err(());
        }
        Ok(resolutions)
    }
}

/// The ref is authored exactly like a stored op input: last-known identity in
/// `primary`, the frozen worker descriptor in `intent`, and the pick anchor.
/// Passing the anchor alone would be an EMPTY ref for most entries — the
/// worker's `AcquireElementIds` answers with a descriptor and no anchor for a
/// programmatic pick — and the ladder would have nothing to work with.
fn rebind_ref(id: &ElementId, entry: &ElementEntry) -> ResolveRef {
    use onecad_core::document::refs::{ElementRef, IntentQuery, PrimaryRef};
    ResolveRef {
        ref_id: id.as_str().to_string(),
        element: ElementRef {
            import_source_identity: entry.import_source_identity.clone(),
            primary: Some(PrimaryRef {
                body: entry.body,
                element: id.clone(),
                kind: entry.kind,
                extra: Default::default(),
            }),
            intent: entry.descriptor.clone().map(|descriptor| IntentQuery {
                // The same `descriptorVersion` every plan is compiled with, so a
                // future bump invalidates stored evidence through one knob
                // (SCHEMA §6/§13) — see `stamp_intents`.
                version: onecad_core::regen::PolicyVersions::default().descriptor,
                kind: entry.kind,
                descriptor,
                extra: Default::default(),
            }),
            anchor: entry.anchor.clone(),
            extra: Default::default(),
        },
    }
}
