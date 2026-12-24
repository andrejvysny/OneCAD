//! Plan compilation — the pure, deterministic core of regen.
//!
//! [`RegenPlanner::plan`] is a **pure function** of (timeline, dependency graph,
//! available checkpoints, request): same inputs ⇒ byte-identical [`RegenPlan`] and
//! [`HistoryPrefixHash`] (Invariant 5; golden test `planner_is_deterministic`).
//! The plan is a value object the executor converts to a
//! [`PlanRequest`](super::engine::PlanRequest) for the worker.
//!
//! ## History-prefix hash (geometry-relevant wire-op form)
//!
//! [`history_prefix_hash`] fingerprints a timeline prefix as **SHA-256 over the
//! newline-joined canonical wire-op form of each op** (lowercase hex; the empty
//! prefix is the SHA-256 anchor `e3b0c442…`). The canonical form of one op is the
//! `serde_json` string of a `BTreeMap` (sorted keys ⇒ deterministic across
//! runs/platforms) carrying exactly the **geometry-relevant** fields:
//!
//! * `opId` — the op's [`RecordId`](crate::ids::RecordId) string,
//! * `opType` — the operation tag,
//! * `stepIndex` — its position in the from-0 prefix,
//! * `inputs` — the derived [`OperationInputs`] (bodies/sketches/elements),
//! * `params` — the op's typed params,
//! * `determinism` — the reproducibility policy.
//!
//! It **excludes record-level cosmetics** — `name`, record-level `extra`, and the
//! `suppressed` flag — so a **rename (or any cosmetic edit) never invalidates a
//! checkpoint**, while any geometry-affecting edit does (checkpoint staleness
//! detection). Suppression is modeled by *omitting* an op from the hashed sequence
//! entirely, never by a flag in the hashed content: a suppressed record contributes
//! **no line**, and the surviving records keep their **true timeline `stepIndex`**
//! (so the gap is visible in the hashed content and toggling suppression changes the
//! hash). Omission and the planner's op filter are ONE rule and must move together —
//! the worker echoes hashes computed over the suppressed-free op sequence, so a
//! suppression-inclusive `history_prefix_hash` would reject every checkpoint at or
//! after a suppressed step forever.
//!
//! Rust is the sole hash authority (X-WP1): the worker treats `expectedBaseHash`
//! and `prefixHashes` as **opaque tokens** it stores/compares/echoes but never
//! recomputes.
//!
//! ### Base vs cumulative prefixes
//!
//! * `expected_base_hash` = [`history_prefix_hash`]`(&records[0..start_step])` —
//!   the fingerprint of the base the worker restores/replays before the first
//!   executed op, and the value a **checkpoint envelope stores** (SCHEMA §7.7): a
//!   checkpoint at step `k` is usable only while its stored hash equals
//!   `history_prefix_hash(&records[0..=k])`, so any edit at/before `k` invalidates
//!   it.
//! * `prefix_hashes[i]` = the running hash **after executing planned op `i`** —
//!   the base lines extended by the canonical lines of `planned_ops[0..=i]`.
//!   Because `planned_ops` already skips suppressed steps, `prefix_hashes` is
//!   indexed by **execution order** (0-based over executed ops), NOT by timeline
//!   step index — a suppressed step leaves a gap in the hashed `stepIndex` values
//!   but no gap in the `prefix_hashes` vector. The worker echoes
//!   `prefix_hashes[last executed]` (or `expected_base_hash` for a base-only
//!   prepare) as `PlanPrepared.historyPrefixHash`; the executor verifies that
//!   opaque echo (X-WP1 item 2 / review F9).

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::document::record::{
    DeterminismSettings, KnownOperation, Operation, OperationInputs, OperationRecord,
};
use crate::history::{DependencyGraph, Timeline};
use crate::ids::{DocumentRevision, JobId, WorkerEpoch};

use super::checkpoint::{CheckpointMeta, CheckpointRef};
use super::engine::{PlanArtifacts, PlanRequest, PlannedOp, PolicyVersions};

// ─────────────────────────────────────────────────────────────────────────────
// History-prefix hash
// ─────────────────────────────────────────────────────────────────────────────

/// A deterministic fingerprint of a timeline prefix — SHA-256 over canonical
/// record lines, lowercase hex (SCHEMA §7.2 `expectedBaseHash` / §7.7
/// `historyPrefixHash`). See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct HistoryPrefixHash(pub String);

impl HistoryPrefixHash {
    /// Wraps a hex hash string.
    #[must_use]
    pub fn new(hex: impl Into<String>) -> Self {
        Self(hex.into())
    }

    /// The raw hex string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The fingerprint of the **empty** prefix (SHA-256 of zero bytes) — the
    /// base hash of a replay-from-0 plan.
    #[must_use]
    pub fn empty() -> Self {
        history_prefix_hash(&[])
    }
}

impl std::fmt::Display for HistoryPrefixHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Computes the [`HistoryPrefixHash`] of `records` (a timeline prefix, indexed
/// from timeline step 0).
///
/// Each record is reduced to its **geometry-relevant canonical wire-op form**
/// ([`wire_op_line`]) — cosmetic fields (`name`, record `extra`, `suppressed`) are
/// excluded — joined with `\n` and SHA-256'd. Callers pass a prefix that starts at
/// timeline index 0 so each record's `stepIndex` equals its enumerate position.
///
/// **Suppressed records contribute no line** (they never execute, so they are not
/// part of the geometry this prefix fingerprints), while the survivors keep their
/// TRUE timeline index as `stepIndex` — the same indices
/// [`RegenPlanner::plan`] stamps on its [`PlannedOp`]s, which is what keeps this
/// hash equal to the running `prefix_hashes` the worker echoes back.
#[must_use]
pub fn history_prefix_hash(records: &[OperationRecord]) -> HistoryPrefixHash {
    hash_wire_lines(
        records
            .iter()
            .enumerate()
            .filter(|(_, rec)| !rec.suppressed)
            .map(|(i, rec)| wire_op_line(i, rec)),
    )
}

/// One record's content fingerprint: its [`wire_op_line`] with the step index
/// left out, so renumbering a record is not a content change. Suppression is not
/// part of it either; callers compare the flag (ONECAD-542 anchor staleness).
#[must_use]
pub fn record_content_hash(record: &OperationRecord) -> HistoryPrefixHash {
    hash_wire_lines(std::iter::once(wire_op_line(0, record)))
}

/// SHA-256 over `\n`-joined canonical lines, lowercase hex. An empty iterator
/// yields the SHA-256-of-nothing anchor (`e3b0c442…`).
fn hash_wire_lines(lines: impl Iterator<Item = String>) -> HistoryPrefixHash {
    let mut running = RunningHash::default();
    for line in lines {
        running.push(&line);
    }
    running.current()
}

/// SHA-256 over `\n`-joined lines that can be read after any line. Every prefix of a
/// timeline is a prefix of one byte stream, so one pass yields all of their hashes.
#[derive(Default)]
struct RunningHash {
    hasher: Sha256,
    started: bool,
}

impl RunningHash {
    fn push(&mut self, line: &str) {
        if std::mem::replace(&mut self.started, true) {
            self.hasher.update(b"\n");
        }
        #[cfg(test)]
        tests::prefix_hash::count_hashed_line();
        self.hasher.update(line.as_bytes());
    }

    fn current(&self) -> HistoryPrefixHash {
        HistoryPrefixHash(hex_lower(&self.hasher.clone().finalize()))
    }
}

/// The running hash after every step of `records` (a prefix from timeline step 0).
/// With `executes` = "not suppressed", entry `i` is
/// [`history_prefix_hash`]`(&records[..=i])`; a step that does not execute repeats the
/// hash before it.
fn hashes_after_each_step(
    records: &[OperationRecord],
    executes: impl Fn(&OperationRecord) -> bool,
) -> Vec<HistoryPrefixHash> {
    let mut running = RunningHash::default();
    records
        .iter()
        .enumerate()
        .map(|(step, record)| {
            if executes(record) {
                running.push(&wire_op_line(step, record));
            }
            running.current()
        })
        .collect()
}

/// The geometry-relevant canonical wire-op form of a full [`OperationRecord`] at
/// timeline `step_index`.
fn wire_op_line(step_index: usize, rec: &OperationRecord) -> String {
    let (op_type, params) = op_type_and_params(&rec.op);
    wire_line(
        &rec.record_id.to_string(),
        op_type,
        step_index,
        &rec.inputs,
        params,
        &rec.determinism,
    )
}

/// Builds the sorted-key (`BTreeMap`) canonical JSON string for one op. Field set
/// is fixed and geometry-relevant; sorted keys make it deterministic.
fn wire_line(
    op_id: &str,
    op_type: Value,
    step_index: usize,
    inputs: &OperationInputs,
    params: Value,
    determinism: &DeterminismSettings,
) -> String {
    let mut m: BTreeMap<&str, Value> = BTreeMap::new();
    m.insert("opId", Value::String(op_id.to_owned()));
    m.insert("opType", op_type);
    m.insert("stepIndex", Value::from(step_index));
    m.insert(
        "inputs",
        serde_json::to_value(inputs).unwrap_or(Value::Null),
    );
    m.insert("params", params);
    m.insert(
        "determinism",
        serde_json::to_value(determinism).unwrap_or(Value::Null),
    );
    serde_json::to_string(&m).unwrap_or_default()
}

/// Splits an [`Operation`] into `(opType, params)` for the canonical form. A
/// Known op contributes its `{opType, params}`; an Opaque frozen node contributes
/// its `opType` plus its remaining raw payload as `params` (lossless — an edit to
/// a frozen node still changes the hash).
///
/// **A Known op's registered `Scalar` expressions are stripped first**
/// ([`KnownOperation::clear_scalar_exprs`]). The hash fingerprints GEOMETRY, and
/// an expression is authoring: a `distance` of `{value: 20, expr: "w*2"}` builds
/// exactly the solid a literal `{value: 20}` builds, so the two must hash the
/// same. Without the strip, replacing `w*2` with the number 20 would invalidate
/// every checkpoint from that step down and rebuild identical geometry — and the
/// worker, which receives the same stripped params
/// (`worker::wire::lower_operation`), would be rebuilding from a payload the
/// hash did not describe. The records this runs over are the substitution pass's
/// EFFECTIVE COPIES, so `value` is already the evaluated number.
///
/// Rust remains the sole hash authority: this is the canonical form's own rule,
/// not a wire concession, and it is pinned by
/// `regen_planner::an_expression_bound_scalar_hashes_as_the_literal_it_evaluates_to`.
///
/// [`Operation::Opaque`] is UNTOUCHED — a frozen node's raw payload is opaque by
/// definition (an `expr` key inside one is not a `Scalar` this core understands),
/// and rewriting it would break the byte-stable round-trip that makes it frozen.
fn op_type_and_params(op: &Operation) -> (Value, Value) {
    match op {
        Operation::Known(known) => {
            let mut stripped = known.clone();
            stripped.clear_scalar_exprs();
            let op_val = serde_json::to_value(Operation::Known(stripped)).unwrap_or(Value::Null);
            let t = op_val.get("opType").cloned().unwrap_or(Value::Null);
            let p = op_val.get("params").cloned().unwrap_or(Value::Null);
            (t, p)
        }
        Operation::Opaque(_) => {
            let op_val = serde_json::to_value(op).unwrap_or(Value::Null);
            let mut obj = op_val.as_object().cloned().unwrap_or_default();
            let t = obj.remove("opType").unwrap_or(Value::Null);
            (t, Value::Object(obj))
        }
    }
}

/// The `(expected_base_hash, prefix_hashes)` pair for a plan whose base is
/// `records[0..start_step]` and whose executed slice is `planned_ops`, read out of
/// `after_step` ([`hashes_after_each_step`] under the plan's own op filter).
/// `prefix_hashes[i]` is the running hash after `planned_ops[i]`.
fn compute_hashes(
    after_step: &[HistoryPrefixHash],
    start_step: usize,
    planned_ops: &[PlannedOp],
) -> (HistoryPrefixHash, Vec<HistoryPrefixHash>) {
    let expected_base_hash = match start_step.checked_sub(1) {
        Some(last_restored) => after_step[last_restored].clone(),
        None => HistoryPrefixHash::empty(),
    };
    let prefix_hashes = planned_ops
        .iter()
        .map(|op| after_step[op.step_index].clone())
        .collect();
    (expected_base_hash, prefix_hashes)
}

/// Lowercase-hex encodes bytes (SCHEMA §2 hash form).
fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

// ─────────────────────────────────────────────────────────────────────────────
// Request / plan value objects
// ─────────────────────────────────────────────────────────────────────────────

/// What regen to compute (V1/V2 §4.1 entrypoints).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegenRequest {
    /// Regenerate up to and including step `k` — the fast preview for a
    /// rollback edit (`RegenToStep(k)`). The edit is at `k`, so `k` is dirty and
    /// must be executed; a checkpoint may accelerate the base up to `k−1`.
    ToStep(usize),
    /// Regenerate `[from, applied_end]` — the commit path (`RegenToEnd(from)`).
    ToEnd { from: usize },
    /// Regenerate `[from, applied_end]` for a **revert** (undo / redo) — identical
    /// work to [`ToEnd`](Self::ToEnd), but it makes NO SCHEMA §7.2 `editedFrom`
    /// claim (see [`edited_from`](Self::edited_from)).
    ///
    /// The variant exists solely to carry that origin. An undo threads a real dirty
    /// floor (HISTORY-HARDEN H8) instead of the old blind `ToEnd { from: 0 }`, and
    /// a `from > 0` on the `ToEnd` variant is *defined* to mean "an upstream content
    /// edit happened at `from`" — which would arm the H6a congruent-twin veto on
    /// every undo. A revert is the opposite of an edit: it restores the very state
    /// the stored anchors were authored against, so claiming an edit there would
    /// make symmetric geometry un-resolvable after any undo.
    RevertToEnd { from: usize },
}

impl RegenRequest {
    /// The plan's OPTIONAL `editedFrom` (SCHEMA §7.2): the timeline step of the
    /// upstream CONTENT edit that triggered this regen, or `None` for "no edit
    /// context / no claim".
    ///
    /// Only the **edit lane** carries it. `SchedulerHandle::handle` maps a
    /// [`RegenHint::ToEnd`](crate::edit::RegenHint::ToEnd) — emitted by
    /// `UpdateOperationParams` / `EditOperationInput` / `AddOperation` /
    /// `RemoveOperation` / suppression — to `ToEnd { from = dirty.from }`, and
    /// `DirtyRange::from` IS the index of the record the command edited.
    ///
    /// **`from == 0` is claimed too** (kernel-hardening WP-A, 2026-09-02). A
    /// base-sketch edit and every variable edit dirty the timeline from step 0, and
    /// those are exactly the edits that move geometry out from under every stored
    /// anchor — the class the H6a veto exists for.
    ///
    /// **The no-edit lanes do NOT ride this variant.** `open_document`,
    /// `import_step`, a new document and a worker restart all reach the scheduler
    /// through `api::enqueue_initial_regen_if_current`, which mints
    /// [`RevertToEnd { from: 0 }`](Self::RevertToEnd) and therefore claims nothing;
    /// undo/redo ride the same variant over their own dirty floor. This used to say
    /// those lanes were safe under a `ToEnd { from: 0 }` claim because a from-0
    /// replay leaves the true element ANCHOR-EXACT and SCHEMA §10's veto let the
    /// anchor decide. That carve-out is GONE: resolver v6 refuses a descriptor tie
    /// downstream of `editedFrom` whatever the anchor says, and an anchor-only ref
    /// (no `intent.descriptor`) ties against every candidate by construction — so a
    /// no-edit lane that claimed `editedFrom: 0` would now blanket-refuse the very
    /// refs it was replaying. The variant is the contract; do not "simplify" a
    /// no-edit lane back onto `ToEnd`.
    ///
    /// `ToStep` previews never carry it — a preview resolves against the state it is
    /// previewing, and its result is never published.
    ///
    /// [`RevertToEnd`](Self::RevertToEnd) never carries it either, **whatever its
    /// `from`**: an undo/redo restores the state the anchors were authored against,
    /// so an edit claim there would veto every congruent-twin resolution the revert
    /// is supposed to reproduce exactly.
    ///
    /// This is the request's OWN claim. The document runtime may lower or add one:
    /// for an edit no publish covered, and for an op input an edit already made
    /// ambiguous (SCHEMA §7.2).
    #[must_use]
    pub fn edited_from(self) -> Option<usize> {
        match self {
            Self::ToEnd { from } => Some(from),
            Self::ToStep(_) | Self::RevertToEnd { .. } => None,
        }
    }
}

/// The context a plan validates checkpoints against (SCHEMA §7.7 / §13 version
/// axes). A checkpoint envelope is only usable when these match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanContext {
    pub policy_versions: PolicyVersions,
    /// The current OCCT fingerprint (governs BREP/checkpoint compatibility).
    pub occt_fingerprint: String,
}

/// An immutable, deterministic regen plan (V1/V2 §4.3). Converted to a
/// [`PlanRequest`] for the worker via [`RegenPlan::into_request`].
#[derive(Debug, Clone, PartialEq)]
pub struct RegenPlan {
    /// First timeline step the worker will **execute** (the base is everything
    /// before it). `= restore.step + 1` when a checkpoint is chosen, else `0`.
    pub start_step: usize,
    /// The inclusive last step the plan targets.
    pub target_step: usize,
    /// The checkpoint (if any) whose restored state is the base
    /// (`None` ⇒ replay-from-0, the naive vertical-slice default).
    pub restore: Option<CheckpointRef>,
    /// The ordered op slice — `records[start_step..=target_step]` in **timeline
    /// order**, with suppressed records skipped (survivors keep their `step_index`).
    pub planned_ops: Vec<PlannedOp>,
    /// History-prefix hash of `records[0..start_step]` — the plan's
    /// `expected_base_hash`.
    pub expected_base_hash: HistoryPrefixHash,
    /// Cumulative per-executed-op prefix hashes: `prefix_hashes[i]` is the hash
    /// **after executing `planned_ops[i]`** (X-WP1). Length == `planned_ops.len()`;
    /// indexed by execution order (suppressed steps are absent — see the module
    /// docs). The worker echoes the entry for its last executed op as an opaque
    /// token; the executor verifies the echo.
    pub prefix_hashes: Vec<HistoryPrefixHash>,
}

impl RegenPlan {
    /// True iff there is nothing to execute (empty applied timeline, or a target
    /// that skips no work).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.planned_ops.is_empty()
    }

    /// Converts to a worker [`PlanRequest`], stamping the fencing tokens, policy
    /// versions and requested artifacts (the app/scheduler supplies these).
    #[must_use]
    pub fn into_request(
        self,
        job_id: JobId,
        document_revision: DocumentRevision,
        worker_epoch: WorkerEpoch,
        policy_versions: PolicyVersions,
        artifacts: PlanArtifacts,
    ) -> PlanRequest {
        PlanRequest {
            job_id,
            document_revision,
            worker_epoch,
            expected_base_hash: self.expected_base_hash,
            prefix_hashes: self.prefix_hashes,
            base_checkpoint: self.restore,
            // The app attaches the stored artifacts post-plan (the pure planner has no
            // store); `None` here ⇒ the executor's restore reports `restored:false`
            // and falls back to replay-from-0 unless the app fills it in.
            base_checkpoint_artifacts: None,
            ops: self.planned_ops,
            policy_versions,
            target_step: self.target_step,
            artifacts,
            // "No edit context" by default — a plan does not know WHY it was
            // compiled. The caller that owns the triggering `RegenRequest` stamps it
            // via `PlanRequest::with_edited_from` (SCHEMA §7.2).
            edited_from: None,
            // Likewise: only the executor's F12 fallback may claim this, and it
            // stamps it via `PlanRequest::as_checkpoint_fallback_replay`.
            checkpoint_fallback_replay: false,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// The planner
// ─────────────────────────────────────────────────────────────────────────────

/// Compiles [`RegenPlan`]s. Stateless — [`RegenPlanner::plan`] is a pure function.
#[derive(Debug, Default, Clone, Copy)]
pub struct RegenPlanner;

impl RegenPlanner {
    /// Compiles a plan (V1/V2 §4.3 algorithm, checkpoint-accelerated).
    ///
    /// `graph` is accepted for parity with the V1/V2 pipeline (future
    /// dirty-closure narrowing); the strict-linear timeline prefix is
    /// authoritative for the deterministic op order here, so it is currently
    /// consulted only to keep the signature stable — the linear order IS the
    /// dependency order for a linear timeline.
    ///
    /// Algorithm:
    /// 1. Resolve `requested_start` and `target` from the request, clamped to the
    ///    **applied** prefix `[0, cursor)`.
    /// 2. Choose the highest-step checkpoint that (a) sits at `≤ requested_start −
    ///    1` (a checkpoint at or after the dirty floor is stale), (b) is
    ///    envelope-compatible with `ctx`, and (c) whose stored history-prefix
    ///    hash equals `history_prefix_hash(&records[0..=cp.step])`. None ⇒
    ///    replay-from-0.
    /// 3. `start_step = restore.map(step + 1).unwrap_or(0)`.
    /// 4. `planned_ops = records[start_step..=target]` minus **suppressed records**.
    ///    The predicate is the RECORD flag, never [`StepState::Suppressed`]: the
    ///    record is the single source of truth and the step state is derived
    ///    (display) only. It must stay identical to the one
    ///    [`history_prefix_hash`] applies, or the base hash would describe an op
    ///    sequence the plan never executes.
    ///
    /// [`StepState::Suppressed`]: crate::history::StepState::Suppressed
    /// 5. `expected_base_hash = history_prefix_hash(&records[0..start_step])`.
    #[must_use]
    pub fn plan(
        timeline: &Timeline,
        graph: &DependencyGraph,
        checkpoints: &[CheckpointMeta],
        request: RegenRequest,
        ctx: &PlanContext,
    ) -> RegenPlan {
        Self::plan_with_ceiling(timeline, graph, checkpoints, request, ctx, None)
    }

    /// [`plan`](Self::plan) with an inclusive **execution ceiling**: no step above
    /// `ceiling` is planned, whatever the request asks for.
    ///
    /// The ceiling is how the SCHEMA §7.3 `TransformBody` edit-safety gate is
    /// enforced. A seeded `NeedsRepair` step's refs must re-resolve through the
    /// repair flow, never by a regen that silently re-scores them, so the caller
    /// passes `first_seeded_step − 1`: the plan stops strictly before the gated
    /// step and the publish is `≤ m−1` — the same shape every other NeedsRepair
    /// early stop takes (Invariant 6). Loud truncation beats a silent wrong bind.
    ///
    /// `None` ⇒ no ceiling (the plain [`plan`](Self::plan) behaviour). A ceiling
    /// below the plan's start yields an EMPTY plan (nothing may legally execute),
    /// which the caller reports as a no-op.
    #[must_use]
    pub fn plan_with_ceiling(
        timeline: &Timeline,
        graph: &DependencyGraph,
        checkpoints: &[CheckpointMeta],
        request: RegenRequest,
        ctx: &PlanContext,
        ceiling: Option<usize>,
    ) -> RegenPlan {
        let _ = graph; // reserved (see doc): linear order is authoritative here.
        let records = timeline.records();
        let applied = timeline.cursor(); // records[0, applied) are applied.

        // ── (1) requested_start + target, clamped into the applied prefix ──────
        let (requested_start, target) = match request {
            RegenRequest::ToStep(k) => (k, k),
            // A revert plans exactly like a commit; only its `editedFrom` claim differs.
            RegenRequest::ToEnd { from } | RegenRequest::RevertToEnd { from } => {
                (from, applied.saturating_sub(1))
            }
        };

        // Nothing applied, or a request that starts past the applied end: empty
        // plan (no work). `target` is pinned to the last applied index for a
        // well-formed (start > target) empty plan.
        if applied == 0 || requested_start >= applied {
            let last = applied.saturating_sub(1);
            return RegenPlan {
                start_step: last,
                target_step: last,
                restore: None,
                planned_ops: Vec::new(),
                expected_base_hash: history_prefix_hash(&records[0..applied]),
                prefix_hashes: Vec::new(),
            };
        }
        let target = target.min(applied - 1);
        // The edit-safety ceiling clamps the target (never the start): steps at or
        // above a seeded gate MUST NOT execute.
        let target = ceiling.map_or(target, |c| target.min(c));

        // One pass serves the checkpoint comparisons and the plan's own hashes. It
        // reaches the dirty floor even when the gate stops the target below it: a
        // checkpoint in between may still be the base.
        let after_step = hashes_after_each_step(&records[..=target.max(requested_start)], |rec| {
            !rec.suppressed
        });

        // ── (2)/(3) checkpoint selection ───────────────────────────────────────
        let ceiling = requested_start.checked_sub(1); // stale at/after the floor.
        let restore_meta = ceiling.and_then(|ceil| {
            choose_checkpoint(checkpoints, records, &after_step, ceil, target, ctx)
        });
        let start_step = restore_meta.map_or(0, |m| m.step + 1);
        let restore = restore_meta.map(|m| CheckpointRef {
            step_index: m.step,
            checkpoint_id: m.id.clone(),
        });

        // ── (4) op slice, skipping suppressed steps (they keep their index) ────
        let planned_ops: Vec<PlannedOp> = (start_step..=target)
            .filter_map(|i| records.get(i).map(|rec| (i, rec)))
            .filter(|(_, rec)| !rec.suppressed)
            .map(|(i, rec)| planned_op(i, rec))
            .collect();

        // ── (5) base hash + cumulative executed-op prefix hashes ───────────────
        let (expected_base_hash, prefix_hashes) =
            compute_hashes(&after_step, start_step, &planned_ops);

        RegenPlan {
            start_step,
            target_step: target,
            restore,
            planned_ops,
            expected_base_hash,
            prefix_hashes,
        }
    }

    /// Rebuilds a plan as an equivalent **replay-from-0** plan for the same target
    /// (review F12 / Invariant 7 fallback): `start_step = 0`, no checkpoint, the
    /// full op slice `records[0..=target_step]` minus suppressed steps, and
    /// recomputed hashes. The executor calls this when a checkpoint-based plan
    /// fails at restore/execution **before any step event** (or restore reports
    /// drift), so an unusable cache degrades performance, never correctness.
    #[must_use]
    pub fn without_checkpoint(timeline: &Timeline, target_step: usize) -> RegenPlan {
        Self::without_checkpoint_excluding(timeline, target_step, &BTreeSet::new())
    }

    /// [`without_checkpoint`](Self::without_checkpoint) with an extra set of
    /// records the plan must SKIP — the WP-D1 isolation pass.
    ///
    /// The exclusion is **ephemeral**: a parameter of this one plan, never the
    /// record's `suppressed` flag (that is user state and rides undo) and never
    /// [`StepState::Suppressed`], which the frontend cannot tell apart from a user
    /// suppression. An excluded step is reported `Dirty`, like any step that did
    /// not execute.
    ///
    /// **From step 0, always.** That is what makes the extra exclusion legal
    /// against the §4.3 rule that the planner's op filter must stay identical to
    /// the one [`history_prefix_hash`] applies: with `start_step == 0` the base is
    /// the EMPTY prefix (the SHA-256-of-nothing anchor), so it cannot describe an
    /// op sequence this plan does not execute, and decision D5 keeps a from-0 plan
    /// base-valid. `prefix_hashes` is built from `planned_ops` by
    /// [`compute_hashes`] and echoed by execution order, so dropping ops moves
    /// both sides together — no wire, SCHEMA or fixture change.
    ///
    /// [`StepState::Suppressed`]: crate::history::StepState::Suppressed
    #[must_use]
    pub fn without_checkpoint_excluding(
        timeline: &Timeline,
        target_step: usize,
        excluded: &BTreeSet<crate::ids::RecordId>,
    ) -> RegenPlan {
        let records = timeline.records();
        let applied = timeline.cursor();
        if applied == 0 {
            return RegenPlan {
                start_step: 0,
                target_step: 0,
                restore: None,
                planned_ops: Vec::new(),
                expected_base_hash: HistoryPrefixHash::empty(),
                prefix_hashes: Vec::new(),
            };
        }
        let target = target_step.min(applied - 1);
        let executes =
            |rec: &OperationRecord| !rec.suppressed && !excluded.contains(&rec.record_id);
        let planned_ops: Vec<PlannedOp> = (0..=target)
            .filter_map(|i| records.get(i).map(|rec| (i, rec)))
            .filter(|(_, rec)| executes(rec))
            .map(|(i, rec)| planned_op(i, rec))
            .collect();
        let after_step = hashes_after_each_step(&records[..=target], executes);
        let (expected_base_hash, prefix_hashes) = compute_hashes(&after_step, 0, &planned_ops);
        RegenPlan {
            start_step: 0,
            target_step: target,
            restore: None,
            planned_ops,
            expected_base_hash,
            prefix_hashes,
        }
    }
}

/// Builds a [`PlannedOp`] from a record at `step` (input refs verbatim from the
/// record; determinism policy copied).
fn planned_op(step: usize, rec: &OperationRecord) -> PlannedOp {
    PlannedOp {
        record_id: rec.record_id,
        step_index: step,
        operation: rec.op.clone(),
        inputs: rec.inputs.clone(),
        determinism: rec.determinism.clone(),
    }
}

/// Selects the highest-step checkpoint usable as a base: `step ≤ ceiling`,
/// envelope-compatible with `ctx`, prefix-hash-matching the current records
/// (`after_step`, which covers `ceiling`), and leaving every sketch its executed suffix
/// consumes resolvable ([`suffix_sketches_stay_planned`]). Returns `None`
/// (⇒ replay-from-0) when no checkpoint qualifies — the
/// correctness-never-depends-on-cache fallback (Invariant 7).
fn choose_checkpoint<'a>(
    checkpoints: &'a [CheckpointMeta],
    records: &[OperationRecord],
    after_step: &[HistoryPrefixHash],
    ceiling: usize,
    target: usize,
    ctx: &PlanContext,
) -> Option<&'a CheckpointMeta> {
    checkpoints
        .iter()
        .filter(|m| m.step <= ceiling && m.step < records.len())
        .filter(|m| m.envelope.is_compatible(ctx))
        .filter(|m| m.history_prefix_hash == after_step[m.step])
        .filter(|m| suffix_sketches_stay_planned(records, m.step, target))
        .max_by_key(|m| m.step)
}

/// Whether a checkpoint at `checkpoint_step` leaves every sketch consumed by the
/// executed suffix `records[checkpoint_step + 1 ..= target]` **inside the plan**.
///
/// A checkpoint restores BODIES (BREP + the element partition). It does **not**
/// restore the sketch/region state the worker derived when it executed a `Sketch` op,
/// and the worker resolves an op's `profile` against THE PLAN'S ops — so an executed
/// op whose profile sketch is produced *inside the restored base* fails outright with
/// `"Extrude: profile sketch not found in plan"`. That is a lost feature and lost
/// geometry, not a slow replay.
///
/// So a checkpoint that would swallow such a producer is REFUSED here and the plan
/// degrades to replay-from-0 (Invariant 7: the cache may cost performance, never
/// correctness). The common acceleration cases are untouched — a checkpoint minted at
/// a feature boundary is followed by the `Sketch` op of the next feature, which the
/// plan executes itself.
///
/// Suppressed records are ignored: they never execute, so they need no profile.
fn suffix_sketches_stay_planned(
    records: &[OperationRecord],
    checkpoint_step: usize,
    target: usize,
) -> bool {
    let suffix = (checkpoint_step + 1)..=target.min(records.len().saturating_sub(1));
    for i in suffix {
        let Some(rec) = records.get(i) else { continue };
        if rec.suppressed {
            continue;
        }
        for sketch in rec.op.derive_inputs().sketches {
            // The producing `Sketch` op — the record that puts this sketch (and its
            // regions) into the worker's plan state.
            let producer = records.iter().position(|r| {
                !r.suppressed
                    && matches!(&r.op,
                        Operation::Known(KnownOperation::Sketch(p)) if p.sketch == sketch)
            });
            // No producer at all is a different (legacy-backfill) problem and fails
            // identically with or without the checkpoint — do not veto for it.
            if producer.is_some_and(|p| p <= checkpoint_step) {
                return false;
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    pub(super) mod prefix_hash;

    use super::*;
    use crate::document::record::{
        BooleanMode, ExtrudeMode, ExtrudeParams, KnownOperation, Operation, OperationRecord,
    };
    use crate::document::variables::Scalar;
    use crate::ids::RecordId;
    use uuid::Uuid;

    fn extrude(seed: u128, distance: f64) -> OperationRecord {
        let op = Operation::Known(KnownOperation::Extrude(ExtrudeParams {
            profile: None,
            distance: Scalar::new(distance),
            draft_angle_deg: Scalar::new(0.0),
            mode: ExtrudeMode::Blind,
            boolean_mode: BooleanMode::NewBody,
            target_body: None,
            target_face: None,
            two_directions: false,
            mode2: ExtrudeMode::Blind,
            distance2: Scalar::new(0.0),
            target_face2: None,
            extra: Default::default(),
        }));
        OperationRecord::new(RecordId(Uuid::from_u128(seed)), 0, "Extrude", op)
    }

    fn timeline(n: usize) -> Timeline {
        let mut tl = Timeline::new();
        for i in 0..n {
            tl.insert_at_cursor(extrude(0x10 + i as u128, 5.0 + i as f64));
        }
        tl
    }

    /// SCHEMA §7.2 `editedFrom` derivation — every `ToEnd` claims its floor
    /// (a step-0 edit included, WP-A), previews and reverts stay silent.
    #[test]
    fn edited_from_is_claimed_only_by_the_edit_lane() {
        assert_eq!(RegenRequest::ToEnd { from: 1 }.edited_from(), Some(1));
        assert_eq!(RegenRequest::ToEnd { from: 7 }.edited_from(), Some(7));
        // A base-sketch or variable edit dirties from 0 and moves geometry under
        // every stored anchor — the veto must be armed there too. A from-0 reopen
        // stays resolvable because the true element is anchor-exact.
        assert_eq!(RegenRequest::ToEnd { from: 0 }.edited_from(), Some(0));
        // Previews resolve against the state they preview and never publish.
        assert_eq!(RegenRequest::ToStep(0).edited_from(), None);
        assert_eq!(RegenRequest::ToStep(4).edited_from(), None);
        // H8: a revert threads a REAL dirty floor, so its `from` is routinely > 0 —
        // and it must STILL make no edit claim, or every undo would arm the H6a
        // congruent-twin veto against the state it just restored.
        assert_eq!(RegenRequest::RevertToEnd { from: 0 }.edited_from(), None);
        assert_eq!(RegenRequest::RevertToEnd { from: 1 }.edited_from(), None);
        assert_eq!(RegenRequest::RevertToEnd { from: 9 }.edited_from(), None);
    }

    /// A revert plans EXACTLY like the commit of the same span — same start, same
    /// target, same checkpoint choice. Only the `editedFrom` claim differs.
    #[test]
    fn revert_plans_identically_to_the_commit_of_the_same_span() {
        let tl = timeline(5);
        let g = DependencyGraph::new();
        for from in 0..5 {
            let commit = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from }, &ctx());
            let revert =
                RegenPlanner::plan(&tl, &g, &[], RegenRequest::RevertToEnd { from }, &ctx());
            assert_eq!(commit, revert, "from {from}: revert plans like a commit");
        }
    }

    /// The pure planner never invents edit context; the caller stamps it.
    #[test]
    fn into_request_defaults_edited_from_to_absent() {
        let tl = timeline(3);
        let g = DependencyGraph::new();
        let plan = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 1 }, &ctx());
        let req = plan.into_request(
            JobId(Uuid::from_u128(1)),
            DocumentRevision(1),
            WorkerEpoch(1),
            PolicyVersions::default(),
            PlanArtifacts::default(),
        );
        assert_eq!(req.edited_from, None, "the plan itself makes no claim");
        assert_eq!(req.with_edited_from(Some(1)).edited_from, Some(1));
    }

    fn ctx() -> PlanContext {
        PlanContext {
            policy_versions: PolicyVersions::default(),
            occt_fingerprint: "fp".into(),
        }
    }

    #[test]
    fn empty_prefix_hash_is_stable() {
        assert_eq!(HistoryPrefixHash::empty(), history_prefix_hash(&[]));
        // SHA-256 of the empty input.
        assert_eq!(
            HistoryPrefixHash::empty().as_str(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn hash_is_deterministic_and_prefix_sensitive() {
        let tl = timeline(3);
        let r = tl.records();
        let h2a = history_prefix_hash(&r[0..2]);
        let h2b = history_prefix_hash(&r[0..2]);
        assert_eq!(h2a, h2b, "same prefix → same hash");
        assert_ne!(h2a, history_prefix_hash(&r[0..1]), "prefix length matters");
        assert_ne!(h2a, history_prefix_hash(&r[0..3]));
    }

    #[test]
    fn plan_to_end_from_zero_replays_all() {
        let tl = timeline(3);
        let g = DependencyGraph::new();
        let plan = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 0 }, &ctx());
        assert_eq!(plan.start_step, 0);
        assert_eq!(plan.target_step, 2);
        assert!(plan.restore.is_none());
        assert_eq!(plan.planned_ops.len(), 3);
        assert_eq!(plan.expected_base_hash, HistoryPrefixHash::empty());
    }

    #[test]
    fn plan_to_step_targets_k() {
        let tl = timeline(4);
        let g = DependencyGraph::new();
        let plan = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToStep(2), &ctx());
        assert_eq!(plan.start_step, 0);
        assert_eq!(plan.target_step, 2);
        assert_eq!(plan.planned_ops.len(), 3); // steps 0,1,2
    }

    #[test]
    fn plan_is_pure_same_inputs_same_plan() {
        let tl = timeline(3);
        let g = DependencyGraph::new();
        let a = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 0 }, &ctx());
        let b = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 0 }, &ctx());
        assert_eq!(a, b);
    }

    #[test]
    fn empty_applied_timeline_yields_empty_plan() {
        let tl = Timeline::new();
        let g = DependencyGraph::new();
        let plan = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 0 }, &ctx());
        assert!(plan.is_empty());
    }

    // ── Suppression (T0): the hash filter and the planner filter are ONE rule ──

    /// Golden neutrality: with nothing suppressed the hash is byte-identical to the
    /// pre-filter form, so every golden-pinned planner hash still holds.
    #[test]
    fn hash_is_unchanged_when_nothing_is_suppressed() {
        let tl = timeline(3);
        let r = tl.records();
        assert!(r.iter().all(|rec| !rec.suppressed));
        // The pre-filter definition, spelled out: every record contributes its line
        // at its enumerate position.
        let expected = hash_wire_lines(r.iter().enumerate().map(|(i, rec)| wire_op_line(i, rec)));
        assert_eq!(history_prefix_hash(r), expected);
    }

    /// Suppressing a record CHANGES the prefix hash (its line disappears while the
    /// survivors keep their true `stepIndex`) — so a checkpoint minted before the
    /// suppression is correctly rejected as stale.
    #[test]
    fn hash_changes_when_a_record_is_suppressed() {
        let tl = timeline(3);
        let before = history_prefix_hash(tl.records());

        let mut recs = tl.records().to_vec();
        recs[1].suppressed = true;
        let after = history_prefix_hash(&recs);
        assert_ne!(before, after, "suppressing step 1 must change the hash");

        // The survivors keep their TRUE indices — NOT a re-packed 0,1 sequence.
        let renumbered = hash_wire_lines(
            [(0usize, &recs[0]), (1usize, &recs[2])]
                .into_iter()
                .map(|(i, rec)| wire_op_line(i, rec)),
        );
        assert_ne!(
            after, renumbered,
            "step indices must stay true to the timeline, not be re-packed"
        );

        // Un-suppressing restores the original hash exactly (round-trip).
        recs[1].suppressed = false;
        assert_eq!(history_prefix_hash(&recs), before);
    }

    /// The planner filters on the RECORD flag, not on [`StepState::Suppressed`]:
    /// a record marked suppressed is dropped from `planned_ops` even when the
    /// timeline states were never touched.
    #[test]
    fn planner_skips_suppressed_records_and_survivors_keep_their_step_index() {
        let mut recs = timeline(3).records().to_vec();
        recs[1].suppressed = true;
        let mut tl = Timeline::from_records(recs);
        // Force every state away from `Suppressed` — the record flag alone must rule.
        for s in 0..tl.len() {
            tl.mark_state(s, crate::history::StepState::Valid).unwrap();
        }
        let g = DependencyGraph::new();
        let plan = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 0 }, &ctx());
        assert_eq!(plan.planned_ops.len(), 2, "the suppressed step is skipped");
        assert_eq!(
            plan.planned_ops
                .iter()
                .map(|o| o.step_index)
                .collect::<Vec<_>>(),
            vec![0, 2],
            "survivors keep their true timeline step index"
        );

        let bare = RegenPlanner::without_checkpoint(&tl, 2);
        assert_eq!(
            bare.planned_ops
                .iter()
                .map(|o| o.step_index)
                .collect::<Vec<_>>(),
            vec![0, 2],
            "the from-0 fallback applies the same predicate"
        );
    }

    // ── Edit-safety ceiling (SCHEMA §7.3 TransformBody gate) ──────────────────

    #[test]
    fn ceiling_truncates_the_plan_below_the_gated_step() {
        let tl = timeline(4);
        let g = DependencyGraph::new();
        // A gate seeded at step 2 ⇒ ceiling 1 ⇒ only steps 0,1 may execute.
        let plan = RegenPlanner::plan_with_ceiling(
            &tl,
            &g,
            &[],
            RegenRequest::ToEnd { from: 0 },
            &ctx(),
            Some(1),
        );
        assert_eq!(plan.target_step, 1);
        assert_eq!(
            plan.planned_ops
                .iter()
                .map(|o| o.step_index)
                .collect::<Vec<_>>(),
            vec![0, 1],
            "the gated step and everything after it are NOT planned"
        );
        // No ceiling ⇒ the full plan (the gate is the only difference).
        let full = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 0 }, &ctx());
        assert_eq!(full.planned_ops.len(), 4);
        assert_eq!(
            plan.prefix_hashes.last(),
            full.prefix_hashes.get(1),
            "a truncated plan's running hashes agree with the untruncated prefix"
        );
    }

    /// The ceiling clamps the TARGET, never the start — so a request whose dirty
    /// floor already sits above the gate still replays the legal prefix (from 0, no
    /// checkpoint) and simply stops at the ceiling. Nothing at or after the gate is
    /// ever planned.
    #[test]
    fn a_ceiling_below_the_request_start_still_stops_at_the_ceiling() {
        let tl = timeline(4);
        let g = DependencyGraph::new();
        let plan = RegenPlanner::plan_with_ceiling(
            &tl,
            &g,
            &[],
            RegenRequest::ToEnd { from: 3 },
            &ctx(),
            Some(1),
        );
        assert_eq!(plan.target_step, 1);
        assert!(
            plan.planned_ops.iter().all(|o| o.step_index <= 1),
            "no step at/after the gate is planned, got {:?}",
            plan.planned_ops
                .iter()
                .map(|o| o.step_index)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn plan_delegates_to_plan_with_ceiling_none() {
        let tl = timeline(3);
        let g = DependencyGraph::new();
        assert_eq!(
            RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 0 }, &ctx()),
            RegenPlanner::plan_with_ceiling(
                &tl,
                &g,
                &[],
                RegenRequest::ToEnd { from: 0 },
                &ctx(),
                None
            ),
            "the ceiling-free path is byte-identical (every golden hash still holds)"
        );
    }

    /// The load-bearing coupling: the plan's `expected_base_hash` must equal the
    /// `history_prefix_hash` of the same suppressed-free prefix — otherwise a
    /// checkpoint at/after a suppressed step could never match again.
    #[test]
    fn base_hash_agrees_with_history_prefix_hash_over_a_suppressed_prefix() {
        let mut recs = timeline(4).records().to_vec();
        recs[1].suppressed = true;
        let tl = Timeline::from_records(recs);
        let g = DependencyGraph::new();
        let plan = RegenPlanner::plan(&tl, &g, &[], RegenRequest::ToEnd { from: 3 }, &ctx());
        assert_eq!(plan.start_step, 0, "no checkpoint ⇒ replay from 0");
        assert_eq!(
            plan.expected_base_hash,
            history_prefix_hash(&tl.records()[0..0])
        );
        // The running prefix after the last executed op == the whole-prefix hash.
        assert_eq!(
            plan.prefix_hashes.last().cloned().unwrap(),
            history_prefix_hash(tl.records()),
            "prefix_hashes tracks history_prefix_hash under the same filter"
        );
    }

    // ── the sketch-producer checkpoint guard ─────────────────────────────────

    fn sketch_op(seed: u128, sketch: crate::ids::SketchId) -> OperationRecord {
        use crate::document::record::{PlaneKind, SketchOpParams, SketchPlaneRef};
        use crate::math::Vec3;
        let op = Operation::Known(KnownOperation::Sketch(SketchOpParams {
            sketch,
            plane: SketchPlaneRef {
                kind: PlaneKind::Xy,
                origin: Vec3::new_unchecked(0.0, 0.0, 0.0),
                x_axis: Vec3::new_unchecked(1.0, 0.0, 0.0),
                y_axis: Vec3::new_unchecked(0.0, 1.0, 0.0),
                normal: Vec3::new_unchecked(0.0, 0.0, 1.0),
                extra: Default::default(),
            },
            entities: Vec::new(),
            constraints: Vec::new(),
            host_face: None,
            extra: Default::default(),
        }));
        OperationRecord::new(RecordId(Uuid::from_u128(seed)), 0, "Sketch", op)
    }

    fn extrude_of(seed: u128, sketch: crate::ids::SketchId) -> OperationRecord {
        let mut rec = extrude(seed, 10.0);
        let Operation::Known(KnownOperation::Extrude(p)) = &mut rec.op else {
            unreachable!()
        };
        p.profile = Some(crate::document::refs::SketchRegionRef {
            sketch,
            region: crate::ids::RegionId::new(""),
            region_identity_version: None,
            region_anchor: None,
            extra: Default::default(),
        });
        rec.inputs = rec.op.derive_inputs();
        rec
    }

    /// `[sketchA, extrudeA, sketchB, extrudeB]` — the ordinary two-feature history.
    fn two_feature_records() -> Vec<OperationRecord> {
        let sa = crate::ids::SketchId(Uuid::from_u128(0xA));
        let sb = crate::ids::SketchId(Uuid::from_u128(0xB));
        vec![
            sketch_op(0x10, sa),
            extrude_of(0x11, sa),
            sketch_op(0x20, sb),
            extrude_of(0x21, sb),
        ]
    }

    /// A checkpoint restores BODIES, never the worker's sketch/region state, and the
    /// worker resolves a profile against THE PLAN'S ops. A base that swallows the
    /// `Sketch` op an executed step consumes therefore fails that step outright
    /// ("Extrude: profile sketch not found in plan") — a lost feature, not a slow
    /// replay — so the planner must refuse such a checkpoint.
    #[test]
    fn a_checkpoint_that_swallows_a_consumed_sketch_op_is_refused() {
        let records = two_feature_records();
        // Executing step 3 (extrude B) off a base that already contains step 2
        // (sketch B) is the broken shape.
        assert!(
            !suffix_sketches_stay_planned(&records, 2, 3),
            "a base at step 2 swallows sketch B, which step 3 consumes"
        );
        // A base at a FEATURE BOUNDARY leaves sketch B inside the executed slice.
        assert!(
            suffix_sketches_stay_planned(&records, 1, 3),
            "a base at step 1 keeps sketch B in the plan"
        );
        // Nothing downstream of the base consumes anything ⇒ trivially fine.
        assert!(suffix_sketches_stay_planned(&records, 2, 2));
        // A suppressed consumer never executes, so it constrains nothing.
        let mut suppressed = two_feature_records();
        suppressed[3].suppressed = true;
        assert!(
            suffix_sketches_stay_planned(&suppressed, 2, 3),
            "a suppressed consumer needs no profile"
        );
    }

    /// End-to-end through the planner: the unusable checkpoint degrades to
    /// replay-from-0 (Invariant 7), the usable one still accelerates.
    #[test]
    fn checkpoint_selection_honours_the_sketch_producer_guard() {
        let mut tl = Timeline::from_records(two_feature_records());
        tl.set_cursor(4);
        let g = DependencyGraph::new();
        let meta = |step: usize| CheckpointMeta {
            id: super::super::checkpoint::CheckpointId::new(format!("ckpt_{step}")),
            step,
            history_prefix_hash: history_prefix_hash(&tl.records()[0..=step]),
            envelope: super::super::checkpoint::CheckpointEnvelope {
                artifact_schema_version: super::super::checkpoint::ARTIFACT_SCHEMA_VERSION,
                body: crate::ids::BodyId(Uuid::from_u128(1)),
                step,
                history_prefix_hash: history_prefix_hash(&tl.records()[0..=step]),
                brep_content_hash: String::new(),
                occt_fingerprint: "fp".into(),
                descriptor_version: PolicyVersions::default().descriptor,
                resolver_version: PolicyVersions::default().resolver,
                quantization_version: PolicyVersions::default().quantization,
                solver_policy_version: PolicyVersions::default().solver_policy,
                signature_version: PolicyVersions::default().signature,
                codec: "brep-bintools".into(),
                size: 0,
                content_hash: String::new(),
            },
        };
        // Only the swallowing checkpoint is offered ⇒ replay-from-0.
        let plan = RegenPlanner::plan(&tl, &g, &[meta(2)], RegenRequest::ToEnd { from: 3 }, &ctx());
        assert_eq!(plan.restore, None, "the unusable checkpoint is refused");
        assert_eq!(plan.start_step, 0, "and the plan degrades to replay-from-0");
        // The feature-boundary checkpoint is picked, even alongside the higher one.
        let plan = RegenPlanner::plan(
            &tl,
            &g,
            &[meta(1), meta(2)],
            RegenRequest::ToEnd { from: 3 },
            &ctx(),
        );
        assert_eq!(plan.restore.map(|r| r.step_index), Some(1));
        assert_eq!(plan.start_step, 2, "sketch B is executed, not restored");
    }
}
