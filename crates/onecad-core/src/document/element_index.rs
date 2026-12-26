//! Document-level element partition index (V1/V2 §3.2 partitioned ElementMap).
//!
//! A minimal, Rust-owned map `ElementId -> {body, kind}` recording, for each
//! **minted** persistent element, its **current** body partition and kind. It is
//! deliberately small: the ID-on-demand policy (V1/V2 §3.1) means only referenced
//! elements are ever minted, so this index holds only the elements a feature
//! input / constraint / named selection actually points at.
//!
//! ## Why partition membership lives here, not in the id
//!
//! An [`ElementId`] is globally unique and **does NOT embed `BodyId`** (SCHEMA §2;
//! `ids.rs`): which body an element belongs to is a **mapping**, not identity, so
//! an element survives body split/merge (its id is unchanged; only its
//! [`ElementEntry::body`] here moves). This index IS that mapping. Folding a
//! regen [`ElementMapDelta`](crate::regen::engine::ElementMapDelta) updates the
//! partition without ever changing an id (Invariant 1).
//!
//! It is a document-level addition (reported in `document/mod.rs`), serialized
//! only when non-empty so existing `document.json` fixtures are unaffected.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::document::refs::{AnchorIntent, ElementKind};
use crate::ids::{BodyId, ElementId};

/// A reserved identity remains non-binding even after its last consumer is repaired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ElementBindingState {
    Quarantined,
}

fn deserialize_binding_state<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ElementBindingState>, D::Error> {
    ElementBindingState::deserialize(deserializer).map(Some)
}

/// The current partition membership of a minted element, plus the durable
/// evidence needed to find that element again in a FRESH session (DI-4).
///
/// ## Why the evidence is here at all
///
/// The worker's element-map partition is minted on demand and dies with the
/// process, so on reopen nothing in a new session knows which face any persisted
/// [`ElementId`] names — an authored face colour survives in the file and stops
/// being paintable. Storing `{body, kind}` alone cannot fix that: a binding needs
/// something the ladder can RESOLVE.
///
/// A [`TopoKey`](crate::ids::TopoKey) is deliberately **not** what gets stored.
/// It is snapshot-scoped evidence (SCHEMA §9), and persisting it as authority is
/// precisely the silent wrong-bind this migration exists to prevent. The anchor
/// and the worker's opaque descriptor are the durable halves, and they are what
/// [`ElementRef`](crate::document::refs::ElementRef) already carries for op
/// inputs — so a reopened document re-binds through the same ladder, under the
/// same confidence gate, as every other reference in the system.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementEntry {
    /// Critical schema-5 state; absence retains ordinary legacy binding behavior.
    #[serde(
        rename = "topologyBindingState",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_binding_state"
    )]
    pub binding_state: Option<ElementBindingState>,
    /// A critical, source-addressed imported-face certificate.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::import_source_identity::deserialize_present"
    )]
    pub import_source_identity: Option<super::import_source_identity::ImportSourceIdentity>,
    /// The body this element currently belongs to (moves on split/merge).
    pub body: BodyId,
    /// The topological kind (face/edge/vertex).
    pub kind: ElementKind,
    /// Geometric selection intent captured when the id was minted. Optional:
    /// entries written before this field existed simply cannot be re-bound, and
    /// are left alone rather than guessed at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<AnchorIntent>,
    /// The worker's opaque descriptor for the element (SCHEMA §10), stored
    /// verbatim and never interpreted here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub descriptor: Option<serde_json::Value>,
    /// The `anchor` may predate an upstream content edit (SCHEMA §7.5
    /// `editContext`, §10 veto): it must never decide a descriptor tie again.
    /// Set when the entry's body changes (ONECAD-542), cleared only by fresh
    /// evidence (a new promotion). Absent in older files ⇒ not stale.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub anchor_stale: bool,
}

impl ElementEntry {
    /// A partition entry with no re-bind evidence.
    #[must_use]
    pub fn new(body: BodyId, kind: ElementKind) -> Self {
        Self {
            binding_state: None,
            import_source_identity: None,
            body,
            kind,
            anchor: None,
            descriptor: None,
            anchor_stale: false,
        }
    }

    /// The same entry carrying the evidence a fresh session needs to find this
    /// element again (DI-4).
    #[must_use]
    pub fn with_evidence(
        mut self,
        anchor: Option<AnchorIntent>,
        descriptor: Option<serde_json::Value>,
    ) -> Self {
        self.anchor = anchor;
        self.descriptor = descriptor;
        self
    }

    /// Attach critical source identity evidence from the negotiated worker.
    #[must_use]
    pub fn with_import_source_identity(
        mut self,
        identity: Option<super::import_source_identity::ImportSourceIdentity>,
    ) -> Self {
        self.import_source_identity = identity;
        self
    }

    /// Marks the anchor stale (§10). An entry without an anchor has nothing an
    /// upstream edit can invalidate, and a reservation never binds again.
    pub fn mark_anchor_stale(&mut self) -> bool {
        let mark = self.anchor.is_some() && !self.is_quarantined() && !self.anchor_stale;
        self.anchor_stale |= mark;
        mark
    }

    /// Whether this entry can be re-bound in a fresh session at all.
    #[must_use]
    pub fn has_rebind_evidence(&self) -> bool {
        !self.is_quarantined() && self.has_stored_evidence()
    }

    #[must_use]
    pub fn is_quarantined(&self) -> bool {
        self.binding_state == Some(ElementBindingState::Quarantined)
    }

    /// Whether this entry is identity a document must keep while its topology is
    /// absent: a reservation, or evidence a later head can be re-bound from.
    #[must_use]
    pub fn is_durable(&self) -> bool {
        self.is_quarantined() || self.has_stored_evidence()
    }

    fn has_stored_evidence(&self) -> bool {
        self.anchor.is_some() || self.descriptor.is_some() || self.import_source_identity.is_some()
    }
}

/// The document's `ElementId -> {body, kind}` partition index. Serializes
/// transparently as a JSON object keyed by element id (deterministic `BTreeMap`
/// order, Invariant 5).
// `Eq` is deliberately absent: an entry's `descriptor` is an opaque
// `serde_json::Value`, which is only `PartialEq` (floats). Same precedent as
// `LibraryComponentDto`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ElementIndex {
    map: BTreeMap<ElementId, ElementEntry>,
}

impl ElementIndex {
    #[must_use]
    pub fn has_quarantined(&self) -> bool {
        self.map.values().any(ElementEntry::is_quarantined)
    }

    /// Clearing geometry must not free identities reserved against future reuse.
    pub fn retain_quarantined(&mut self) {
        self.map.retain(|_, entry| entry.is_quarantined());
    }

    /// Publishing no geometry drops live partition rows only. Evidence-bearing
    /// identities stay dormant so a later head can re-bind them through the ladder;
    /// erasing them orphans authored intent (a face colour keeps its key and loses
    /// the only evidence that could find its face again).
    pub fn retain_durable(&mut self) {
        self.map.retain(|_, entry| entry.is_durable());
    }

    /// Marks the anchor of every anchored, non-reserved entry on a body `changed`
    /// selects stale (§10) and returns how many changed.
    pub fn mark_anchors_stale_where(&mut self, changed: impl Fn(BodyId) -> bool) -> usize {
        self.mark_anchors_stale_if(|entry| changed(entry.body))
    }

    pub(crate) fn mark_anchors_stale_if(
        &mut self,
        changed: impl Fn(&ElementEntry) -> bool,
    ) -> usize {
        self.map
            .values_mut()
            .filter(|entry| changed(entry))
            .map(ElementEntry::mark_anchor_stale)
            .filter(|marked| *marked)
            .count()
    }

    /// Adds every durable entry of `live` that this index does not hold. Existing
    /// rows win: they describe the partition this index was built for.
    pub fn adopt_dormant_from(&mut self, live: &Self) {
        for (id, entry) in live.iter().filter(|(_, entry)| entry.is_durable()) {
            if !self.map.contains_key(id) {
                self.map.insert(id.clone(), entry.clone());
            }
        }
    }

    /// Rejects critical state that an older schema could silently reinterpret.
    pub fn validate_binding_states(&self, schema: u32) -> Result<(), String> {
        for (_, entry) in self.iter().filter(|(_, entry)| entry.is_quarantined()) {
            if schema < 5 {
                return Err("topologyBindingState requires document schema 5".into());
            }
            if entry.kind != ElementKind::Face
                || entry.import_source_identity.is_some()
                || !entry.has_stored_evidence()
            {
                return Err("quarantined identity must retain uncertified face evidence".into());
            }
        }
        Ok(())
    }

    /// An empty index.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// True iff no elements are indexed (the `skip_serializing_if` predicate).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Number of indexed elements.
    #[must_use]
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// The partition entry for `id`, if indexed.
    #[must_use]
    pub fn get(&self, id: &ElementId) -> Option<&ElementEntry> {
        self.map.get(id)
    }

    /// True iff `id` is indexed.
    #[must_use]
    pub fn contains(&self, id: &ElementId) -> bool {
        self.map.contains_key(id)
    }

    /// The body `id` currently partitions into, if indexed.
    #[must_use]
    pub fn body_of(&self, id: &ElementId) -> Option<BodyId> {
        self.map.get(id).map(|e| e.body)
    }

    /// Records / updates `id`'s partition (a mint or an element-map relabel).
    /// Updating an existing id's body is the split/merge re-partition path — the
    /// id itself never changes (Invariant 1).
    pub fn insert(&mut self, id: ElementId, entry: ElementEntry) {
        self.map.insert(id, entry);
    }

    /// Removes `id` from the index (it left every partition), returning its old
    /// entry if present.
    pub fn remove(&mut self, id: &ElementId) -> Option<ElementEntry> {
        self.map.remove(id)
    }

    /// Iterates the `(id, entry)` pairs in deterministic id order.
    pub fn iter(&self) -> impl Iterator<Item = (&ElementId, &ElementEntry)> {
        self.map.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn body(n: u128) -> BodyId {
        BodyId(Uuid::from_u128(n))
    }

    fn durable(body_id: u128) -> ElementEntry {
        ElementEntry::new(body(body_id), ElementKind::Face)
            .with_evidence(None, Some(serde_json::json!({ "surface": "plane" })))
    }

    #[test]
    fn retain_durable_drops_only_rows_without_evidence() {
        let mut idx = ElementIndex::new();
        idx.insert(
            ElementId::new("el_row"),
            ElementEntry::new(body(1), ElementKind::Face),
        );
        idx.insert(ElementId::new("el_evidence"), durable(1));
        let mut reserved = durable(1);
        reserved.binding_state = Some(ElementBindingState::Quarantined);
        idx.insert(ElementId::new("el_reserved"), reserved);
        idx.retain_durable();
        assert!(!idx.contains(&ElementId::new("el_row")));
        assert!(idx.contains(&ElementId::new("el_evidence")));
        assert!(idx.contains(&ElementId::new("el_reserved")));
    }

    #[test]
    fn adopt_dormant_keeps_existing_rows_and_ignores_plain_ones() {
        let mut live = ElementIndex::new();
        live.insert(ElementId::new("el_shared"), durable(9));
        live.insert(ElementId::new("el_dormant"), durable(2));
        live.insert(
            ElementId::new("el_row"),
            ElementEntry::new(body(3), ElementKind::Edge),
        );
        let mut base = ElementIndex::new();
        base.insert(
            ElementId::new("el_shared"),
            ElementEntry::new(body(1), ElementKind::Face),
        );
        base.adopt_dormant_from(&live);
        assert_eq!(base.body_of(&ElementId::new("el_shared")), Some(body(1)));
        assert_eq!(base.body_of(&ElementId::new("el_dormant")), Some(body(2)));
        assert!(!base.contains(&ElementId::new("el_row")));
    }

    #[test]
    fn insert_get_remove_and_repartition() {
        let mut idx = ElementIndex::new();
        assert!(idx.is_empty());
        let e = ElementId::new("el_1");
        idx.insert(e.clone(), ElementEntry::new(body(1), ElementKind::Face));
        assert_eq!(idx.body_of(&e), Some(body(1)));
        // Split/merge re-partition: same id, new body — identity unchanged.
        idx.insert(e.clone(), ElementEntry::new(body(2), ElementKind::Face));
        assert_eq!(idx.len(), 1);
        assert_eq!(idx.body_of(&e), Some(body(2)));
        assert!(idx.remove(&e).is_some());
        assert!(idx.is_empty());
    }

    #[test]
    fn anchor_stale_is_additive_and_round_trips() {
        let anchored = |stale: bool| {
            let mut entry = ElementEntry::new(body(1), ElementKind::Face).with_evidence(
                Some(
                    serde_json::from_value(serde_json::json!({"worldPoint": [1.0, 2.0, 3.0]}))
                        .unwrap(),
                ),
                None,
            );
            entry.anchor_stale = stale;
            entry
        };
        let fresh = serde_json::to_value(anchored(false)).unwrap();
        assert!(fresh.get("anchorStale").is_none(), "false is omitted");
        let legacy: ElementEntry = serde_json::from_value(fresh).unwrap();
        assert!(
            !legacy.anchor_stale,
            "a file without the flag loads as fresh"
        );
        let stale = serde_json::to_value(anchored(true)).unwrap();
        assert_eq!(stale["anchorStale"], true);
        let back: ElementEntry = serde_json::from_value(stale).unwrap();
        assert!(back.anchor_stale);
    }

    #[test]
    fn only_anchored_live_entries_are_marked_stale() {
        let mut idx = ElementIndex::new();
        let anchor: AnchorIntent =
            serde_json::from_value(serde_json::json!({"worldPoint": [0.0, 0.0, 0.0]})).unwrap();
        let anchored =
            ElementEntry::new(body(1), ElementKind::Face).with_evidence(Some(anchor.clone()), None);
        let mut reserved = anchored.clone();
        reserved.binding_state = Some(ElementBindingState::Quarantined);
        idx.insert(ElementId::new("el_anchored"), anchored);
        idx.insert(ElementId::new("el_descriptor"), durable(1));
        idx.insert(ElementId::new("el_reserved"), reserved);
        assert_eq!(idx.mark_anchors_stale_where(|id| id != body(1)), 0);
        assert_eq!(idx.mark_anchors_stale_where(|_| true), 1);
        assert_eq!(idx.mark_anchors_stale_where(|_| true), 0, "idempotent");
        let stale = |id: &str| idx.get(&ElementId::new(id)).unwrap().anchor_stale;
        assert!(stale("el_anchored"));
        assert!(!stale("el_descriptor"), "no anchor, nothing to invalidate");
        assert!(!stale("el_reserved"), "a reservation never binds again");
    }

    #[test]
    fn serializes_transparently_as_object_when_non_empty() {
        let mut idx = ElementIndex::new();
        idx.insert(
            ElementId::new("el_1"),
            ElementEntry::new(body(1), ElementKind::Edge),
        );
        let v = serde_json::to_value(&idx).unwrap();
        assert!(v.is_object());
        assert_eq!(v["el_1"]["kind"], "edge");
        let back: ElementIndex = serde_json::from_value(v).unwrap();
        assert_eq!(back, idx);
    }
}
