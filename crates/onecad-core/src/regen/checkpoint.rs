//! Regen checkpoints and their versioned envelopes (SCHEMA §7.7; V1/V2 §4.2).
//!
//! A checkpoint is an **atomic artifact set** for a step (BREP blobs via
//! BinTools, the ElementMap partition JSON, the three signatures and the
//! `historyPrefixHash`), each wrapped in a Rust-readable [`CheckpointEnvelope`].
//! The core stores the **opaque bytes plus the parsed envelope metadata** (SCHEMA
//! §7.7: "core stores bytes + parsed envelope metadata").
//!
//! **Checkpoints are disposable caches (Invariant 7).** An envelope whose
//! versions/fingerprint are incompatible, or whose stored history-prefix hash no
//! longer matches the timeline, is discarded — the planner falls back to an
//! earlier checkpoint or replays from empty. A checkpoint never blocks opening
//! the authoritative JSON, and **correctness never depends on the cache**.

use std::collections::BTreeMap;

use crate::document::body::BodyRegistry;
use crate::document::element_index::{ElementEntry, ElementIndex};
use crate::document::refs::ElementKind;
use crate::ids::{BodyId, ElementId, SnapshotId, WorkerEpoch};

use super::engine::{Diagnostic, StepSignatures};
use super::planner::{HistoryPrefixHash, PlanContext};

/// The current checkpoint artifact-schema version (SCHEMA §7.7
/// `artifactSchemaVersion`).
pub const ARTIFACT_SCHEMA_VERSION: u32 = 1;

/// A checkpoint id (SCHEMA §7.7 `checkpointId`, e.g. `"ckpt_9"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CheckpointId(pub String);

impl CheckpointId {
    /// Wraps a checkpoint id string.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The raw id string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A reference to a checkpoint used as a plan's base (SCHEMA §7.2
/// `baseCheckpoint`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointRef {
    pub step_index: usize,
    pub checkpoint_id: CheckpointId,
}

/// A checkpoint artifact envelope (SCHEMA §7.7). Per-artifact (per body), but the
/// **version axes and fingerprint are shared** across a checkpoint's artifacts,
/// so a single representative envelope drives compatibility in [`CheckpointMeta`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckpointEnvelope {
    pub artifact_schema_version: u32,
    /// The body this artifact serializes.
    pub body: BodyId,
    pub step: usize,
    /// History-prefix hash of the checkpoint's base state.
    pub history_prefix_hash: HistoryPrefixHash,
    pub brep_content_hash: String,
    /// OCCT fingerprint (governs BREP/checkpoint compatibility).
    pub occt_fingerprint: String,
    pub descriptor_version: u32,
    pub resolver_version: u32,
    pub quantization_version: u32,
    /// Legacy persisted envelopes predate typed exact truth; never default them
    /// to the running policy, which would bless an incompatible disposable cache.
    #[serde(default = "legacy_solver_policy")]
    pub solver_policy_version: u32,
    pub signature_version: u32,
    /// The codec that produced the bytes (e.g. `"brep-bintools"`).
    pub codec: String,
    pub size: u64,
    /// Content hash of the bytes (integrity).
    pub content_hash: String,
}

impl CheckpointEnvelope {
    /// Whether this envelope is compatible with the current policy/fingerprint
    /// (SCHEMA §7.7 / §13). An incompatible envelope is discarded — the cache
    /// degrades to replay, never to a wrong result (Invariant 7).
    #[must_use]
    pub fn is_compatible(&self, ctx: &PlanContext) -> bool {
        self.artifact_schema_version == ARTIFACT_SCHEMA_VERSION
            && self.occt_fingerprint == ctx.occt_fingerprint
            && self.descriptor_version == ctx.policy_versions.descriptor
            && self.resolver_version == ctx.policy_versions.resolver
            && self.quantization_version == ctx.policy_versions.quantization
            && self.solver_policy_version == ctx.policy_versions.solver_policy
            && self.signature_version == ctx.policy_versions.signature
    }
}

const fn legacy_solver_policy() -> u32 {
    1
}

/// One stored artifact: the parsed envelope + the opaque bytes (SCHEMA §7.7 —
/// "core stores bytes + parsed envelope metadata").
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckpointArtifact {
    pub envelope: CheckpointEnvelope,
    /// The opaque codec bytes (BREP blob, etc.). The core never interprets them.
    pub bytes: Vec<u8>,
}

/// The atomic artifact set emitted by `SaveCheckpoint` (SCHEMA §7.7).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CheckpointArtifacts {
    pub step: usize,
    /// Per-body artifacts (BREP + envelope).
    pub artifacts: Vec<CheckpointArtifact>,
    /// The ElementMap partition JSON bytes (SCHEMA §7.7 `elementMapPartition`).
    pub element_map_partition: Vec<u8>,
    /// The three step signatures at this checkpoint.
    pub signatures: StepSignatures,
    /// History-prefix hash of the checkpoint's base state.
    pub history_prefix_hash: HistoryPrefixHash,
    /// Rust's half of the checkpoint, added when the runtime adopts the artifacts.
    /// `None`: only the body ids can be restored.
    #[serde(skip)]
    pub context: Option<CheckpointContext>,
}

/// What the worker cannot give back with a checkpoint: who made each body, its ordinal
/// and rank evidence, the lifecycle log, what the steps reported and what they did to
/// the element index. A head published from a checkpoint must carry all of it, exactly
/// as a replay from step 0 would.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CheckpointContext {
    pub bodies: BodyRegistry,
    pub diagnostics_by_step: BTreeMap<usize, Vec<Diagnostic>>,
    /// Where the steps left each element they reference; `None`: consumed.
    pub referenced: BTreeMap<ElementId, Option<(BodyId, ElementKind)>>,
    /// The element index to restore. A replay starts from the live one, so the plan that
    /// selects the checkpoint fills it in ([`rebase_elements`](Self::rebase_elements)).
    pub elements: ElementIndex,
}

impl CheckpointContext {
    /// Does to the `live` index what replaying the checkpoint's steps would.
    pub fn rebase_elements(&mut self, live: &ElementIndex) {
        self.elements = live.clone();
        for (id, left) in &self.referenced {
            let Some((body, kind)) = *left else {
                self.elements.remove(id);
                continue;
            };
            // A binding in the same place keeps the evidence stored since.
            let unmoved = |row: &ElementEntry| row.body == body && row.kind == kind;
            if !self.elements.get(id).is_some_and(unmoved) {
                self.elements
                    .insert(id.clone(), ElementEntry::new(body, kind));
            }
        }
    }
}

impl CheckpointArtifacts {
    /// A representative envelope for compatibility checks (the first artifact's).
    /// All of a checkpoint's artifacts share version axes + fingerprint, so any
    /// one is representative. `None` for a checkpoint with no BREP artifacts.
    #[must_use]
    pub fn representative_envelope(&self) -> Option<&CheckpointEnvelope> {
        self.artifacts.first().map(|a| &a.envelope)
    }

    /// The serialized size this checkpoint is charged for, on both sides: the
    /// envelopes keep it when the bytes themselves are not retained here.
    #[must_use]
    pub fn charged_bytes(&self) -> u64 {
        let bodies: u64 = self.artifacts.iter().map(|a| a.envelope.size).sum();
        bodies + self.element_map_partition.len() as u64
    }
}

/// Cache-level metadata for a stored checkpoint (SCHEMA §7.7 — what the planner
/// browses to pick a base). Carries the representative envelope for compatibility
/// and the stored history-prefix hash for staleness detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointMeta {
    pub id: CheckpointId,
    pub step: usize,
    pub history_prefix_hash: HistoryPrefixHash,
    pub envelope: CheckpointEnvelope,
}

/// Which signature drifted on restore (SCHEMA §7.7 `driftDetail.signature`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftSignature {
    Geometry,
    BodyLifecycle,
    ReferencedBinding,
}

/// Restore drift detail (SCHEMA §7.7 `driftDetail`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftDetail {
    pub signature: DriftSignature,
    pub expected: String,
    pub actual: String,
}

/// `RestoreCheckpoint` result (SCHEMA §7.7).
///
/// Carries the **reconstructed base state** so the executor seeds its scratch
/// from the checkpoint artifacts, not from live session state (review F3): the
/// worker restores the BREP and the ElementMap partition, then returns the body
/// registry and element index they represent. The `base_registry` lifecycle log
/// ends at `checkpoint_step`, so folding the plan's remaining steps onto it
/// appends (never duplicates — the body.rs clear-before-replay contract). A
/// `restored == false` or `drift_detected == true` means the checkpoint is
/// unusable; the executor then falls back to replay-from-0 (review F12).
// No `Eq`: `base_elements` carries the opaque `serde_json::Value` descriptor an
// entry needs to be re-bound after a reopen (DI-4), and that is `PartialEq` only.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreResult {
    pub restored: bool,
    pub snapshot_id: SnapshotId,
    pub drift_detected: bool,
    pub drift_detail: Option<DriftDetail>,
    /// The step the checkpoint represents (its base covers steps `0..=step`).
    pub checkpoint_step: usize,
    /// The restored body registry (log truncated to `checkpoint_step`).
    pub base_registry: BodyRegistry,
    /// The restored element partition index at the checkpoint.
    pub base_elements: ElementIndex,
}

impl RestoreResult {
    /// A successful, drift-free restore of `step` carrying the reconstructed base
    /// registry + element index.
    #[must_use]
    pub fn ok(
        snapshot_id: SnapshotId,
        step: usize,
        base_registry: BodyRegistry,
        base_elements: ElementIndex,
    ) -> Self {
        Self {
            restored: true,
            snapshot_id,
            drift_detected: false,
            drift_detail: None,
            checkpoint_step: step,
            base_registry,
            base_elements,
        }
    }
}

/// A checkpoint loaded from the store (its full artifact set + meta).
#[derive(Debug, Clone, PartialEq)]
pub struct StoredCheckpoint {
    pub meta: CheckpointMeta,
    pub artifacts: CheckpointArtifacts,
}

// ─────────────────────────────────────────────────────────────────────────────
// Store
// ─────────────────────────────────────────────────────────────────────────────

/// A checkpoint cache. Implementations are disposable stores keyed by step; the
/// planner reads [`list`](CheckpointStore::list) to pick an accelerated base.
pub trait CheckpointStore {
    /// All stored checkpoint metadata (order unspecified; the planner picks by
    /// step + compatibility).
    fn list(&self) -> Vec<CheckpointMeta>;

    /// Stores a checkpoint's artifacts at `step`, returning its minted id. A
    /// later save at the same step supersedes the earlier one. Implementations MAY
    /// prune older entries to stay bounded (a checkpoint is disposable).
    fn save(&mut self, step: usize, artifacts: CheckpointArtifacts) -> CheckpointId;

    /// Loads the checkpoint stored at `step`, if any.
    fn load(&self, step: usize) -> Option<StoredCheckpoint>;

    /// Drops every checkpoint at or above `step` — the **truncation** eviction. A
    /// timeline mutation at `step` makes those checkpoints' stored prefix hashes
    /// stale by definition; without this they linger as orphans the planner rejects
    /// on every plan and the cache only ever grows. The edit layer calls it (only the
    /// edit layer knows which step moved).
    fn invalidate_from(&mut self, step: usize);
}

/// How many serialized bytes of checkpoints one document may keep, and how large one
/// that nobody asked for may be. The worker holds the shapes of every retained step, so
/// this bounds its memory too: it erases what Rust stops offering
/// (`SaveCheckpoint.retainSteps`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointBudget {
    /// All retained checkpoints together.
    pub total: u64,
    /// One automatic checkpoint. At most `total`.
    pub automatic: u64,
}

impl CheckpointBudget {
    /// No byte limit (only the ladder bounds the store).
    pub const UNLIMITED: Self = Self {
        total: u64::MAX,
        automatic: u64::MAX,
    };
}

/// How many checkpoints [`InMemoryCheckpointStore`] retains (the ladder width). The
/// worker's `kMaxRetainedCheckpoints` must stay above this plus the step being saved.
const LADDER_WIDTH: usize = 5;

/// A bounded in-memory [`CheckpointStore`] — the vertical-slice default. With **no
/// checkpoints saved, plans replay from 0** (the correct, cache-free baseline).
///
/// Retention is a **geometric ladder** anchored at the highest stored step `head`:
/// `head`, the stored step before it, the nearest stored steps at or below `head/2`
/// and `head/4`, and the earliest available checkpoint. This preserves a fallback when
/// saving begins mid-history while keeping at most [`LADDER_WIDTH`] artifact sets.
///
/// A [`CheckpointBudget`] bounds the bytes on top of that: the lowest steps go first
/// (they save the least replay), the step just stored never goes.
#[derive(Debug)]
pub struct InMemoryCheckpointStore {
    by_step: BTreeMap<usize, Slot>,
    next_id: u64,
    budget: CheckpointBudget,
    /// The size of the last checkpoint seen, retained or not.
    last_size: u64,
}

#[derive(Debug)]
struct Slot {
    checkpoint: StoredCheckpoint,
    /// The worker that holds an automatic checkpoint; `None` for a requested one.
    automatic: Option<WorkerEpoch>,
}

impl Default for InMemoryCheckpointStore {
    fn default() -> Self {
        Self::with_budget(CheckpointBudget::UNLIMITED)
    }
}

impl InMemoryCheckpointStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty store under a byte budget.
    #[must_use]
    pub fn with_budget(budget: CheckpointBudget) -> Self {
        Self {
            by_step: BTreeMap::new(),
            next_id: 0,
            budget,
            last_size: 0,
        }
    }

    /// The serialized bytes the retained checkpoints are charged for.
    #[must_use]
    pub fn retained_bytes(&self) -> u64 {
        self.by_step
            .values()
            .map(|slot| slot.checkpoint.artifacts.charged_bytes())
            .sum()
    }

    /// Whether an automatic checkpoint of at least `expected` bytes is allowed. It is
    /// not once a checkpoint of this document came out too large for one, until a save
    /// shows that the geometry shrank again.
    #[must_use]
    pub fn admits_automatic(&self, expected: u64) -> bool {
        expected.max(self.last_size) <= self.budget.automatic
    }

    /// Evicts until any admissible automatic checkpoint fits. Doing so BEFORE the mint
    /// keeps the worker inside the budget as well: the steps it is told to keep are
    /// read afterwards.
    pub fn make_room_for_automatic(&mut self) {
        self.evict_to(
            self.budget.total.saturating_sub(self.budget.automatic),
            None,
        );
    }

    /// Stores a checkpoint nobody asked for, or drops it (`None`) when it is larger
    /// than the budget allows. The BREP bytes are not kept: only the worker of `epoch`
    /// can restore this checkpoint, and it does so from its own copy.
    pub fn save_automatic(
        &mut self,
        step: usize,
        mut artifacts: CheckpointArtifacts,
        epoch: WorkerEpoch,
    ) -> Option<CheckpointId> {
        self.last_size = artifacts.charged_bytes();
        if self.last_size > self.budget.automatic {
            return None;
        }
        for artifact in &mut artifacts.artifacts {
            artifact.bytes = Vec::new();
        }
        Some(self.insert(step, artifacts, Some(epoch)))
    }

    /// Drops the automatic checkpoints of every worker but `epoch`. They died with it,
    /// and offering one would replace an ordinary replay by the fallback replay of a
    /// failed restore, which resolves references under other rules (SCHEMA §7.2
    /// `checkpointFallbackReplay`).
    pub fn retain_automatic_of(&mut self, epoch: WorkerEpoch) {
        self.by_step
            .retain(|_, slot| slot.automatic.is_none_or(|minted| minted == epoch));
    }

    fn insert(
        &mut self,
        step: usize,
        artifacts: CheckpointArtifacts,
        automatic: Option<WorkerEpoch>,
    ) -> CheckpointId {
        let id = CheckpointId::new(format!("ckpt_{}", self.next_id));
        self.next_id += 1;
        let checkpoint = StoredCheckpoint {
            meta: checkpoint_meta(id.clone(), step, &artifacts),
            artifacts,
        };
        self.by_step.insert(
            step,
            Slot {
                checkpoint,
                automatic,
            },
        );
        self.prune();
        self.evict_to(self.budget.total, Some(step));
        id
    }

    /// Drops the lowest steps until at most `limit` bytes are retained, never `keep`.
    fn evict_to(&mut self, limit: u64, keep: Option<usize>) {
        while self.retained_bytes() > limit {
            let lowest = self.by_step.keys().copied().find(|s| Some(*s) != keep);
            let Some(step) = lowest else {
                return;
            };
            self.by_step.remove(&step);
        }
    }

    /// Prunes to the retention ladder. Anchored at the highest stored step, **never**
    /// at the step just saved: a rollback-save at cursor 4 must not evict a still-valid
    /// step-10 checkpoint (the timeline above 4 is untouched — only
    /// [`invalidate_from`](CheckpointStore::invalidate_from) may drop it).
    fn prune(&mut self) {
        let Some(&head) = self.by_step.keys().next_back() else {
            return;
        };
        let floor = *self
            .by_step
            .keys()
            .next()
            .expect("nonempty checkpoint store");
        // The one before the head serves every further edit of the last feature. It is
        // `head − 1` only when every step was saved.
        let before = self.by_step.range(..head).next_back().map(|(s, _)| *s);
        let mut keep: Vec<usize> = [Some(head), before, Some(floor)]
            .into_iter()
            .flatten()
            .collect();
        for target in [head / 2, head / 4] {
            if let Some(&s) = self.by_step.range(..=target).next_back().map(|(s, _)| s) {
                keep.push(s);
            }
        }
        keep.sort_unstable();
        keep.dedup();
        debug_assert!(keep.len() <= LADDER_WIDTH);
        self.by_step.retain(|s, _| keep.contains(s));
    }
}

/// The planner's view of a checkpoint. The representative envelope stands for all of
/// them (they share version axes); one is synthesized when there is no BREP artifact.
fn checkpoint_meta(
    id: CheckpointId,
    step: usize,
    artifacts: &CheckpointArtifacts,
) -> CheckpointMeta {
    let envelope = artifacts
        .representative_envelope()
        .cloned()
        .unwrap_or_else(|| CheckpointEnvelope {
            artifact_schema_version: ARTIFACT_SCHEMA_VERSION,
            body: BodyId(uuid::Uuid::nil()),
            step,
            history_prefix_hash: artifacts.history_prefix_hash.clone(),
            brep_content_hash: String::new(),
            occt_fingerprint: String::new(),
            descriptor_version: 1,
            resolver_version: 1,
            quantization_version: 1,
            solver_policy_version: crate::regen::engine::SOLVER_POLICY_VERSION,
            signature_version: 1,
            codec: String::new(),
            size: 0,
            content_hash: String::new(),
        });
    CheckpointMeta {
        id,
        step,
        history_prefix_hash: artifacts.history_prefix_hash.clone(),
        envelope,
    }
}

impl CheckpointStore for InMemoryCheckpointStore {
    fn list(&self) -> Vec<CheckpointMeta> {
        self.by_step
            .values()
            .map(|slot| slot.checkpoint.meta.clone())
            .collect()
    }

    fn save(&mut self, step: usize, artifacts: CheckpointArtifacts) -> CheckpointId {
        self.last_size = artifacts.charged_bytes();
        self.insert(step, artifacts, None)
    }

    fn load(&self, step: usize) -> Option<StoredCheckpoint> {
        self.by_step.get(&step).map(|slot| slot.checkpoint.clone())
    }

    fn invalidate_from(&mut self, step: usize) {
        self.by_step.split_off(&step);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regen::engine::{Signature, StepSignatures};
    use crate::regen::planner::PlanContext;

    fn sigs() -> StepSignatures {
        StepSignatures {
            geometry: Signature::new("g"),
            body_lifecycle: Signature::new("b"),
            referenced_binding: Signature::new("r"),
        }
    }

    fn envelope(fp: &str, desc: u32) -> CheckpointEnvelope {
        CheckpointEnvelope {
            artifact_schema_version: ARTIFACT_SCHEMA_VERSION,
            body: BodyId(uuid::Uuid::from_u128(1)),
            step: 2,
            history_prefix_hash: HistoryPrefixHash::new("abc"),
            brep_content_hash: "aa".into(),
            occt_fingerprint: fp.into(),
            descriptor_version: desc,
            resolver_version: 1,
            quantization_version: 1,
            solver_policy_version: crate::regen::engine::SOLVER_POLICY_VERSION,
            signature_version: 1,
            codec: "brep-bintools".into(),
            size: 10,
            content_hash: "bb".into(),
        }
    }

    fn ctx() -> PlanContext {
        PlanContext {
            policy_versions: Default::default(),
            occt_fingerprint: "fp".into(),
        }
    }

    #[test]
    fn compatible_matches_versions_and_fingerprint() {
        assert!(envelope("fp", 1).is_compatible(&ctx()));
        assert!(
            !envelope("other", 1).is_compatible(&ctx()),
            "fingerprint mismatch"
        );
        assert!(
            !envelope("fp", 2).is_compatible(&ctx()),
            "descriptor version mismatch"
        );
    }

    #[test]
    fn missing_legacy_solver_policy_is_one_and_replays() {
        let mut value = serde_json::to_value(envelope("fp", 1)).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .remove("solver_policy_version");
        let legacy: CheckpointEnvelope = serde_json::from_value(value).unwrap();
        assert_eq!(legacy.solver_policy_version, 1);
        assert!(!legacy.is_compatible(&ctx()));
        let mut wrong = envelope("fp", 1);
        wrong.solver_policy_version = 1;
        assert!(!wrong.is_compatible(&ctx()));
    }

    #[test]
    fn store_save_list_load_round_trip() {
        let mut store = InMemoryCheckpointStore::new();
        let artifacts = CheckpointArtifacts {
            step: 2,
            artifacts: vec![CheckpointArtifact {
                envelope: envelope("fp", 1),
                bytes: vec![1, 2, 3],
            }],
            element_map_partition: vec![],
            signatures: sigs(),
            history_prefix_hash: HistoryPrefixHash::new("abc"),
            context: None,
        };
        let id = store.save(2, artifacts);
        let metas = store.list();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].id, id);
        assert_eq!(metas[0].step, 2);
        let loaded = store.load(2).unwrap();
        assert_eq!(loaded.artifacts.artifacts[0].bytes, vec![1, 2, 3]);
        assert!(store.load(5).is_none());
    }

    fn artifacts_at(step: usize) -> CheckpointArtifacts {
        let mut env = envelope("fp", 1);
        env.step = step;
        CheckpointArtifacts {
            step,
            artifacts: vec![CheckpointArtifact {
                envelope: env,
                bytes: vec![step as u8],
            }],
            element_map_partition: vec![],
            signatures: sigs(),
            history_prefix_hash: HistoryPrefixHash::new(format!("h{step}")),
            context: None,
        }
    }

    fn steps(store: &InMemoryCheckpointStore) -> Vec<usize> {
        let mut s: Vec<usize> = store.list().iter().map(|m| m.step).collect();
        s.sort_unstable();
        s
    }

    /// Saving every step keeps the ladder at ≤5 slots, always anchored on the head +
    /// its predecessor, with coarse fallbacks near head/2, head/4 and the floor.
    ///
    /// The mid-rungs **thin out** as the head advances: pruning is greedy, so a step
    /// dropped at head `h` cannot come back to serve `h'/2` later, and a
    /// save-every-step session settles on `{0, 2, head−1, head}`. Bounded memory is
    /// the contract; the deep rungs are best-effort acceleration (Invariant 7 — a
    /// missing checkpoint only ever costs a replay). Pinned here so a future ladder
    /// change is a deliberate one.
    #[test]
    fn ladder_stays_bounded_and_keeps_head_and_floor() {
        let mut store = InMemoryCheckpointStore::new();
        for step in 0..=32 {
            store.save(step, artifacts_at(step));
            let got = steps(&store);
            assert!(
                got.len() <= LADDER_WIDTH,
                "head {step}: ladder must stay ≤{LADDER_WIDTH}, got {got:?}"
            );
            assert_eq!(*got.last().unwrap(), step, "head {step} is always retained");
            assert_eq!(got[0], 0, "the floor checkpoint is always retained");
            if step >= 1 {
                assert!(
                    got.contains(&(step - 1)),
                    "head {step}: the predecessor is retained, got {got:?}"
                );
            }
        }
        assert_eq!(
            steps(&store),
            vec![0, 2, 31, 32],
            "the settled save-every-step ladder at head 32"
        );
    }

    /// The degenerate heads: nothing panics and nothing is over-evicted.
    #[test]
    fn ladder_saturates_at_head_zero_and_one() {
        let mut store = InMemoryCheckpointStore::new();
        store.save(0, artifacts_at(0));
        assert_eq!(steps(&store), vec![0]);
        store.save(1, artifacts_at(1));
        assert_eq!(steps(&store), vec![0, 1]);
    }

    #[test]
    fn nonzero_first_checkpoint_remains_the_floor_through_long_history() {
        let mut store = InMemoryCheckpointStore::new();
        for step in 115..=237 {
            store.save(step, artifacts_at(step));
            let retained = steps(&store);
            assert!(retained.len() <= LADDER_WIDTH, "step {step}: {retained:?}");
            assert!(
                retained.contains(&115),
                "step {step} lost first available checkpoint: {retained:?}"
            );
            assert_eq!(retained.last(), Some(&step));
        }
    }

    #[test]
    fn sparse_floor_follows_earlier_saves_and_explicit_invalidation() {
        let mut store = InMemoryCheckpointStore::new();
        for step in [115, 130, 170, 205, 237] {
            store.save(step, artifacts_at(step));
            let retained = steps(&store);
            assert!(retained.len() <= LADDER_WIDTH, "{retained:?}");
            assert_eq!(retained.first(), Some(&115), "{retained:?}");
            assert_eq!(retained.last(), Some(&step), "{retained:?}");
        }
        store.save(90, artifacts_at(90));
        assert_eq!(steps(&store).first(), Some(&90));
        assert_eq!(steps(&store).last(), Some(&237));
        store.invalidate_from(116);
        assert_eq!(steps(&store), vec![90, 115]);
        store.invalidate_from(115);
        assert_eq!(steps(&store), vec![90]);
        store.invalidate_from(0);
        assert!(steps(&store).is_empty());
        for step in 160..=170 {
            store.save(step, artifacts_at(step));
        }
        assert_eq!(steps(&store).first(), Some(&160));
        assert_eq!(steps(&store).last(), Some(&170));
    }

    /// Review M7: pruning is anchored at the **highest stored step**, never at the step
    /// just written. A rollback-save low in the timeline must not destroy a still-valid
    /// checkpoint above it — only `invalidate_from` may do that.
    #[test]
    fn rollback_save_keeps_the_later_checkpoint() {
        let mut store = InMemoryCheckpointStore::new();
        store.save(0, artifacts_at(0));
        store.save(9, artifacts_at(9));
        store.save(10, artifacts_at(10));
        assert_eq!(steps(&store), vec![0, 9, 10]);
        store.save(4, artifacts_at(4));
        assert_eq!(
            steps(&store),
            vec![0, 4, 9, 10],
            "the step-10 head survives a save at step 4"
        );
    }

    #[test]
    fn invalidate_from_evicts_at_and_above_the_step() {
        let mut store = InMemoryCheckpointStore::new();
        for step in 0..=6 {
            store.save(step, artifacts_at(step));
        }
        assert_eq!(steps(&store), vec![0, 1, 2, 5, 6]);
        store.invalidate_from(2);
        assert_eq!(steps(&store), vec![0, 1], "2, 5, 6 evicted (>= 2)");
        assert!(store.load(2).is_none());
        store.invalidate_from(0);
        assert!(
            steps(&store).is_empty(),
            "invalidate_from(0) clears the cache"
        );
    }

    /// Automatic checkpoints come only from long replays, so the step right below the
    /// head usually has none. Its rung goes to the nearest one below instead: it serves
    /// every further edit of the last feature.
    #[test]
    fn a_sparse_ladder_keeps_the_checkpoint_before_the_head() {
        let mut store = InMemoryCheckpointStore::new();
        for step in [9, 19, 29, 39] {
            store.save(step, artifacts_at(step));
        }
        assert_eq!(steps(&store), vec![9, 19, 29, 39]);
        store.save(49, artifacts_at(49));
        assert_eq!(steps(&store), vec![9, 19, 39, 49]);
    }

    const BUDGET: CheckpointBudget = CheckpointBudget {
        total: 100,
        automatic: 40,
    };
    const WORKER: WorkerEpoch = WorkerEpoch(1);

    fn sized(step: usize, bytes: u64) -> CheckpointArtifacts {
        let mut artifacts = artifacts_at(step);
        artifacts.artifacts[0].envelope.size = bytes;
        artifacts
    }

    /// What the driver does around one automatic mint.
    fn mint(store: &mut InMemoryCheckpointStore, step: usize, bytes: u64) -> bool {
        store.make_room_for_automatic();
        assert!(store.retained_bytes() + BUDGET.automatic <= BUDGET.total);
        store
            .save_automatic(step, sized(step, bytes), WORKER)
            .is_some()
    }

    #[test]
    fn retained_bytes_never_pass_the_budget_and_the_lowest_steps_go_first() {
        let mut store = InMemoryCheckpointStore::with_budget(BUDGET);
        for (step, bytes, kept) in [
            (9, 10, vec![9]),
            (19, 20, vec![9, 19]),
            (29, 30, vec![9, 19, 29]),
            (39, 35, vec![9, 19, 29, 39]),
            (49, 40, vec![39, 49]),
        ] {
            assert!(mint(&mut store, step, bytes));
            assert_eq!(steps(&store), kept, "after step {step}");
            assert!(store.retained_bytes() <= BUDGET.total);
        }
    }

    #[test]
    fn an_oversized_answer_is_dropped_and_not_asked_for_again() {
        let mut store = InMemoryCheckpointStore::with_budget(BUDGET);
        assert!(mint(&mut store, 9, 40));
        assert!(store.admits_automatic(40) && !store.admits_automatic(41));

        assert!(!mint(&mut store, 19, 41));
        assert_eq!(steps(&store), vec![9]);
        assert!(
            !store.admits_automatic(0),
            "the next one would not fit either"
        );

        store.save(29, sized(29, 12));
        assert!(store.admits_automatic(0), "the geometry shrank again");
    }

    /// A save the user asked for is kept whatever it weighs, alone if it has to be.
    #[test]
    fn a_requested_checkpoint_outlives_the_budget() {
        let mut store = InMemoryCheckpointStore::with_budget(BUDGET);
        assert!(mint(&mut store, 9, 30));
        store.save(19, sized(19, 500));
        assert_eq!(steps(&store), vec![19]);
        assert!(!store.admits_automatic(0));
    }

    #[test]
    fn automatic_checkpoints_leave_with_the_worker_that_holds_them() {
        let mut store = InMemoryCheckpointStore::with_budget(BUDGET);
        store.save(9, sized(9, 10));
        assert!(mint(&mut store, 19, 10));
        assert_eq!(store.load(9).unwrap().artifacts.artifacts[0].bytes, [9]);
        let held_by_worker = store.load(19).unwrap().artifacts;
        assert!(held_by_worker.artifacts[0].bytes.is_empty());
        assert_eq!(held_by_worker.charged_bytes(), 10);

        store.retain_automatic_of(WORKER);
        assert_eq!(steps(&store), vec![9, 19]);
        store.retain_automatic_of(WorkerEpoch(2));
        assert_eq!(steps(&store), vec![9], "the requested one stays on offer");
    }

    /// The four things a replay of the checkpoint's steps can do to a live row.
    #[test]
    fn rebasing_does_to_the_live_index_what_the_steps_would() {
        let id = |name: &str| ElementId::new(name);
        let body = |n: u128| BodyId(uuid::Uuid::from_u128(n));
        let picked = |n: u128| {
            let evidence = Some(serde_json::json!({"area": 1.0}));
            ElementEntry::new(body(n), ElementKind::Face).with_evidence(None, evidence)
        };
        let mut live = ElementIndex::new();
        live.insert(id("el_stays"), picked(1));
        live.insert(id("el_moves"), picked(1));
        live.insert(id("el_consumed"), picked(1));
        live.insert(id("el_unrelated"), picked(3));

        let face = |n: u128| Some((body(n), ElementKind::Face));
        let mut context = CheckpointContext {
            referenced: BTreeMap::from([
                (id("el_stays"), face(1)),
                (id("el_moves"), face(2)),
                (id("el_consumed"), None),
                (id("el_returns"), face(1)),
            ]),
            ..CheckpointContext::default()
        };
        context.rebase_elements(&live);

        let bare = |n: u128| ElementEntry::new(body(n), ElementKind::Face);
        let rebased = &context.elements;
        assert_eq!(rebased.get(&id("el_stays")), Some(&picked(1)));
        assert_eq!(rebased.get(&id("el_moves")), Some(&bare(2)));
        assert_eq!(rebased.get(&id("el_consumed")), None);
        assert_eq!(rebased.get(&id("el_returns")), Some(&bare(1)));
        assert_eq!(rebased.get(&id("el_unrelated")), Some(&picked(3)));
    }
}
