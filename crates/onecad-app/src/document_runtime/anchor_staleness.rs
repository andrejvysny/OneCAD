//! ONECAD-537/542: which persisted element anchors may predate a change of their
//! body, and how a rebind resolves them (SCHEMA §7.5 `editContext`, §10 veto).
//!
//! An element's `anchor` is a world point frozen on the head it was captured on.
//! Once its body changes, a congruent twin can sit closer to that point than the
//! real element. Such an entry is marked `anchor_stale` (persisted, so undo, redo,
//! restart and reopen keep the veto) and every later `ResolveRefs` for it carries
//! the edit context.
//!
//! The decision is per body and is made at the fenced publish, under the lock:
//! [`body_evidence`] digests what each body of the new head was built from, and an
//! entry stays fresh only when its body's digest equals the one of the head before.
//! That sees an appended transform, fillet or cut, the undo and redo of one, a
//! rollback and a halted plan alike, including rotations and mirrors no geometry
//! signature can see. Missing evidence means stale: a checkpoint base whose steps
//! this session never observed, a body it has not seen before, or a first publish
//! that does not reproduce the opened file.
//!
//! An edit of existing records also marks at apply time, narrowed to the bodies
//! whose history contains it. A structural change (a record inserted, moved or
//! (un)suppressed among existing ones) has effects no published step describes, so
//! it marks every body.
//!
//! The flag is cleared only by fresh evidence (a new promotion). Resolution never
//! restamps: `ResolveRefs` returns no new anchor, and a post-publish pass may not
//! bump the persisted generation the UI capture fences on.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use onecad_core::document::body::{BodyLifecycleEvent, BodyRegistry};
use onecad_core::document::element_index::{ElementEntry, ElementIndex};
use onecad_core::history::{StepState, Timeline};
use onecad_core::ids::{BodyId, ElementId, RecordId, SnapshotId};
use onecad_core::regen::{
    body_evidence, is_resolve_edit_context_refusal, record_content_hash, BodyEvidence, EngineError,
    GeometryEngine, HistoryPrefixHash, LineageStep, ModelSnapshot, RefResolution, ResolveRef,
    ResolveRequest, StoppedReason,
};

use super::DocumentRuntime;

/// What a regen plan covered, captured when it was compiled.
#[derive(Debug, Clone, Copy)]
pub(super) struct ReplayScope {
    /// The first PLANNED step; the steps below it come from a restored checkpoint
    /// unless the executor fell back to a replay from step 0, which only the
    /// snapshot's step states show. Zero for a replay from the empty base.
    pub(super) floor: usize,
    /// Whether it ran to the end of the applied timeline (a reopen's replay would).
    pub(super) to_end: bool,
}

/// One timeline record as the lineage last saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordRow {
    id: RecordId,
    suppressed: bool,
    content: HistoryPrefixHash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TimelineRows {
    rows: Vec<RecordRow>,
    cursor: usize,
}

impl TimelineRows {
    fn of(timeline: &Timeline) -> Self {
        let rows = timeline.records().iter().map(|record| RecordRow {
            id: record.record_id,
            suppressed: record.suppressed,
            content: record_content_hash(record),
        });
        Self {
            rows: rows.collect(),
            cursor: timeline.cursor(),
        }
    }

    fn change_to(&self, next: &Self) -> RecordChange {
        let index: HashMap<RecordId, usize> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| (row.id, i))
            .collect();
        let (mut last, mut appended, mut kept, mut edited) = (None, false, 0, false);
        for row in &next.rows {
            let Some(&i) = index.get(&row.id) else {
                appended = true;
                continue;
            };
            let before = &self.rows[i];
            let moved = last.is_some_and(|last| i <= last);
            if appended || moved || before.suppressed != row.suppressed {
                return RecordChange::Structure;
            }
            edited |= before.content != row.content;
            last = Some(i);
            kept += 1;
        }
        if edited || kept < self.rows.len() {
            RecordChange::Content
        } else {
            RecordChange::None
        }
    }

    /// Per step, a digest of everything up to and including it.
    fn prefixes(&self) -> Vec<[u8; 32]> {
        let mut running = [0u8; 32];
        self.rows
            .iter()
            .map(|row| {
                let mut hasher = Sha256::new();
                hasher.update(running);
                hasher.update([u8::from(row.suppressed)]);
                hasher.update(row.content.as_str().as_bytes());
                running = hasher.finalize().into();
                running
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordChange {
    /// At most records appended after every existing one.
    None,
    /// Existing records edited or deleted in place.
    Content,
    /// An insertion, reorder or suppression toggle among existing records.
    Structure,
}

/// The published head the live anchors are judged against.
#[derive(Debug, Clone)]
struct HeadLineage {
    steps: Vec<LineageStep>,
    /// `None` when the head's history could not be established.
    bodies: Option<BTreeMap<BodyId, BodyEvidence>>,
    to_end: bool,
}

/// The bodies an applied but unpublished edit already changed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Behind {
    Bodies(BTreeSet<BodyId>),
    All,
}

impl Behind {
    fn covers(&self, body: BodyId) -> bool {
        match self {
            Self::Bodies(bodies) => bodies.contains(&body),
            Self::All => true,
        }
    }
}

/// Session state only: the per-entry flags are what persists.
#[derive(Debug, Clone)]
pub(super) struct AnchorLineage {
    observed: TimelineRows,
    /// The timeline the head was published from (the opened one before that).
    settled: TimelineRows,
    head: Option<HeadLineage>,
    /// Last published evidence per body, kept while a rollback hides the body.
    seen: BTreeMap<BodyId, BodyEvidence>,
    /// Lifecycle events per step with the prefix they were observed under: a
    /// checkpoint restore brings bodies back without their history.
    replayed: BTreeMap<usize, ([u8; 32], Vec<BodyLifecycleEvent>)>,
    behind: Behind,
}

impl AnchorLineage {
    pub(super) fn of(timeline: &Timeline) -> Self {
        let rows = TimelineRows::of(timeline);
        Self {
            observed: rows.clone(),
            settled: rows,
            head: None,
            seen: BTreeMap::new(),
            replayed: BTreeMap::new(),
            behind: Behind::Bodies(BTreeSet::new()),
        }
    }

    /// Re-observes an edited timeline and updates which bodies the head is behind
    /// on. True iff an existing record changed.
    fn observe(&mut self, timeline: &Timeline) -> bool {
        let next = TimelineRows::of(timeline);
        let change = self.observed.change_to(&next);
        self.observed = next;
        match change {
            RecordChange::None => return false,
            RecordChange::Structure => self.behind = Behind::All,
            RecordChange::Content if self.behind == Behind::All => {}
            RecordChange::Content => self.behind = self.changed_since_head(timeline),
        }
        true
    }

    /// The head's bodies whose own history reads differently under the current
    /// records. What an edited record will touch ANEW only the publish can tell.
    fn changed_since_head(&self, timeline: &Timeline) -> Behind {
        let Some(head) = &self.head else {
            return Behind::All;
        };
        let Some(before) = &head.bodies else {
            return Behind::All;
        };
        let now = body_evidence(timeline.records(), &head.steps);
        Behind::Bodies(
            before
                .iter()
                .filter(|(body, evidence)| now.get(body) != Some(*evidence))
                .map(|(body, _)| *body)
                .collect(),
        )
    }

    #[cfg(test)]
    pub(super) fn forget_history(&mut self) {
        self.replayed.clear();
    }

    /// Whether a reopen would rebuild exactly the head the flags describe.
    fn head_is_current(&self) -> bool {
        self.observed == self.settled && self.head.as_ref().is_none_or(|head| head.to_end)
    }

    /// Adopts a published head and returns its bodies not proven unchanged.
    fn settle(
        &mut self,
        timeline: &Timeline,
        registry: &BodyRegistry,
        snap: &ModelSnapshot,
        scope: ReplayScope,
    ) -> BTreeSet<BodyId> {
        let reproduces_open = self.head.is_none()
            && self.observed == self.settled
            && scope.to_end
            && completed(timeline, snap);
        // Re-observed: the publish wrote derived fields back into its records.
        self.observed = TimelineRows::of(timeline);
        self.settled = self.observed.clone();
        self.behind = Behind::Bodies(BTreeSet::new());
        let steps = self.head_steps(timeline, registry, snap, scope.floor);
        let bodies = steps
            .as_ref()
            .map(|steps| body_evidence(timeline.records(), steps));
        let mut stale = BTreeSet::new();
        for body in registry.bodies().iter().map(|meta| meta.id) {
            let now = bodies.as_ref().and_then(|bodies| bodies.get(&body));
            let unchanged = now.is_some() && self.seen.get(&body) == now;
            if !unchanged && !reproduces_open {
                stale.insert(body);
            }
            match now {
                Some(evidence) => self.seen.insert(body, evidence.clone()),
                None => self.seen.remove(&body),
            };
        }
        self.head = Some(HeadLineage {
            steps: steps.unwrap_or_default(),
            bodies,
            to_end: scope.to_end,
        });
        stale
    }

    /// The head's steps with their lifecycle events. `None` when a step below the
    /// checkpoint base was never observed under the current prefix.
    fn head_steps(
        &mut self,
        timeline: &Timeline,
        registry: &BodyRegistry,
        snap: &ModelSnapshot,
        floor: usize,
    ) -> Option<Vec<LineageStep>> {
        let mut logged: BTreeMap<usize, Vec<BodyLifecycleEvent>> = BTreeMap::new();
        for entry in registry.log() {
            let events = logged.entry(entry.step_index).or_default();
            events.push(entry.event.clone());
        }
        let valid: BTreeSet<usize> = snap
            .step_states
            .iter()
            .filter(|(_, state)| *state == StepState::Valid)
            .map(|(step, _)| *step)
            .collect();
        // A checkpoint that cannot be restored becomes a silent replay from step 0.
        // The plan then reports the steps below `floor` too, and what THIS run did
        // to them decides, never the remembered history.
        let reported: BTreeSet<usize> = snap.step_states.iter().map(|(step, _)| *step).collect();
        let prefixes = self.observed.prefixes();
        let mut steps = Vec::new();
        for (i, record) in timeline.records()[..timeline.cursor()].iter().enumerate() {
            if record.suppressed {
                continue;
            }
            let events = match logged.remove(&i) {
                Some(events) => Some(events),
                None if i < floor && !reported.contains(&i) => match self.replayed.get(&i) {
                    Some((prefix, events)) if *prefix == prefixes[i] => Some(events.clone()),
                    _ => return None,
                },
                None => valid.contains(&i).then(Vec::new),
            };
            if let Some(events) = &events {
                self.replayed.insert(i, (prefixes[i], events.clone()));
            }
            steps.push(LineageStep {
                record: record.record_id,
                events,
            });
        }
        Some(steps)
    }
}

/// Whether `snap` executed every applied, unsuppressed step.
fn completed(timeline: &Timeline, snap: &ModelSnapshot) -> bool {
    let last = timeline.records()[..timeline.cursor()]
        .iter()
        .rposition(|record| !record.suppressed);
    snap.stopped_reason == StoppedReason::Completed && snap.step_index == last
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
    pub(super) refused: Vec<ElementId>,
}

impl DocumentRuntime {
    /// `after_mutation` hook: an existing record changed ⇒ the entries on every body
    /// it already reaches, staged ones included, are stale, and so is anything
    /// captured on them before the next publish. A component working runtime marks
    /// nothing (context-free).
    pub(super) fn note_anchor_lineage(&mut self) {
        if self.rebind_context == RebindContext::ContextFree
            || !self.anchor_lineage.observe(&self.regen.timeline)
        {
            return;
        }
        let behind = self.anchor_lineage.behind.clone();
        self.mark_stale_on("edit", |body| behind.covers(body));
    }

    /// Fenced-publish hook: marks the entries on every body the new head does not
    /// prove unchanged. Runs under the lock before the rebind this publish re-arms.
    pub(super) fn settle_anchor_lineage(&mut self, snap: &ModelSnapshot, scope: ReplayScope) {
        if self.rebind_context == RebindContext::ContextFree {
            return;
        }
        let stale =
            self.anchor_lineage
                .settle(&self.regen.timeline, &self.regen.bodies, snap, scope);
        self.mark_stale_on("publish", |body| stale.contains(&body));
    }

    fn mark_stale_on(&mut self, cause: &'static str, changed: impl Fn(BodyId) -> bool) {
        let marked = self.regen.elements.mark_anchors_stale_where(&changed)
            + self
                .staged
                .values_mut()
                .filter(|entry| changed(entry.body))
                .map(ElementEntry::mark_anchor_stale)
                .filter(|marked| *marked)
                .count();
        if marked > 0 {
            tracing::debug!(
                target: "onecad_lib::document_runtime",
                marked,
                cause,
                "rebind: bodies changed; anchors captured on them before are stale"
            );
        }
    }

    /// Fresh evidence captured on the current head is stale already when an
    /// upstream edit of its body has been applied but not yet published.
    pub(super) fn stamp_anchor_freshness(&self, entry: &mut ElementEntry) {
        if self.anchor_lineage.behind.covers(entry.body) {
            entry.mark_anchor_stale();
        }
    }

    /// The element index a save writes. While the timeline is ahead of the head,
    /// only the next publish can tell which bodies change, and the evidence to
    /// judge it by dies with the session; the file therefore keeps no fresh claim.
    pub(super) fn elements_for_persistence(&self) -> ElementIndex {
        let mut elements = self.regen.elements.clone();
        if self.rebind_context == RebindContext::PerEntry && !self.anchor_lineage.head_is_current()
        {
            elements.mark_anchors_stale_where(|_| true);
        }
        elements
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
            refused: Vec::new(),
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
                answers.refused = post_edit
                    .iter()
                    .map(|r| ElementId::new(r.ref_id.clone()))
                    .collect();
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

    /// Repair-dialog dry run (§7.5): a ref resolves context-free only when its
    /// own anchor is proven fresh, else under `editContext`; answers come back in
    /// request order. A refused context is an error here, never a context-free
    /// fallback.
    ///
    /// An anchor-only ref (no `intent.descriptor`) not proven fresh is therefore
    /// refused as `ambiguous` whenever its body has two candidates of its kind:
    /// nothing but the anchor separates them, and §10 forbids it to decide.
    pub(super) async fn dry_run_refs(
        &self,
        snapshot: SnapshotId,
        refs: Vec<ResolveRef>,
    ) -> Result<Vec<RefResolution>, EngineError> {
        let proven = refs.iter().map(|r| self.ref_anchor_is_fresh(r)).collect();
        self.dry_run_in_lanes(snapshot, refs, proven).await
    }

    /// Re-binds the seed edge of a standing `legacyReferenceFace` item (§9) on the
    /// head the halted plan published.
    ///
    /// The op builds that item only after the plan itself bound this very ref on
    /// this geometry, under the plan's own `editedFrom`. So when the index says
    /// nothing about the edge (a document older than the index) and no edit is
    /// waiting to be published, the dry run repeats that answer. It is no better
    /// than it: an edge the veto refused halts as `ambiguous` instead and stays
    /// refused on later replays (`accepted_inputs`), but a claim-free replay after an
    /// edit that never refused this edge resolves it without a veto. Asking for the
    /// context here would leave the item without candidates: such refs are
    /// anchor-only. An index entry that exists still decides.
    pub(super) async fn dry_run_seed_edge(
        &self,
        snapshot: SnapshotId,
        body: BodyId,
        seed: ResolveRef,
    ) -> Result<Vec<RefResolution>, EngineError> {
        let indexed = seed.element.primary.as_ref().is_some_and(|primary| {
            self.regen.elements.contains(&primary.element)
                || self.staged.contains_key(&primary.element)
        });
        let bound_by_the_plan = !indexed && !self.anchor_lineage.behind.covers(body);
        let proven = bound_by_the_plan || self.ref_anchor_is_fresh(&seed);
        self.dry_run_in_lanes(snapshot, vec![seed], vec![proven])
            .await
    }

    async fn dry_run_in_lanes(
        &self,
        snapshot: SnapshotId,
        refs: Vec<ResolveRef>,
        proven: Vec<bool>,
    ) -> Result<Vec<RefResolution>, EngineError> {
        let count = refs.len();
        let (fresh, post_edit): (Vec<_>, Vec<_>) =
            refs.into_iter().enumerate().partition(|(i, _)| proven[*i]);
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

    /// Whether the anchor `r` carries is current. The request holds the op
    /// input's OWN stored anchor, so an index entry vouches for it only when it
    /// is persisted, on the same body, fresh, and holds that very anchor.
    fn ref_anchor_is_fresh(&self, r: &ResolveRef) -> bool {
        if self.rebind_context == RebindContext::ContextFree {
            return true;
        }
        let Some((primary, anchor)) = r.element.primary.as_ref().zip(r.element.anchor.as_ref())
        else {
            return false;
        };
        self.regen
            .elements
            .get(&primary.element)
            .is_some_and(|entry| {
                entry.body == primary.body
                    && !entry.anchor_stale
                    && entry.anchor.as_ref() == Some(anchor)
            })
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
