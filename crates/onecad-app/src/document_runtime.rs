//! The per-document runtime — the app's **single writer**, Tauri-free.
//!
//! V1 = one open document. [`DocumentRuntime`] owns the authoritative
//! [`DocumentSession`] (edits + undo/redo), a mirror [`RegenSession`] (the geometry
//! outputs the regen [`RegenExecutor`] writes), the fencing tokens, the LRU
//! [`MeshCache`], and the latest [`ModelSnapshot`]. Every method here is a plain
//! (async) function the thin `#[tauri::command]` wrappers delegate to, so the app
//! logic is testable without a running webview (plan quality bar).
//!
//! ## Single-writer regen (driver seam) — fencing live (R-WP11)
//!
//! The app layer runs the executor in three phases so a slow worker never blocks
//! edits and revision fencing goes **live**:
//!
//! * **phase 1 (locked)** — [`begin_regen`](DocumentRuntime::begin_regen) compiles
//!   the plan, wraps the backend in an [`AdoptingEngine`] (D1 body-id adoption),
//!   captures the [`FencingCell`] tokens, and **clones** the [`RegenSession`] so the
//!   executor drives on a copy;
//! * **phase 2 (unlocked)** — [`PreparedRegen::drive`] runs
//!   [`RegenExecutor::run`](onecad_core::regen::RegenExecutor::run) over the cloned
//!   scratch with the runtime lock **released**. Its
//!   [`RevisionGate`](onecad_core::regen::RevisionGate) reads the live
//!   [`FencingCell`], so an edit that lands during worker IO advances the revision
//!   and the executor supersedes the stale prepare at accept time;
//! * **phase 3 (locked)** — [`finish_regen`](DocumentRuntime::finish_regen) commits
//!   the driven snapshot into the live session **iff** the tokens are unchanged
//!   (else reports `Superseded`), preserving single-writer for the mutation.
//!
//! [`run_regen`](DocumentRuntime::run_regen) keeps the old inline (lock-held)
//! variant for direct callers/tests. The
//! [`RegenScheduler`](onecad_core::regen::RegenScheduler) drives phase 1→3 through
//! its [`RegenDriver`](onecad_core::regen::RegenDriver) seam (wired in
//! `AppState::start`); debounce/coalesce/preview-priority live in the scheduler.
//!
//! The runtime holds the backend behind `Arc<dyn `[`GeometryEngine`]`>` +
//! `Arc<dyn `[`MeshProvider`]`>`; production wires the real `WorkerManager`, with
//! [`PendingBackend`](crate::worker::PendingBackend) the no-worker fallback.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tracing::Instrument;
use uuid::Uuid;

use onecad_core::document::body::{BodyLifecycleEvent, BodyRegistry};
use onecad_core::document::element_index::ElementEntry;
use onecad_core::document::modules::{ModuleId, ModuleState};
use onecad_core::document::record::{
    ExtrudeMode, ImportSourceCodec, KnownOperation, Operation, OperationRecord, PlaneKind,
    SketchOpParams, SketchPlaneRef,
};
use onecad_core::document::refs::{AnchorIntent, ElementKind, ElementRef, IntentQuery, PrimaryRef};
use onecad_core::document::repair::RepairItem;
use onecad_core::document::variables::{Variable, VariableTable};
use onecad_core::document::Document;
use onecad_core::edit::session::{merge_outcome, DocumentSession};
use onecad_core::edit::{
    CommandOutcome, EditCommand, InputPath, InputRef, SketchEditOp, SketchSquashOutcome,
    UndoOutcome,
};
use onecad_core::error::DomainError;
use onecad_core::history::{DependencyGraph, StepState, Timeline};
use onecad_core::ids::{
    BodyId, DocumentId, DocumentRevision, ElementId, EntityId, JobId, RecordId, SketchId,
    SnapshotId, TopoKey, WorkerEpoch,
};
use onecad_core::io::container::{
    CacheRead, ContainerCaches, ContainerReader, ContainerWriter, LoadedContainer,
    MeshCache as MeshCacheBlob, SaveMeta, CHECKPOINTS_DIR, PREVIEW_PATH,
};
use onecad_core::io::imports::{ImportBlob, ImportBlobs, MAX_IMPORT_BLOB_BYTES};
use onecad_core::io::IoError;
use onecad_core::math::{Vec2, Vec3};
use onecad_core::regen::{
    isolation_scope, mint_element_ids, AcquireRequest, BindElementIdsRequest, CancelToken,
    CheckpointArtifacts, CheckpointContext, CheckpointStore, ElementBinding, EngineError,
    GeometryEngine, InMemoryCheckpointStore, Lod, MeshKey, MeshSink, ModelSnapshot, Outcome, Pick,
    PlanArtifacts, PlanContext, PlanRequest, PolicyVersions, RefResolution, RegenExecutor,
    RegenPlan, RegenPlanner, RegenRequest, RegenSession, RepairSummary, ResolveOutcome, ResolveRef,
    ResolveRequest, Signature, SnapshotPublisher, StoppedReason, TessellateSpec,
    UnresolvedVariable,
};
use onecad_core::sketch::{Constraint, CurveParams, Sketch, SketchAttachment, WorldPlane};

use crate::document_runtime::solver_lane::{Claim, LaneOwner, SolverLaneClaims};
use crate::dto::variable_dtos;
use crate::dto::{
    default_label, feature_kind, feature_status, feature_status_message, feature_value,
    needs_repair_item_dto, op_type_name, BodyDto, BodyMeshRef, DatumDto, DocStatus, DocumentChange,
    DocumentProjection, FailedStep, FeatureDependenciesDto, FeatureDto, FinishSketchDto,
    NeedsRepairItemDto, PromotedElementDto, SketchDto, SketchHostFaceDto, SketchSessionDto,
    SketchSolveStatus, SketchUpsertDto, GEOMETRY_SOURCE_CACHED, GEOMETRY_SOURCE_LIVE,
    GEOMETRY_SOURCE_NONE,
};
use crate::error::ApiError;
use crate::imports::{ImportWorkspace, PreparedImport};
use crate::mesh_cache::MeshCache;
use crate::worker::{lod_str, wire, AdoptingEngine, EngineClock, MeshProvider, SolverEngine};

/// The `(documentRevision, workerEpoch)` fencing tokens behind an `Arc` so the
/// regen driver's [`RevisionGate`](onecad_core::regen::RevisionGate) can read them
/// **lock-free** while slow worker IO is in flight (R-WP11).
///
/// This is what makes fencing **live**: the live regen path releases the runtime
/// lock across the worker call and drives the executor on a **cloned** scratch
/// session, so an edit that lands during the IO can acquire the lock and
/// [`bump_revision`](FencingCell::bump_revision) here — the executor's gate then
/// observes the change at accept time and supersedes the stale prepare (SCHEMA §7.2
/// fencing). Single-writer for the document is preserved: only the runtime-lock
/// holder ever mutates these tokens; reads are lock-free.
#[derive(Debug)]
pub struct FencingCell {
    revision: Arc<AtomicU64>,
    epoch: AtomicU64,
}

impl FencingCell {
    fn new(epoch: u64) -> Self {
        Self {
            revision: Arc::new(AtomicU64::new(0)),
            epoch: AtomicU64::new(epoch),
        }
    }

    /// The current `(revision, epoch)` — the executor's gate reads this.
    #[must_use]
    pub fn get(&self) -> (DocumentRevision, WorkerEpoch) {
        (
            DocumentRevision(self.revision.load(Ordering::SeqCst)),
            WorkerEpoch(self.epoch.load(Ordering::SeqCst)),
        )
    }

    fn revision(&self) -> DocumentRevision {
        DocumentRevision(self.revision.load(Ordering::SeqCst))
    }

    fn bump_revision(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
    }

    fn set_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::SeqCst);
    }
}

/// The wall-clock split of one regen — **measurement only**. Nothing branches on
/// these numbers, no budget is asserted, and they are backend/test-facing (no DTO
/// carries them to the frontend).
///
/// * [`planner_ms`](Self::planner_ms) — phase 1: compiling the plan under the
///   runtime lock ([`begin_regen`](DocumentRuntime::begin_regen)).
/// * [`worker_ms`](Self::worker_ms) — phase 2: the worker round trips
///   ([`EngineClock::exec_ns`]).
/// * [`mesh_ms`](Self::mesh_ms) — phase 2: the `ExecutePlan` post-ops window, where
///   the worker tessellates the prepared bodies and inlines their MESH1 blobs
///   ([`EngineClock::mesh_ns`]).
///
/// Phase 1 is disjoint from phase 2, and `worker_ms + mesh_ms` is a lower bound on
/// the drive — the remainder is the executor's own Rust-side fold and publish.
/// Each is truncated to whole milliseconds, so a sub-millisecond phase reads `0`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegenTimings {
    /// Plan compilation (phase 1, locked).
    pub planner_ms: u64,
    /// Worker round trips during the drive (phase 2, unlocked).
    pub worker_ms: u64,
    /// The worker's inline tessellation window during the drive (phase 2).
    pub mesh_ms: u64,
}

/// What one regen produced, for event emission. `outcome` is the executor's
/// terminal; `changed`/`removed` drive the pull-model `document-changed` event.
///
/// **`Outcome::Published` and a populated [`failed_steps`](Self::failed_steps)
/// coexist** — that pair is the normal shape of a partially-broken timeline, not
/// a contradiction. A from-0 regen publishes every step it COULD build and leaves
/// the ones it could not in `StepState::Error`, so a caller that asserts only on
/// `outcome` will read a broken feature as a success. Assert on BOTH.
#[derive(Debug)]
pub struct RegenReport {
    /// Runtime that prepared this regen. Unlike the accompanying projection this
    /// remains the OLD runtime when a lock-free drive crosses a document swap.
    pub runtime_session: String,
    /// The executor terminal (Published / Superseded / EngineFailed / Cancelled / NoOp).
    pub outcome: Outcome,
    /// The document revision the regen was fenced against.
    pub revision: u64,
    /// The fencing `documentRevision` captured at [`begin_regen`](DocumentRuntime::begin_regen)
    /// — the revision this regen was PREPARED for (commit-correlation provenance,
    /// Codex MAJOR-3). Unlike [`revision`](Self::revision) (the CURRENT revision at
    /// finish, which a later edit may have advanced), this pins which edit the regen
    /// covers, so the frontend awaiter resolves the exact commit under rapid edits: a
    /// `superseded` report carries `source_revision < revision` and is ignored, while
    /// a later from-0 publish covering the commit resolves it.
    pub source_revision: u64,
    /// The published snapshot id (`0` when nothing was published). Shared by all
    /// bodies/maps/meshes of this regen (Invariant 4); the frontend forwards it to
    /// `promoteSelection` so picks resolve against the exact snapshot.
    pub snapshot_id: u64,
    /// Bodies present after the regen, with their generation-pinned mesh keys.
    pub changed: Vec<(BodyId, MeshKey)>,
    /// Bodies that were present before but are gone now.
    pub removed: Vec<BodyId>,
    /// The post-regen NeedsRepair set (empty ⇒ no repairs / repairs cleared). Lean
    /// per-item summaries for the `needs-repair` event; the panel fetches the full
    /// candidate evidence via `resolveRefs`. Populated only for a **published** regen
    /// (a superseded/failed/no-op regen leaves the live repair state unchanged).
    pub needs_repair: Vec<NeedsRepairItemDto>,
    /// Timeline records left in `StepState::Error` by a PUBLISHED regen (MODEL-HARDEN
    /// finding 1). Empty on a clean publish and on every non-published outcome. Threaded
    /// into `regen-finished` `failedSteps` so a from-0 regen that publishes sibling
    /// bodies but fails the newly-committed op is not mistaken for a commit success.
    pub failed_steps: Vec<FailedStep>,
    /// Structured diagnostics retained with their regen terminal.
    pub diagnostics: Vec<onecad_core::regen::Diagnostic>,
    /// Per-record-id, the bodies each op CREATED or MODIFIED in this PUBLISHED regen
    /// (`document-changed` wire form). Empty on non-published outcomes. Threaded into
    /// `regen-finished` `affectedBodies` for precise per-commit correlation.
    pub affected_bodies: BTreeMap<String, Vec<String>>,
    /// Where this regen's wall clock went (measurement only — see [`RegenTimings`]).
    /// Reported on every terminal, including the ones that publish nothing.
    pub timings: RegenTimings,
}

impl RegenReport {
    /// Whether this regen published a new snapshot (drives the `document-changed` +
    /// `needs-repair` emission gate).
    #[must_use]
    pub fn published(&self) -> bool {
        matches!(self.outcome, Outcome::Published(_))
    }

    /// The regen terminal as the `regen-finished` `outcome` token (`published` |
    /// `superseded` | `failed` | `cancelled` | `noop`).
    #[must_use]
    pub fn outcome_str(&self) -> &'static str {
        match self.outcome {
            Outcome::Published(_) => "published",
            Outcome::Superseded => "superseded",
            Outcome::EngineFailed(_) => "failed",
            Outcome::Cancelled => "cancelled",
            Outcome::NoOp => "noop",
        }
    }

    /// The human-facing failure message for a hard-failed regen (SCHEMA §8 — the
    /// worker's error), or `None` for any other terminal. Threaded into the
    /// `regen-finished` `message` so a correlated apply surfaces WHY it failed.
    #[must_use]
    pub fn failure_message(&self) -> Option<String> {
        match &self.outcome {
            Outcome::EngineFailed(e) => Some(e.to_string()),
            _ => None,
        }
    }

    /// Whether this regen failed because no worker connection existed.
    ///
    /// Only [`EngineError::NotConnected`] qualifies. A crash, protocol violation
    /// or timeout happened WHILE the plan ran, so the newest feature may be its
    /// cause and stays eligible for the guarded provisional rollback (replaying
    /// a crashing feature would only crash the restarted worker again).
    #[must_use]
    pub fn worker_unavailable(&self) -> bool {
        matches!(
            self.outcome,
            Outcome::EngineFailed(EngineError::NotConnected { .. })
        )
    }

    /// The `document-changed` payload, or `None` when nothing was published.
    #[must_use]
    pub fn document_change(
        &self,
        document_id: &str,
        runtime_session: &str,
    ) -> Option<DocumentChange> {
        if !matches!(self.outcome, Outcome::Published(_)) {
            return None;
        }
        Some(DocumentChange {
            document_id: document_id.to_string(),
            runtime_session: runtime_session.to_string(),
            revision: self.revision,
            snapshot_id: self.snapshot_id,
            changed_bodies: self
                .changed
                .iter()
                .map(|(body, key)| BodyMeshRef {
                    body_id: body.to_string(),
                    mesh_key: mesh_key_string(*key),
                })
                .collect(),
            removed_bodies: self.removed.iter().map(BodyId::to_string).collect(),
        })
    }
}

/// An in-flight sketch drag gesture (SCHEMA §7.4). The `before` sketch is the
/// pre-gesture memento; pointer-up commits **one** [`EditCommand::SketchDragGesture`]
/// so the whole drag is a single undo step (plan "Solver lane in V1").
struct ActiveGesture {
    gesture_id: u64,
    sketch_id: SketchId,
    drag_point: EntityId,
    before: Sketch,
    baseline: Sketch,
    pending_solve: SketchUpsertDto,
    fence: (DocumentRevision, WorkerEpoch),
    geometry: String,
    /// Next `SolveDrag` seq (monotonic; latest-wins).
    next_seq: u64,
    /// The solver-lane claim for `sketch_id` (SP-0 D3). Acquired in
    /// [`begin_gesture`](DocumentRuntime::begin_gesture) BEFORE the upsert that
    /// opens the worker gesture, and released by `Drop` when this record is taken
    /// (end / cancel / `finish_sketch`'s dangling-gesture clear) — so there is no
    /// release site to forget. See [`solver_lane`].
    _claim: Claim,
}

/// The pre-session state captured on [`DocumentRuntime::enter_sketch`] so
/// finish/cancel can collapse every in-session granular edit into ONE net
/// undoable command (Codex-review B1 squash). `prior` is the exact sketch to
/// restore on undo of the squashed command; `undo_watermark` is the undo depth at
/// entry — the steps committed since is what gets squashed.
struct SketchSession {
    token: Uuid,
    history_redo: usize,
    history_valid: bool,
    history_epoch: WorkerEpoch,
    sketch_id: SketchId,
    prior: Sketch,
    undo_watermark: usize,
    /// Prefix evictions shift the retained visit boundary toward zero. Once they
    /// pass the entry depth, some visit edits are lost and consolidation must stop.
    evicted_at_enter: u64,
    created_this_visit: bool,
}

impl SketchSession {
    fn evicted_since_enter(&self, evictions: u64) -> usize {
        usize::try_from(evictions.saturating_sub(self.evicted_at_enter)).unwrap_or(usize::MAX)
    }

    fn retained_watermark(&self, evictions: u64) -> usize {
        self.undo_watermark
            .saturating_sub(self.evicted_since_enter(evictions))
    }
}

/// Immutable input for a read-only sketch-region query. Prepared under the
/// runtime lock, then driven without it so solver/worker IO cannot block edits.
pub struct PreparedSketchRegions {
    sketch: Sketch,
    solver: Arc<dyn SolverEngine>,
    /// The solver-lane claim for this sketch (SP-0 D3), taken under the runtime
    /// lock in [`DocumentRuntime::prepare_sketch_regions`] and released by `Drop`
    /// when [`drive`](Self::drive) consumes `self`. Holding it ACROSS the unlocked
    /// drive is the whole point: it is what a `beginGesture` landing mid-drive
    /// collides with. See [`solver_lane`].
    _claim: Claim,
}

pub enum PreparedMeshFetch {
    Ready(Option<Arc<Vec<u8>>>),
    Fetch {
        provider: Arc<dyn MeshProvider>,
        key: MeshKey,
        snapshot: SnapshotId,
        instance: Uuid,
        worker_epoch: WorkerEpoch,
    },
}

pub struct DrivenMeshFetch {
    key: MeshKey,
    snapshot: SnapshotId,
    instance: Uuid,
    worker_epoch: WorkerEpoch,
    bytes: Option<Arc<Vec<u8>>>,
}

impl PreparedMeshFetch {
    pub async fn drive(self) -> Result<Option<Arc<Vec<u8>>>, DrivenMeshFetch> {
        match self {
            Self::Ready(bytes) => Ok(bytes),
            Self::Fetch {
                provider,
                key,
                snapshot,
                instance,
                worker_epoch,
            } => {
                // Cached under `snapshot`, so only bytes meshed AT it qualify.
                let bytes =
                    crate::worker::fetch_mesh_exact(provider.as_ref(), key.body, key.lod, snapshot)
                        .await
                        .ok()
                        .map(Arc::new);
                Err(DrivenMeshFetch {
                    key,
                    snapshot,
                    instance,
                    worker_epoch,
                    bytes,
                })
            }
        }
    }
}

impl PreparedSketchRegions {
    /// Syncs the authoritative sketch into the rebuildable solver cache and
    /// derives its closed regions. Document/session/undo state is untouched.
    pub async fn drive(self) -> Result<FinishSketchDto, EngineError> {
        self.solver.sketch_upsert(&self.sketch).await?;
        self.solver
            .sketch_regions(&self.sketch.id.to_string())
            .await
    }
}

/// What one [`DocumentRuntime::undo`] / [`redo`](DocumentRuntime::redo) did
/// (HISTORY-HARDEN H8).
///
/// Its existence means a step WAS reverted (the methods return `Option<RevertReport>`).
/// Checkpoint eviction already happened inside the runtime; the only thing left for
/// the caller is to enqueue [`regen`](Self::regen) if it is `Some`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevertReport {
    /// The regen to schedule for this revert — always a
    /// [`RegenRequest::RevertToEnd`] carrying an already-clamped floor, so it can
    /// never claim SCHEMA §7.2 `editedFrom` (see
    /// [`DocumentRuntime::revert_report`]). `None` ⇒ the revert moved nothing the
    /// timeline regenerates, so scheduling anything would be pure waste.
    pub regen: Option<RegenRequest>,
}

/// What one [`DocumentRuntime::cancel_sketch`] did (WP-U7 D-1).
///
/// A `discard = false` cancel always reports `{ discarded: false, kept_reason: None }` —
/// nothing was asked of it beyond the squash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CancelSketchOutcome {
    /// True when the session's edits were reverted: the sketch holds exactly what
    /// it held at `enter_sketch`.
    pub discarded: bool,
    /// Why a requested discard was NOT honoured (the edits are kept, today's
    /// behaviour). `None` when none was requested, or it succeeded.
    pub kept_reason: Option<&'static str>,
    /// The regen the revert needs, for the api layer to schedule — exactly what
    /// [`DocumentRuntime::undo`] hands its caller. `None` when nothing was
    /// reverted. Dropping it would leave the viewport showing the discarded
    /// geometry.
    pub revert: Option<RevertReport>,
}

impl CancelSketchOutcome {
    /// The "changes kept" outcome, with the reason a requested discard was refused.
    fn kept(kept_reason: Option<&'static str>) -> Self {
        Self {
            discarded: false,
            kept_reason,
            revert: None,
        }
    }
}

/// What [`DocumentRuntime::squash_sketch_session`] did to the undo stack — the
/// runtime-side twin of [`SketchSquashOutcome`], with the session bookkeeping
/// (open session, eviction watermark) folded in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionSquash {
    /// No open session for this sketch: nothing was collapsed, and the watermark
    /// that would address the session's steps is gone.
    NoSession(&'static str),
    /// Refused — the granular steps are untouched.
    Refused(&'static str),
    /// Nothing to collapse, or a net-zero session: the document already holds the
    /// state it had at enter.
    NoNetStep,
    /// One net step sits at the watermark; its inverse restores the entry state.
    NetStep,
}

/// What opening a container makes of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OpenMode {
    /// The stored document, refused when it holds an assembly.
    Part,
    /// The stored document, assembly included.
    Assembly,
    /// A new document with the stored part's content. Its id is minted before anything
    /// is keyed by it: ownership, autosave, crash marker and component sessions.
    Copy,
}

impl OpenMode {
    pub(crate) fn stored(assembly: bool) -> Self {
        if assembly {
            Self::Assembly
        } else {
            Self::Part
        }
    }
}

/// An admitted checkpoint mint (SCHEMA §7.7): the head step to save, plus the
/// fencing tokens the artifacts must still match when they come back.
/// [`DocumentRuntime::prepare_checkpoint`] issues one; only
/// [`DocumentRuntime::adopt_checkpoint`] consumes it.
#[derive(Debug, Clone)]
pub struct CheckpointTicket {
    step: usize,
    /// The steps cached when the mint was admitted. The ladder may prune one once the
    /// mint is adopted, but a discarded mint leaves all of them on offer.
    retain_steps: Vec<usize>,
    fencing: (DocumentRevision, WorkerEpoch),
    /// The head's Rust-side state, stored with the artifacts it belongs to.
    context: CheckpointContext,
    /// Nobody asked for this one ([`automatic_checkpoint`]): the history its artifacts
    /// must describe.
    automatic: Option<onecad_core::regen::HistoryPrefixHash>,
    /// See [`DocumentRuntime::checkpoint_users`].
    _user: Arc<()>,
}

impl CheckpointTicket {
    /// The head step the admitted checkpoint describes — the `SaveCheckpoint`
    /// argument. Exposed so the engine round-trip can run **off** the runtime lock
    /// between [`prepare_checkpoint`](DocumentRuntime::prepare_checkpoint) and
    /// [`adopt_checkpoint`](DocumentRuntime::adopt_checkpoint).
    #[must_use]
    pub fn step(&self) -> usize {
        self.step
    }

    /// The earlier steps the worker must keep (`SaveCheckpoint.retainSteps`).
    #[must_use]
    pub fn retain_steps(&self) -> &[usize] {
        &self.retain_steps
    }
}

/// Everything one container write needs, detached from the [`DocumentRuntime`]
/// (VF-B7 / plan F1a).
///
/// A save is two halves: a cheap `&self` snapshot under the single-writer lock
/// ([`DocumentRuntime::build_save_payload`]) and an expensive, lock-free write
/// ([`DocumentRuntime::write_payload`]) — JSON serialization plus deflate of every
/// referenced import blob. Holding the runtime lock across the second half stalled
/// every edit for the duration of the write; a `SavePayload` is what lets the lock
/// be released in between. It is `Send + 'static`, so it can be moved onto a
/// `spawn_blocking` thread.
pub struct SavePayload {
    #[cfg(test)]
    test_limits: Option<onecad_core::io::container::SaveLimits>,
    doc: Document,
    caches: ContainerCaches,
    imports: ImportBlobs,
    library_archives: onecad_core::io::library::LibraryArchives,
    _archive_scratch: Option<crate::resource_admission::Retention>,
    library_error: Option<String>,
    meta: SaveMeta,
}

#[cfg(feature = "composition-test")]
impl SavePayload {
    /// Read-only save snapshot for composition-test diagnostics.
    pub fn diagnostic_document(&self) -> &Document {
        &self.doc
    }
}

/// Which "open paints immediately" caches a save embeds in the container.
///
/// The distinction is **explicit save vs autosave**, not a tuning knob. An
/// explicit save is a user-intended checkpoint of the work and is worth spending
/// container bytes on so the next open can paint last-saved geometry before the
/// from-0 regen finishes. An autosave fires on a timer, competes with live
/// editing, and its container is only ever read by crash recovery — which regens
/// from 0 anyway. So autosave writes [`SaveCaches::none`] and the two lanes never
/// argue about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SaveCaches {
    /// Embed the head snapshot's coarse meshes (`meshes/<bodyId>.coarse.mesh`),
    /// bounded by [`MAX_SAVED_MESH_BYTES`].
    pub meshes: bool,
    /// A PNG viewport capture to store as `preview.png`.
    ///
    /// `None` **carries forward** whatever preview the document already has: a
    /// save from a window that produced no capture (headless, a backgrounded
    /// webview, an older frontend) must not erase the thumbnail the start screen
    /// is showing. Only a `Some` replaces it.
    pub preview_png: Option<Vec<u8>>,
}

impl SaveCaches {
    /// Persist nothing (the autosave lane).
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// The explicit-save lane with no viewport capture: meshes on, preview carried
    /// forward.
    #[must_use]
    pub fn explicit() -> Self {
        Self {
            meshes: true,
            preview_png: None,
        }
    }

    /// Whether this lane writes ANY cache section. False only for
    /// [`none`](Self::none) — which is what keeps an autosave container free of a
    /// `preview.png` it would otherwise inherit through the carry-forward rule.
    #[must_use]
    pub fn persists_caches(&self) -> bool {
        self.meshes || self.preview_png.is_some()
    }
}

/// Budget for the mesh caches ONE save embeds (64 MiB). A document dense enough to
/// blow through this is one where the container write, not the regen, becomes the
/// thing the user waits on — and the caches are pure acceleration (Invariant 7), so
/// truncating is always sound. The bodies that fit still paint at open; the rest
/// arrive with the regen.
pub const MAX_SAVED_MESH_BYTES: usize = 64 * 1024 * 1024;

/// Budget for the mesh caches ONE open loads back (256 MiB) — matches
/// [`crate::mesh_cache::DEFAULT_BYTE_CAPACITY`], since these blobs occupy the same
/// role (resident MESH1 bytes) until the first publish retires them.
pub const MAX_LOADED_MESH_BYTES: usize = 256 * 1024 * 1024;

/// Tessellation tier for committed document geometry. Drag-time preview defaults
/// to coarse in the preview command; it must not lower the fidelity of a
/// published body or its persisted open-paint cache.
const DISPLAY_LOD: Lod = Lod::Fine;

/// How many TRANSPORT failures the DI-4 re-bind pass may retry across before it
/// goes terminal for the session (see
/// [`DocumentRuntime::note_rebind_transport_failure`]). A ladder ANSWER is
/// terminal on the first pass regardless — this bounds only the worker-error
/// path, where retrying is correct but must not become a per-publish tax.
const MAX_REBIND_TRANSPORT_FAILURES: u8 = 3;

/// Content edits made since geometry was last accepted for the applied prefix.
#[derive(Debug, Clone, Copy)]
struct UnacceptedEdit {
    /// Lowest timeline step any of them edited.
    floor: usize,
    /// Undo position before the first of them; reverting to it undoes them all.
    undo_mark: u64,
}

/// One entry of the promotion cache (see [`DocumentRuntime::promoted`]).
///
/// The `descriptor` is the worker's opaque evidence for the element as it stood in
/// the snapshot the id was minted under — **evidence, never identity** (Invariant
/// 2). It is what makes the cross-generation reuse rung sound: byte-equality of
/// two descriptors is the only cheap proof that a `TopoKey` still names the same
/// geometry after a regen.
#[derive(Debug, Clone)]
struct PromotionEntry {
    element_id: ElementId,
    kind: onecad_core::document::refs::ElementKind,
    descriptor: Option<serde_json::Value>,
    import_source_identity:
        Option<onecad_core::document::import_source_identity::ImportSourceIdentity>,
}

#[derive(Debug, Clone)]
struct OperationRollbackReceipt {
    token: String,
    instance: Uuid,
    revision: DocumentRevision,
    undo_depth: usize,
    record_ids: Vec<RecordId>,
}

#[derive(Debug)]
pub struct OperationRollbackResult {
    pub rolled_back: bool,
    pub reason: &'static str,
    pub revert: Option<RevertReport>,
}

/// The per-document runtime (V1 single writer).
pub struct DocumentRuntime {
    session: DocumentSession,
    /// The regen mirror. Its timeline holds the **EFFECTIVE** records — every
    /// expression-driven `Scalar` already resolved against the document's
    /// variable table (WP-VE.1, `onecad_core::regen::variables`) — while
    /// [`session`](Self::session) keeps the stored ones verbatim. The mirror is
    /// what `begin_regen` plans (and hashes) from, what the executor's
    /// replay-from-0 fallback re-plans from, and what the wire lowering
    /// serializes; it is never saved.
    regen: RegenSession,
    /// Steps whose `Scalar` expression could not be resolved, lowest first
    /// (`onecad_core::regen::variables`). Recomputed on every mirror rebuild, so
    /// it is a pure function of (records, variables). The lowest entry is a hard
    /// execution ceiling for [`begin_regen`](Self::begin_regen): nothing at or
    /// after a broken binding may run on a stale cached value.
    ///
    /// **Already cursor-filtered by
    /// [`substituted_timeline`](onecad_core::regen::substituted_timeline)** — it
    /// holds only steps inside the applied prefix, exactly the set stamped
    /// `StepState::Error` on the mirror. Every consumer here (the plan ceiling,
    /// `noop_report`'s `failed_steps`, and `step_diagnostics`) therefore agrees
    /// with the timeline it is describing, and a broken binding on a DRAFT
    /// beyond the rollback bar — which can never execute — neither gates a plan
    /// nor gets reported as a failure. Do not re-filter, and do not widen this
    /// back to the unfiltered `substitute_variables` result.
    unresolved_variables: BTreeMap<usize, UnresolvedVariable>,
    /// Fail-closed effective-history lowering errors for FeaturePattern records.
    feature_pattern_errors:
        BTreeMap<usize, onecad_core::regen::feature_pattern::FeaturePatternError>,
    /// Sketches whose projected geometry no longer matches its source, keyed by
    /// the SKETCH and rendered through the same
    /// [`step_diagnostics`](Self::step_diagnostics) point `EXPR_UNRESOLVED` uses
    /// (WP-P B4).
    ///
    /// **Keyed by sketch, not by timeline index** (WP-P F4). A step index is a
    /// position, and every rollback, re-order, insert or delete moves it: keyed
    /// that way a verdict silently re-attaches itself to whatever op now sits at
    /// that row. The sketch id is the thing the verdict is actually about, and a
    /// sketch whose record has been deleted simply never renders it.
    ///
    /// Written ONLY by [`adopt_projection_staleness`](Self::adopt_projection_staleness),
    /// from an UNLOCKED post-publish re-projection — never from `finish_regen`,
    /// which holds the single-writer lock and must not do worker IO.
    projection_stale: BTreeMap<SketchId, ProjectionStale>,
    /// Records whose component mate ADOPTED the SCHEMA §7.2 `mateResolved`
    /// evidence in the LAST COMMITTED regen (kernel-hardening WP-I), with the
    /// message each renders as the `MATE_AXIS_ADOPTED` info diagnostic.
    ///
    /// One-shot: cleared and repopulated by every committed
    /// [`sync_mate_evidence`](Self::sync_mate_evidence), so the migration notice
    /// appears on the adopting regen's projection and on no later one. An
    /// adoption cannot recur for the same record anyway — the guard is
    /// `target_axis.is_none()` on both timelines — so a notice that persisted
    /// would be reporting an event that had already passed.
    ///
    /// Keyed by `RecordId`, not by timeline index, for the same reason
    /// [`projection_stale`](Self::projection_stale) is keyed by sketch: an index
    /// is a position, and a rollback or delete would re-attach the notice to
    /// whatever op now sits at that row. Written ONLY by
    /// [`sync_mate_evidence`](Self::sync_mate_evidence), inside the same
    /// `finish_regen` commit that performs the adoption.
    mate_axis_adopted: BTreeMap<RecordId, String>,
    /// The source-body geometry signatures each sketch's projections were last
    /// checked against. A publish that leaves every source body's signature
    /// unchanged skips the re-projection entirely, so the check costs nothing on
    /// an edit that cannot possibly have moved a projected curve.
    projection_checked: BTreeMap<SketchId, BTreeMap<BodyId, Signature>>,
    /// The lock-free fencing tokens (revision + worker epoch). See [`FencingCell`].
    fencing: Arc<FencingCell>,
    /// Identity of THIS runtime object, minted per construction and never reused.
    ///
    /// The `(revision, epoch)` pair fences edits WITHIN one document; it cannot fence
    /// ACROSS documents, because every fresh runtime restarts from the same origin
    /// (revision 0). Swapping the runtime slot (`new_document` / `open_document` /
    /// import / recovery) does not cancel an in-flight regen, so without this id a
    /// job prepared on the previous document can land on the new one with tokens that
    /// collide exactly, and phase 3 would commit the wrong document's geometry.
    /// [`finish_regen`](Self::finish_regen) discards any regen not minted here.
    instance: Uuid,
    operation_rollback: Option<OperationRollbackReceipt>,
    title: String,
    path: Option<PathBuf>,
    dirty: bool,
    persisted_generation: u64,
    /// The undo history as of the last save (see `unsaved.rs`); `None` when that
    /// point is unknown (a recovered autosave).
    saved_history: Option<unsaved::SavedHistory>,
    #[cfg(test)]
    test_save_limits: Option<onecad_core::io::container::SaveLimits>,
    read_only: bool,
    transient_joint_repairs: BTreeSet<(
        onecad_assembly::joint::JointId,
        onecad_core::document::component::JointSide,
    )>,
    mesh_cache: MeshCache,
    component_cache: BTreeMap<
        onecad_core::document::component::ComponentDefId,
        component_execution::ComponentCache,
    >,
    component_generation: u64,
    /// An initial display replay changed persisted metadata. The host still
    /// has to accept the scene before this counts as a clean open.
    pending_display_generation: Option<u64>,
    /// MESH1 blobs read back from the container at **open** — the last-saved
    /// geometry, keyed WITHOUT a generation because it belongs to no live snapshot.
    ///
    /// This is the whole point of the feature: a reopened document paints its
    /// bodies immediately instead of staring at an empty viewport for the whole
    /// from-0 worker regen. It is served only in the pre-publish window
    /// ([`get_mesh`](Self::get_mesh)) and dropped at the first
    /// [`commit_snapshot`](Self::commit_snapshot) — once real geometry exists,
    /// serving saved bytes could show a body the current timeline no longer
    /// produces.
    cached_meshes: HashMap<(BodyId, Lod), Arc<Vec<u8>>>,
    /// The document's `preview.png`, loaded at open and rewritten by an explicit
    /// save that carries a capture. Held so a capture-less save can carry it
    /// forward instead of erasing the start screen's thumbnail.
    preview_png: Option<Arc<Vec<u8>>>,
    latest_snapshot: Option<Arc<ModelSnapshot>>,
    /// The worker epoch [`latest_snapshot`](Self::latest_snapshot) was produced under.
    /// Only that worker still holds the head geometry, so it is the only one a
    /// checkpoint of the head may be asked from (VF-M2).
    head_epoch: WorkerEpoch,
    publisher: Arc<SnapshotPublisher>,
    engine: Arc<dyn GeometryEngine>,
    meshes: Arc<dyn MeshProvider>,
    solver: Arc<dyn SolverEngine>,
    read_query: Option<Arc<dyn crate::worker::ElementQuery>>,
    occt_fingerprint: String,
    job_seq: u64,
    /// Last solver-lane `(dof, status, geometry token)` per sketch.
    /// (replaces the `dof:0`/`Ok` placeholders). Empty until a sketch is solved.
    sketch_solve: BTreeMap<SketchId, sketch_adoption::CachedSketchSolve>,
    sketch_upsert_revisions: BTreeMap<SketchId, (WorkerEpoch, u64)>,
    /// The active drag gesture, if the pointer is down mid-drag.
    active_gesture: Option<ActiveGesture>,
    pub(crate) native_gesture: Option<native_gestures::NativeGestureOwner>,
    /// Per-sketch solver-lane claims (SP-0 D3) — the RAII fence between a drag
    /// gesture and a region query on the SAME sketch. See [`solver_lane`].
    solver_lane: Arc<SolverLaneClaims>,
    /// The open sketch-edit session watermark (B1 squash), set on `enter_sketch`
    /// and consumed on `finish_sketch`/`cancel_sketch`. `None` outside a session.
    sketch_session: Option<SketchSession>,
    /// Cancel-with-keep hands its net edit to an immediately following native Finish.
    pending_sketch_finish: Option<(SketchId, u64)>,
    /// Monotonic gesture id allocator (SCHEMA §7.4 `gestureId`).
    gesture_seq: u64,
    /// Rust-owned promotion cache `(snapshot, body, topoKey) → `[`PromotionEntry`]
    /// so re-picking the same element **within one snapshot** returns the same id
    /// (Invariant 1). The worker only echoes ids it already holds; Rust owns id
    /// identity, so this map upholds the invariant across `AcquireElementIds` calls.
    ///
    /// **The `SnapshotId` in the key is the VF-M4 fix.** A `TopoKey` is a 1-based
    /// ordinal into `TopExp::MapShapes` — snapshot-scoped evidence, never identity
    /// (SCHEMA §9). Keyed on `(body, topoKey)` alone the cache survived regen and
    /// handed back a WRONG id (not merely a missing one) as soon as an edit
    /// renumbered the ordinals: one face got two ids, or worse, two faces shared
    /// one. Pruned to two generations by [`prune_promoted`](Self::prune_promoted).
    promoted: HashMap<(SnapshotId, BodyId, TopoKey), PromotionEntry>,
    /// Evidence for ids promoted for a tool's operands but not yet committed.
    /// Never persisted or pruned: an entry leaves only when a commit adopts it or a
    /// persisting writer records the same id. Until then it doubles as the leak
    /// guard in [`commit_snapshot`](Self::commit_snapshot).
    staged: HashMap<ElementId, ElementEntry>,
    /// Whether the one-shot DI-4 re-bind of PERSISTED element ids has already run
    /// this session (see [`rebind_persisted_elements`](Self::rebind_persisted_elements)).
    /// Ids minted in THIS session are bound at promotion time, so the pass has
    /// nothing to do after its first attempt — and retrying it on every published
    /// regen would put a worker round trip on a path that is otherwise free.
    rebind_attempted: bool,
    /// TRANSPORT failures of the re-bind pass this session. A worker error is not
    /// a ladder answer, so it re-arms the pass for the next published regen — but
    /// only up to [`MAX_REBIND_TRANSPORT_FAILURES`], so a persistently failing
    /// worker cannot put a doomed round trip on every publish. A pass the ladder
    /// actually ANSWERED (even all-refusals) stays terminal regardless.
    rebind_transport_failures: u8,
    /// Which persisted anchors predate an upstream content edit (ONECAD-537).
    anchor_lineage: anchor_staleness::AnchorLineage,
    /// What the last answered rebind refused under that context (ONECAD-543).
    refused_anchors: refused_anchors::RefusedAnchors,
    /// Whether the host was last pushed a refused-anchor notice, so that its
    /// disappearance is pushed too.
    refused_notice_shown: bool,
    /// The op inputs known to bind on the history they stand on; every plan claims
    /// from below the first shown one that is not.
    accepted_inputs: accepted_inputs::AcceptedInputs,
    /// The regen checkpoint cache (SCHEMA §7.7). Populated by an explicit save
    /// ([`take_checkpoint_at_head`](Self::take_checkpoint_at_head)), by a published
    /// rollback, and by long replays ([`automatic_checkpoint`]).
    /// [`begin_regen`](Self::begin_regen) hands its metadata to the planner so a
    /// post-checkpoint edit regens incrementally (RestoreCheckpoint) instead of from 0.
    /// A **disposable cache**: an incompatible or unavailable checkpoint degrades to
    /// replay, never a wrong result (Invariant 7).
    ///
    /// **In-session only** (V2 policy): never persisted, never loaded from a container.
    /// The worker's restore map lives inside one worker session, so a checkpoint that
    /// outlives the process can only ever answer `restored:false` — persisting it grew
    /// the container and bought a guaranteed replay detour. Bounded + truncation-evicted
    /// by [`InMemoryCheckpointStore`].
    checkpoints: InMemoryCheckpointStore,
    /// Shared with every mint and every regen that is not over: an unasked mint and a
    /// release wait their turn instead of pulling the steps those rely on.
    checkpoint_users: Arc<()>,
    /// Whether the most recent [`begin_regen`](Self::begin_regen) compiled a
    /// checkpoint-accelerated plan (observability for tests / diagnostics).
    last_regen_used_checkpoint: bool,
    /// The content edits no accepted publish has covered yet (SCHEMA §7.2
    /// `editedFrom`). See [`edit_claim`](Self::edit_claim).
    unaccepted_edit: Option<UnacceptedEdit>,
    /// Revision of the newest mutation whose outcome asked its caller for a regen.
    regen_requested_at: u64,
    /// Set by `finish_regen` when a superseded job left geometry owed with no
    /// successor on the way. See [`take_stranded_regen`](Self::take_stranded_regen).
    stranded_regen: bool,
    /// Geometry a regen could not build because no worker was connected, and the
    /// Ready that replays it (ONECAD-536). See [`owed_geometry`].
    owed_geometry: owed_geometry::OwedGeometry,
    /// The document's import source blobs, keyed by content hash — the carrier
    /// [`ContainerWriter::save_with_imports`] persists (only the digests a live
    /// `ImportStep` record references are actually written; see
    /// [`referenced_import_shas`](onecad_core::io::imports::referenced_import_shas)).
    /// Populated at open from the container and at import time from the just-read
    /// file. Held in memory because a save must be able to rewrite every blob even
    /// if its temp materialization was deleted underneath us.
    imports: ImportBlobs,
    library_archives: onecad_core::io::library::LibraryArchives,
    archive_budget: crate::resource_admission::ArchiveBudget,
    verified_library_archives: std::collections::BTreeSet<(String, String, String, String)>,
    parameter_repairs: parameter_repair::ParameterRepairs,
    known_library_archives: std::collections::BTreeSet<String>,
    library_archives_incomplete: bool,
    /// The temp directory the blobs are materialized into for the worker. Owned
    /// here so the files outlive the unlocked `PreparedRegen::drive` window and a
    /// worker-restart replay, and are cleaned when the document closes (Drop).
    import_workspace: ImportWorkspace,
    /// STEP product names captured at import time, per `ImportStep` record, in
    /// ordinal order. Applied to the bodies that record mints once regen adopts
    /// them (see [`apply_import_body_names`](Self::apply_import_body_names)) — the
    /// ids are not known until then.
    import_names: HashMap<RecordId, Vec<String>>,
    /// What each `ImportStep` record's source read reported (ONECAD-540), for this
    /// session. Replay reads the converted solids, so no regen can report it again.
    /// Kept across undo, so a redone import still names what its file lost.
    import_diagnostics: HashMap<RecordId, Vec<onecad_core::regen::Diagnostic>>,
    /// The in-flight ONECAD-369 edit preview, cancelled by every publishing
    /// regen and when the runtime drops (see [`edit_preview`]).
    edit_preview: edit_preview::EditPreviewSlot,
    edit_operands: edit_operands::OperandReadSlot,
}

fn title_for_path(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "Document".to_string())
}

/// A repair candidate's human summary for a FACE, in the SAME shape the worker's
/// ladder mints (`elementmap/Ladder.cpp` `candidate_summary`) — the panel shows the
/// two side by side, so a Rust-built candidate must not read differently from a
/// worker-built one.
fn face_candidate_summary(info: &crate::dto::ElementInfoDto) -> String {
    // OCCT `GeomAbs_SurfaceType` ordinals, mirroring `surface_type_name`.
    let surface = match info.surface_type {
        0 => "planar",
        1 => "cylindrical",
        2 => "conical",
        3 => "spherical",
        4 => "toroidal",
        _ => "curved",
    };
    format!("{surface} face, area~{:.0}mm2", info.magnitude)
}

/// The two read-only worker seams a SCHEMA §9 `legacyReferenceFace` answer needs,
/// handed in together because neither is any use alone: `faces` runs the adjacency
/// handshake, `elements` measures each candidate face so the panel can highlight it
/// where it actually IS. Both live on `AppState` beside the runtime, not on it.
#[derive(Clone, Copy)]
pub struct RepairSeams<'a> {
    pub faces: &'a dyn crate::worker::FaceBoundaryProjection,
    pub elements: &'a dyn crate::worker::ElementQuery,
}

#[derive(Clone)]
pub struct GeometryReadTicket {
    instance: Uuid,
    snapshot: SnapshotId,
    epoch: WorkerEpoch,
    pub query: Arc<dyn crate::worker::ElementQuery>,
}

/// An OWNED `PrepareEdgeOp` pick address (SCHEMA §7.6 accepts exactly one of the
/// two forms). Owned because the address is produced by an awaited ladder call and
/// then handed to a second one, which `wire::FaceAddress<'a>`'s borrow cannot span.
enum EdgeAddress {
    TopoKey(String),
    ElementId(String),
}

impl EdgeAddress {
    fn as_wire(&self) -> wire::FaceAddress<'_> {
        match self {
            Self::TopoKey(key) => wire::FaceAddress::TopoKey(key),
            Self::ElementId(id) => wire::FaceAddress::ElementId(id),
        }
    }
}

/// Everything a SCHEMA §9 `legacyReferenceFace` item needs to be answered LIVE
/// (kernel-hardening WP-F) — read off the record + the repair item under the
/// runtime lock, before the `PrepareEdgeOp` round trip.
#[derive(Debug, Clone)]
struct LegacyReferenceFaceSeed {
    /// The empty pair slot the item names (`<opId>.input<N+i>`).
    ref_id: String,
    /// The chamfer's timeline step.
    step_index: usize,
    /// The body the chamfer operates on — what the client promotes against.
    body: BodyId,
    /// The contour edge the created pair is keyed by (SCHEMA §9 `seedEdgeId`).
    seed_edge: ElementId,
    /// The seed edge's OWN op-input slot (`<opId>.input<i>`, `i` its index in
    /// `edgeIds`) and the typed ref stored there. The seed edge is NOT addressable
    /// on the head by id — the halted step never committed, so the binding it
    /// resolved on the scratch state died with it — so SCHEMA §9 re-derives through
    /// the §10 ladder from THIS evidence first, and addresses `PrepareEdgeOp` by the
    /// `{bodyId, topoKey}` the ladder answers with.
    seed_edge_ref_id: String,
    seed_edge_ref: ElementRef,
    /// The chamfer's own closure flag, echoed into the `PrepareEdgeOp` request so
    /// the re-derivation sees the SAME closure the halted step ran on.
    chain_tangent_edges: bool,
    /// The seed edge's selection intent, for highlighting.
    anchor: Option<AnchorIntent>,
    /// The item's UI label, carried through unchanged.
    ui_label: String,
    /// The `resolverVersion` the halted step's scores were computed under.
    scoring_version: Option<u32>,
}

impl DocumentRuntime {
    /// A fresh blank document ("Untitled").
    #[must_use]
    pub fn new_blank(
        engine: Arc<dyn GeometryEngine>,
        meshes: Arc<dyn MeshProvider>,
        solver: Arc<dyn SolverEngine>,
    ) -> Self {
        let doc = Document::new(DocumentId::new());
        Self::from_document(
            doc,
            "Untitled".to_string(),
            None,
            false,
            engine,
            meshes,
            solver,
        )
    }

    /// Opens an existing `.onecad` container at `path`.
    ///
    /// # Errors
    /// [`IoError`] on a malformed / hostile / corrupt archive. A low-confidence
    /// migration opens **read-only** (not an error); reflected in [`read_only`].
    ///
    /// [`read_only`]: DocumentRuntime::is_read_only
    pub fn open(
        path: &Path,
        engine: Arc<dyn GeometryEngine>,
        meshes: Arc<dyn MeshProvider>,
        solver: Arc<dyn SolverEngine>,
    ) -> Result<Self, IoError> {
        Self::open_with_budget(
            path,
            engine,
            meshes,
            solver,
            OpenMode::Part,
            Default::default(),
        )
    }

    /// Opens an assembly for an explicit assembly-aware host; geometry must be replayed.
    ///
    /// # Errors
    /// Returns an error when the container cannot be decoded.
    pub fn open_assembly(
        path: &Path,
        engine: Arc<dyn GeometryEngine>,
        meshes: Arc<dyn MeshProvider>,
        solver: Arc<dyn SolverEngine>,
    ) -> Result<Self, IoError> {
        Self::open_with_budget(
            path,
            engine,
            meshes,
            solver,
            OpenMode::Assembly,
            Default::default(),
        )
    }

    pub(crate) fn open_with_budget(
        path: &Path,
        engine: Arc<dyn GeometryEngine>,
        meshes: Arc<dyn MeshProvider>,
        solver: Arc<dyn SolverEngine>,
        mode: OpenMode,
        budget: crate::resource_admission::ArchiveBudget,
    ) -> Result<Self, IoError> {
        let loaded = ContainerReader::open(path)?;
        if mode != OpenMode::Assembly
            && (!loaded.document().definitions.is_empty()
                || !loaded.document().assembly.occurrences.is_empty()
                || !loaded.document().assembly.joints.is_empty())
        {
            return Err(IoError::UnsupportedFeature(
                "assembly definition execution is not yet available".into(),
            ));
        }
        let read_only = loaded.outcome.read_only;
        let migrated = loaded
            .outcome
            .migration_report
            .as_ref()
            .is_some_and(|report| report.applied);
        let mut doc = loaded.document().clone();
        if mode == OpenMode::Copy {
            doc.assume_identity(DocumentId::new());
        }
        let title = title_for_path(path);
        let mut rt = Self::from_document(
            doc,
            title,
            (!migrated).then(|| path.to_path_buf()),
            read_only,
            engine,
            meshes,
            solver,
        );
        log_legacy_checkpoint_cache(&loaded);
        // Import sources are authoritative-for-a-record: without them the
        // `ImportStep` steps cannot replay. Loaded eagerly (unlike caches) because
        // regen starts immediately after open and the worker needs real files.
        rt.load_import_blobs(&loaded);
        rt.archive_budget = budget;
        rt.load_library_archives(&loaded)?;
        // Last-saved geometry + thumbnail. Eager for the same reason: the whole
        // value is being resident BEFORE the open-regen's first publish.
        rt.load_open_caches(&loaded);
        rt.repair_loaded_parameters()?;
        Ok(rt)
    }

    pub(crate) fn set_archive_budget(&mut self, budget: crate::resource_admission::ArchiveBudget) {
        self.archive_budget = budget;
    }

    fn from_document(
        mut doc: Document,
        title: String,
        path: Option<PathBuf>,
        read_only: bool,
        engine: Arc<dyn GeometryEngine>,
        meshes: Arc<dyn MeshProvider>,
        solver: Arc<dyn SolverEngine>,
    ) -> Self {
        // Legacy containers may carry sketches with no Sketch timeline record
        // (pre-fix interactive saves); without one every extrude commit fails
        // "profile sketch not found in plan". Backfill before anything reads
        // the timeline (regen mirror seed included).
        backfill_missing_sketch_records(&mut doc);
        let refused_marks = accepted_inputs::SavedMarks::take(&mut doc);
        // Seed the regen mirror from the (possibly persisted) geometry outputs so
        // the tree renders saved bodies immediately, before the first regen.
        // WP-VE.1: the mirror carries EFFECTIVE records — a loaded document's
        // expr-bound scalars are resolved here, so the very first regen already
        // builds the variable table's current numbers.
        let (mut effective_timeline, unresolved_variables) =
            onecad_core::regen::substituted_timeline(&doc.timeline, &doc.variables);
        let feature_pattern_errors = lower_feature_patterns(&mut effective_timeline);
        log_unresolved_variables(&unresolved_variables, "open");
        let regen = RegenSession {
            bodies: seed_regen_bodies(&doc),
            timeline: effective_timeline,
            repair: doc.repair.clone(),
            elements: doc.elements.clone(),
        };
        // Repopulate the wire split-id interner from the persisted `split_of` BEFORE
        // any plan compiles (the cross-process fix): a fresh process starts with an
        // empty interner, so a downstream op that references a split child would
        // otherwise render a bare derived uuid the worker never minted (REF_UNRESOLVED)
        // — replay-from-0 compiles the whole plan up front, before the worker re-mints
        // the child.
        reintern_split_children(regen.bodies.bodies());
        let anchor_lineage = anchor_staleness::AnchorLineage::of(&regen.timeline);
        let accepted_inputs =
            accepted_inputs::AcceptedInputs::from_marks(refused_marks, &regen.timeline);
        let import_workspace = ImportWorkspace::new(doc.id);
        Self {
            session: DocumentSession::new(doc),
            regen,
            unresolved_variables,
            feature_pattern_errors,
            instance: Uuid::new_v4(),
            operation_rollback: None,
            fencing: Arc::new(FencingCell::new(engine.current_epoch().0)),
            title,
            path,
            dirty: false,
            persisted_generation: 0,
            // Opened (or new) means "matches the file": no step since then.
            saved_history: Some(unsaved::SavedHistory::default()),
            #[cfg(test)]
            test_save_limits: None,
            read_only,
            transient_joint_repairs: BTreeSet::new(),
            mesh_cache: MeshCache::new(),
            component_cache: BTreeMap::new(),
            component_generation: 0,
            pending_display_generation: None,
            cached_meshes: HashMap::new(),
            preview_png: None,
            projection_stale: BTreeMap::new(),
            mate_axis_adopted: BTreeMap::new(),
            projection_checked: BTreeMap::new(),
            latest_snapshot: None,
            // No snapshot yet; `prepare_checkpoint` refuses before the first publish
            // regardless, and the first commit stamps the real value.
            head_epoch: WorkerEpoch(0),
            publisher: Arc::new(SnapshotPublisher::new()),
            engine,
            meshes,
            solver,
            read_query: None,
            occt_fingerprint: "pending-r-wp11".to_string(),
            job_seq: 0,
            sketch_solve: BTreeMap::new(),
            sketch_upsert_revisions: BTreeMap::new(),
            active_gesture: None,
            native_gesture: None,
            solver_lane: SolverLaneClaims::new(),
            sketch_session: None,
            pending_sketch_finish: None,
            gesture_seq: 0,
            promoted: HashMap::new(),
            staged: HashMap::new(),
            rebind_attempted: false,
            rebind_transport_failures: 0,
            anchor_lineage,
            refused_anchors: refused_anchors::RefusedAnchors::default(),
            refused_notice_shown: false,
            accepted_inputs,
            checkpoints: InMemoryCheckpointStore::with_budget(automatic_checkpoint::HOST_BUDGET),
            checkpoint_users: Arc::new(()),
            last_regen_used_checkpoint: false,
            unaccepted_edit: None,
            regen_requested_at: 0,
            stranded_regen: false,
            owed_geometry: Default::default(),
            imports: ImportBlobs::new(),
            library_archives: Default::default(),
            archive_budget: Default::default(),
            verified_library_archives: Default::default(),
            parameter_repairs: Default::default(),
            known_library_archives: Default::default(),
            library_archives_incomplete: false,
            import_workspace,
            import_names: HashMap::new(),
            import_diagnostics: HashMap::new(),
            edit_preview: edit_preview::EditPreviewSlot::default(),
            edit_operands: edit_operands::OperandReadSlot::default(),
        }
    }

    // ── Accessors ────────────────────────────────────────────────────────────

    /// The document title.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The document id (as a string).
    #[must_use]
    pub fn document_id(&self) -> String {
        self.session.document().id.to_string()
    }

    /// Opaque identity of this in-memory runtime, used only as an ABA fence.
    #[must_use]
    pub fn runtime_session(&self) -> String {
        self.instance.to_string()
    }

    /// Checks an opaque runtime token without exposing the underlying UUID.
    #[must_use]
    pub fn matches_runtime_session(&self, expected: &str) -> bool {
        self.instance.to_string() == expected
    }

    pub fn bind_geometry_read_query(
        &mut self,
        query: Arc<dyn crate::worker::ElementQuery>,
    ) -> Result<(), String> {
        if self.read_query.is_some() {
            return Err("geometry read provider is already bound".into());
        }
        self.read_query = Some(query);
        Ok(())
    }

    pub fn prepare_geometry_read(
        &self,
        document_id: &str,
        runtime_session: &str,
        snapshot: SnapshotId,
    ) -> Result<GeometryReadTicket, String> {
        if snapshot == SnapshotId(0)
            || self.document_id() != document_id
            || !self.matches_runtime_session(runtime_session)
            || self.head_snapshot_id() != Some(snapshot)
            || self.fencing.get().1 != self.head_epoch
        {
            return Err("geometry read belongs to a stale document head".into());
        }
        let query = self
            .read_query
            .clone()
            .ok_or_else(|| "geometry read provider is not bound to this runtime".to_string())?;
        Ok(GeometryReadTicket {
            instance: self.instance,
            snapshot,
            epoch: self.head_epoch,
            query,
        })
    }

    pub fn geometry_read_is_current(&self, ticket: &GeometryReadTicket) -> bool {
        self.instance == ticket.instance
            && self.head_snapshot_id() == Some(ticket.snapshot)
            && self.head_epoch == ticket.epoch
            && self.fencing.get().1 == ticket.epoch
    }

    /// Current undo depth (committed steps). Used by tests / diagnostics; the B1
    /// sketch-session squash is asserted against it.
    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.session.undo_depth()
    }

    /// Monotonic position of the undo top, including entries evicted by the cap.
    #[must_use]
    pub fn undo_position(&self) -> u64 {
        self.session.evictions() + self.session.undo_depth() as u64
    }

    /// Current redo depth (undone steps that can be replayed). Rides the
    /// projection (WP-U1) so the frontend can enable a Redo row by depth, and is
    /// what the WP-U7 sketch-cancel discard is asserted against (a discarded
    /// session must not be redoable).
    #[must_use]
    pub fn redo_depth(&self) -> usize {
        self.session.redo_depth()
    }

    /// The current document revision.
    #[must_use]
    pub fn revision(&self) -> DocumentRevision {
        self.fencing.revision()
    }

    /// Generation of the authoritative persisted document state.
    #[must_use]
    pub fn persisted_generation(&self) -> u64 {
        self.persisted_generation
    }

    /// The lock-free fencing cell (revision + epoch). The live regen driver clones
    /// this `Arc` so its gate observes concurrent edits during worker IO (R-WP11).
    #[must_use]
    pub fn fencing(&self) -> Arc<FencingCell> {
        self.fencing.clone()
    }

    /// A worker (re)start bumped the epoch (SCHEMA §8 restart + replay): adopt the
    /// new epoch so subsequent plans fence against it, and mark the document dirty
    /// so the caller's replay recomputes geometry. Called by the WorkerManager's
    /// restart hook (under the runtime lock).
    ///
    /// Returns the from-0 replay the caller must enqueue, or `None` when an
    /// accepted edit's own regen, not begun yet, will carry it (ONECAD-536).
    pub fn on_worker_restart(&mut self, epoch: WorkerEpoch) -> Option<RegenRequest> {
        self.fencing.set_epoch(epoch.0);
        self.dirty = true;
        self.replay_after_restart()
    }

    /// Re-reads the engine's live epoch into the fencing cell.
    ///
    /// Construction already seeds it, but the runtime is built BEFORE it is published
    /// into the app's runtime slot (open/import do worker IO in between), and the
    /// restart hook can only reach a runtime that is already in the slot. Resampling
    /// under the slot lock closes that window: after this call either the hook saw the
    /// runtime, or this read saw the hook's epoch (VF-B4).
    pub fn adopt_current_epoch(&self) {
        self.fencing.set_epoch(self.engine.current_epoch().0);
    }

    /// The stored save path, if any.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The body ids present at head (the regen mirror's current bodies), for STEP
    /// export (`export_step_file`). Read-only; visible-body filtering can wait.
    #[must_use]
    pub fn head_body_ids(&self) -> Vec<BodyId> {
        self.regen.bodies.bodies().iter().map(|b| b.id).collect()
    }

    /// Whether the document opened read-only (low-confidence migration).
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Whether there are unsaved changes.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// The document's variable table in declaration order (WP-VE.2).
    ///
    /// Reads the STORED table (`session`), not the substituted regen mirror: the
    /// mirror holds effective records, never variables, and a variable's own
    /// `value` is already the last evaluated number (`sync_variable_values`).
    #[must_use]
    pub fn variables(&self) -> Vec<Variable> {
        self.session.document().variables.iter().cloned().collect()
    }

    /// The document's variable table by reference — for anything that must
    /// RESOLVE it (expression evaluation is a whole-table operation, so a
    /// per-row clone would re-resolve once per row).
    #[must_use]
    pub fn variables_table(&self) -> &VariableTable {
        &self.session.document().variables
    }

    /// One module's slice of the document, if it has any (ADR-0004).
    ///
    /// The payload is returned as-is: this layer has no schema for it and must
    /// not normalize what it cannot read.
    #[must_use]
    pub fn module_state(&self, module: &ModuleId) -> Option<ModuleState> {
        self.session.document().modules.get(module).cloned()
    }

    /// Every module this document carries state for, with its schema version.
    ///
    /// Enough to report "this project uses an addon you do not have installed"
    /// without decoding a single payload.
    #[must_use]
    pub fn document_modules(&self) -> Vec<(ModuleId, u32)> {
        self.session
            .document()
            .modules
            .iter()
            .map(|(id, state)| (id.clone(), state.schema_version))
            .collect()
    }

    /// Writes or clears one module's slice, through the ordinary transaction
    /// path — so a programmatic write is as undoable as a user edit
    /// (docs/ARCHITECTURE.md §9).
    ///
    /// # Errors
    /// [`DomainError`] when the document is read-only.
    pub fn set_module_state(
        &mut self,
        module: ModuleId,
        state: Option<ModuleState>,
    ) -> Result<(), DomainError> {
        self.apply(EditCommand::SetModuleState { module, state })
            .map(|_| ())
    }

    /// The scheduler-facing subscription to the latest published snapshot.
    #[must_use]
    pub fn subscribe_snapshots(&self) -> tokio::sync::watch::Receiver<Option<Arc<ModelSnapshot>>> {
        self.publisher.subscribe()
    }

    // ── Edits ────────────────────────────────────────────────────────────────

    /// Applies one [`EditCommand`], syncing the regen mirror and bumping the
    /// revision. Returns the [`CommandOutcome`] (its [`RegenHint`] drives the
    /// scheduler).
    ///
    /// [`RegenHint`]: onecad_core::edit::RegenHint
    ///
    /// # Errors
    /// [`DomainError`] on validation failure; the document is left unchanged.
    pub fn apply(&mut self, cmd: EditCommand) -> Result<CommandOutcome, DomainError> {
        if matches!(cmd, EditCommand::ImportProject { .. }) {
            return Err(DomainError::Validation(
                "project import requires source admission".into(),
            ));
        }
        if matches!(cmd, EditCommand::Assembly { .. }) {
            return Err(DomainError::Validation(
                "assembly definition execution is not yet available".into(),
            ));
        }
        self.apply_authoritative(cmd)
    }

    /// Applies an explicitly requested assembly edit through the single writer.
    ///
    /// # Errors
    /// Returns the edit's validation error without applying it.
    pub fn apply_assembly_edit(
        &mut self,
        edit: onecad_core::edit::AssemblyEdit,
    ) -> Result<CommandOutcome, DomainError> {
        if matches!(
            edit,
            onecad_core::edit::AssemblyEdit::SetJointsAndPoses { .. }
                | onecad_core::edit::AssemblyEdit::SetBoundJointsAndPoses { .. }
                | onecad_core::edit::AssemblyEdit::MarkJointOriginRepair { .. }
        ) {
            return Err(DomainError::Validation(
                "joint poses require a fenced solve".into(),
            ));
        }
        self.apply_authoritative(EditCommand::Assembly {
            edit: Box::new(edit),
        })
    }

    fn apply_authoritative(&mut self, cmd: EditCommand) -> Result<CommandOutcome, DomainError> {
        self.require_generation_capacity()?;
        if self.read_only {
            return Err(DomainError::ReadOnly);
        }
        self.reject_timeline_body_delete(&cmd)?;
        self.reject_rename_in_open_sketch(&cmd)?;
        let mut cmd = self.hydrate_ref_intents(cmd);
        self.validate_edit_import_identities(&mut cmd)?;
        let staged = self.staged_ids_in(std::slice::from_ref(&cmd));
        let repicked = accepted_inputs::repicked_inputs(std::slice::from_ref(&cmd));
        let imported_inputs = match &mut cmd {
            EditCommand::ImportProject { project } => {
                Some(accepted_inputs::ImportedInputs::take(&mut project.records))
            }
            _ => None,
        };
        let evidence = self.stored_evidence();
        let is_rollback = matches!(cmd, EditCommand::SetRollback { .. });
        let imported_elements = match &cmd {
            EditCommand::ImportProject { project } => Some(project.elements.clone()),
            _ => None,
        };
        let undo_position = self.undo_position();
        // A new variable has no user yet: it dirties from step 0 but moves nothing.
        let records_before = if matches!(cmd, EditCommand::AddVariable { .. }) {
            0
        } else {
            self.session.document().timeline.records().len()
        };
        let (outcome, changed) = match cmd {
            EditCommand::Assembly { edit } => match *edit {
                onecad_core::edit::AssemblyEdit::CopyRoot { id, name } => {
                    self.session.copy_root_with_evidence(
                        id,
                        name,
                        self.elements_for_persistence(),
                        self.refused_input_marks().collect(),
                    )?
                }
                _ => self
                    .session
                    .apply_with_change(EditCommand::Assembly { edit })?,
            },
            other => self.session.apply_with_change(other)?,
        };
        self.note_content_edit(&outcome, undo_position, records_before);
        if let Some(prior) = imported_elements {
            self.restore_imported_elements(&prior);
        }
        let staged_changed = self.adopt_staged(staged);
        if !changed && !staged_changed {
            self.accept_authored(&evidence, &repicked);
            return Ok(outcome);
        }
        // Truncation eviction (SCHEMA §7.7): every checkpoint at or above the dirty
        // floor describes a prefix this edit just changed, so the planner would reject
        // it on every future plan — an orphan that only grows the cache. Metadata-only
        // edits carry no dirty span and touch nothing. `SetRollback` is EXEMPT: cursor
        // motion rewrites no record bytes, so every checkpoint stays hash-valid and
        // evicting them only makes the roll-forward replay from 0 (the same exemption
        // undo/redo get for free by not routing through this funnel).
        if !is_rollback {
            if let Some(dirty) = outcome.dirty {
                self.checkpoints.invalidate_from(dirty.from);
            }
        }
        self.after_mutation(outcome.dirty.map(|dirty| dirty.from));
        match &imported_inputs {
            Some(imported) => self.accept_imported(imported),
            None => self.accept_authored(&evidence, &repicked),
        }
        self.note_regen_request(outcome.regen != onecad_core::edit::RegenHint::None);
        Ok(outcome)
    }

    /// Applies a user-visible compound edit as one atomic undo step and one
    /// document revision. Any rejected member rolls the entire transaction back.
    pub fn apply_transaction(
        &mut self,
        label: &str,
        commands: Vec<EditCommand>,
    ) -> Result<CommandOutcome, DomainError> {
        if commands
            .iter()
            .any(|command| matches!(command, EditCommand::ImportProject { .. }))
        {
            return Err(DomainError::Validation(
                "project import requires source admission".into(),
            ));
        }
        if commands
            .iter()
            .any(|command| matches!(command, EditCommand::Assembly { .. }))
        {
            return Err(DomainError::Validation(
                "assembly definition execution is not yet available".into(),
            ));
        }
        self.require_generation_capacity()?;
        if self.read_only {
            return Err(DomainError::ReadOnly);
        }
        if self.active_gesture.is_some() || self.native_gesture.is_some() {
            return Err(DomainError::Validation(
                "cannot commit a feature during a sketch drag".into(),
            ));
        }
        if self.session.transaction_open() {
            return Err(DomainError::Validation(
                "cannot nest a feature transaction".into(),
            ));
        }
        let body_cleanup = self.transaction_body_cleanup(&commands)?;
        let undo_position = self.undo_position();
        let records_before = self.session.document().timeline.records().len();
        let mut hydrated = Vec::with_capacity(commands.len());
        for command in commands {
            if !matches!(&command, EditCommand::DeleteBody { body } if body_cleanup.contains(body))
            {
                self.reject_timeline_body_delete(&command)?;
            }
            self.reject_rename_in_open_sketch(&command)?;
            let mut command = self.hydrate_ref_intents(command);
            self.validate_edit_import_identities(&mut command)?;
            hydrated.push(command);
        }
        let staged = self.staged_ids_in(&hydrated);
        let repicked = accepted_inputs::repicked_inputs(&hydrated);
        let evidence = self.stored_evidence();
        self.session.begin_transaction(label);
        for command in hydrated {
            if let Err(error) = self.session.apply(command) {
                self.session.cancel_transaction();
                return Err(error);
            }
        }
        let Some(outcome) = self.session.end_transaction() else {
            return Err(DomainError::Validation("empty transaction".into()));
        };
        self.note_content_edit(&outcome, undo_position, records_before);
        self.adopt_staged(staged);
        if let Some(dirty) = outcome.dirty {
            self.checkpoints.invalidate_from(dirty.from);
        }
        // Removed producer rows must not be re-adopted or persisted as phantom bodies.
        for body in body_cleanup {
            self.regen.bodies.remove(body);
        }
        self.after_mutation(outcome.dirty.map(|dirty| dirty.from));
        self.accept_authored(&evidence, &repicked);
        self.note_regen_request(outcome.regen != onecad_core::edit::RegenHint::None);
        Ok(outcome)
    }

    /// Arms a one-shot rollback receipt for the transaction that just committed.
    /// Must be called before releasing the runtime's authoring lock.
    pub fn arm_operation_rollback(
        &mut self,
        record_ids: Vec<RecordId>,
        prior_undo_position: u64,
    ) -> Option<String> {
        if record_ids.is_empty() || self.undo_position() != prior_undo_position + 1 {
            self.operation_rollback = None;
            return None;
        }
        let token = Uuid::new_v4().to_string();
        self.operation_rollback = Some(OperationRollbackReceipt {
            token: token.clone(),
            instance: self.instance,
            revision: self.revision(),
            undo_depth: self.session.undo_depth(),
            record_ids,
        });
        Some(token)
    }

    /// Conditionally undoes exactly the operation transaction named by `token`.
    /// Any intervening authoring mutation changes revision/depth and fails closed.
    pub fn rollback_failed_operation(&mut self, token: &str) -> OperationRollbackResult {
        let Some(receipt) = self.operation_rollback.take() else {
            return OperationRollbackResult {
                rolled_back: false,
                reason: "unknownOrConsumed",
                revert: None,
            };
        };
        if receipt.token != token {
            self.operation_rollback = Some(receipt);
            return OperationRollbackResult {
                rolled_back: false,
                reason: "tokenMismatch",
                revert: None,
            };
        }
        if receipt.instance != self.instance
            || receipt.revision != self.revision()
            || receipt.undo_depth != self.session.undo_depth()
            || receipt.record_ids.is_empty()
        {
            return OperationRollbackResult {
                rolled_back: false,
                reason: "stale",
                revert: None,
            };
        }
        let revert = self.undo();
        OperationRollbackResult {
            rolled_back: revert.is_some(),
            reason: if revert.is_some() {
                "rolledBack"
            } else {
                "blocked"
            },
            revert,
        }
    }

    /// Rejects `DeleteBody` for a body the timeline produces. The Session cannot see
    /// the regen mirror, and since [`adopt_regen_bodies`] gives every regen body a
    /// document row, its `contains` check would let the delete "succeed" while the
    /// projection keeps listing the regen row — a silent no-op. Timeline geometry is
    /// deleted by deleting its producing feature.
    ///
    /// [`adopt_regen_bodies`]: onecad_core::edit::DocumentSession::adopt_regen_bodies
    fn reject_timeline_body_delete(&self, cmd: &EditCommand) -> Result<(), DomainError> {
        if let EditCommand::DeleteBody { body } = cmd {
            if self.regen.bodies.contains(*body) {
                return Err(DomainError::Validation(format!(
                    "body {body} is produced by the timeline — delete its producing feature instead"
                )));
            }
        }
        Ok(())
    }

    /// Refuses a variable rename while a sketch is open (ONECAD-372).
    ///
    /// A rename rewrites sketch dimensions, but the open visit holds snapshots with
    /// the old name (its entry state, a drag's `before`) and can only squash or
    /// discard a run of its own sketch edits. A rename in that run would leave
    /// Cancel unable to discard, so the visit ends first.
    fn reject_rename_in_open_sketch(&self, cmd: &EditCommand) -> Result<(), DomainError> {
        let open = self.sketch_session.is_some()
            || self.active_gesture.is_some()
            || self.native_gesture.is_some();
        if open && matches!(cmd, EditCommand::RenameVariable { .. }) {
            return Err(DomainError::Validation(
                "finish or cancel the open sketch before renaming a variable".into(),
            ));
        }
        Ok(())
    }

    // ── intent hydration (HISTORY-HARDEN H5) ─────────────────────────────────

    /// Stamps the worker's frozen `intent.descriptor` evidence onto the element
    /// refs of an op being **minted or re-edited**, so the ladder scores real
    /// evidence (SCHEMA §10 descriptor features) instead of falling through to a
    /// bare-anchor nearest-centroid match at `total_weight 0.25`.
    ///
    /// Two rules, both load-bearing:
    ///
    /// * **Fill iff `intent.is_none()`.** An existing intent is the descriptor as
    ///   the element stood WHEN THE REF WAS AUTHORED (Invariant 2 — evidence, never
    ///   identity). Refreshing it would freeze post-move evidence onto a pre-move
    ///   ref, i.e. teach the ladder that the moved geometry was always the intended
    ///   one — the exact silent-rebind class this wave exists to kill.
    /// * **Mint / re-edit only.** This runs on the [`EditCommand`] funnel, never on
    ///   load. A document opened from disk keeps `intent: None` on every legacy ref,
    ///   so its `document.json` bytes and its golden `history_prefix_hash` are
    ///   unchanged (the WP-FIX W4 `host_face` no-backfill discipline).
    ///
    /// Evidence comes from the H4 promotion cache, the only place Rust holds a
    /// worker-authored descriptor per persistent [`ElementId`]. A ref whose element
    /// was never promoted through this runtime (a FE-authored id, a legacy record,
    /// a ref carrying no `primary`) is left exactly as authored — anchor-only, the
    /// pre-H5 behaviour, never a fabricated descriptor.
    fn hydrate_ref_intents(&self, cmd: EditCommand) -> EditCommand {
        match cmd {
            EditCommand::AddOperation {
                mut record,
                at_cursor,
            } => {
                if let Operation::Known(known) = &mut record.op {
                    self.stamp_intents(known);
                }
                EditCommand::AddOperation { record, at_cursor }
            }
            EditCommand::UpdateOperationParams { record, mut op } => {
                if let Operation::Known(known) = &mut op {
                    self.stamp_intents(known);
                }
                EditCommand::UpdateOperationParams { record, op }
            }
            // The SCHEMA §9 `legacyReferenceFace` repair CREATES a ref rather than
            // rebinding one, so nothing upstream ever stamped it: without this the
            // reference face would be the LEAST-evidenced ref in the document —
            // anchor only — exactly where two congruent faces tie on every replay.
            // Scoped to that one path on purpose; the other `InputPath`s rebind refs
            // whose evidence the repair panel already carries.
            EditCommand::EditOperationInput {
                record,
                path: path @ InputPath::ChamferReferenceFace { .. },
                reference,
            } => {
                let reference = match reference {
                    InputRef::Element(mut element) => {
                        self.stamp_intent(&mut element);
                        InputRef::Element(element)
                    }
                    other => other,
                };
                EditCommand::EditOperationInput {
                    record,
                    path,
                    reference,
                }
            }
            other => other,
        }
    }

    /// Fills the `intent` of every unstamped element ref of `op` from the promotion
    /// cache. See [`hydrate_ref_intents`](Self::hydrate_ref_intents) for the rules.
    fn stamp_intents(&self, op: &mut KnownOperation) {
        for reference in op.element_refs_mut() {
            self.stamp_intent(reference);
        }
    }

    /// Fills ONE unstamped ref's `intent` from the promotion cache. An already
    /// stamped ref, a ref with no primary, and an element the cache has no
    /// descriptor for are all left exactly as they are (H5 fill-iff-None).
    fn stamp_intent(&self, reference: &mut ElementRef) {
        if reference.import_source_identity.is_none() {
            if let Some(primary) = reference.primary.as_ref() {
                reference.import_source_identity = self
                    .staged
                    .get(&primary.element)
                    .or_else(|| self.regen.elements.get(&primary.element))
                    .and_then(|entry| entry.import_source_identity.clone());
            }
        }
        if reference.intent.is_some() {
            return;
        }
        let Some(primary) = reference.primary.as_ref() else {
            return;
        };
        let Some((kind, descriptor)) = self.promoted_evidence(&primary.element) else {
            return;
        };
        reference.intent = Some(IntentQuery {
            // The descriptor policy axis the evidence was computed under — the
            // same `descriptorVersion` every plan is compiled with, so a future
            // bump invalidates stored intents through one knob (SCHEMA §6/§13).
            version: PolicyVersions::default().descriptor,
            kind,
            descriptor,
            extra: Default::default(),
        });
    }

    /// The newest worker-authored `(kind, descriptor)` the promotion cache holds for
    /// `element`, or `None` when the element was never promoted here or the worker
    /// returned no descriptor for it.
    ///
    /// The cache is keyed by `(snapshot, body, topoKey)`, so the same persistent id
    /// can appear once per retained generation; the NEWEST generation's evidence is
    /// the one the ref is being authored against.
    fn promoted_evidence(&self, element: &ElementId) -> Option<(ElementKind, serde_json::Value)> {
        self.promoted
            .iter()
            .filter(|((_, _, _), entry)| &entry.element_id == element)
            .filter_map(|((snapshot, _, _), entry)| {
                entry.descriptor.clone().map(|d| (*snapshot, entry.kind, d))
            })
            .max_by_key(|(snapshot, _, _)| snapshot.0)
            .map(|(_, kind, descriptor)| (kind, descriptor))
    }

    /// Undoes the newest committed edit. `None` if nothing was undone (read-only,
    /// an open drag gesture, an open transaction, or an empty undo stack).
    ///
    /// See [`revert_report`](Self::revert_report) for what the returned
    /// [`RevertReport`] guarantees.
    pub fn undo(&mut self) -> Option<RevertReport> {
        if self.require_generation_capacity().is_err() {
            return None;
        }
        if self.read_only || self.revert_blocked_by_gesture("undo") {
            return None;
        }
        let pending_import_elements = self
            .session
            .project_import_history(onecad_core::edit::HistoryDirection::Undo)
            .map(|project| {
                project.capture_elements(
                    self.staged.iter(),
                    &self.regen.bodies,
                    &self.session.document().elements,
                )
            })
            .transpose()
            .ok()?;
        let imported_elements = self
            .session
            .capture_project_import_identities(self.regen.elements.iter(), &self.regen.bodies)
            .ok()?;
        let outcome = self.session.undo()?;
        if let Some(elements) = imported_elements {
            self.remove_imported_elements(&elements);
        }
        if let Some(elements) = pending_import_elements {
            self.discard_pending_import_elements(&elements);
        }
        let dirty_floor = outcome.dirty_floor;
        if let Some(session) = &mut self.sketch_session {
            session.history_valid = false;
        }
        let report = self.revert_report(outcome);
        self.after_mutation(dirty_floor);
        self.note_regen_request(report.regen.is_some());
        self.drop_stale_sketch_session();
        Some(report)
    }

    /// Redoes the newest undone edit. `None` if nothing was redone.
    ///
    /// # Errors
    /// [`DomainError`] if a replayed command fails.
    pub fn redo(&mut self) -> Result<Option<RevertReport>, DomainError> {
        self.require_generation_capacity()?;
        if self.read_only || self.revert_blocked_by_gesture("redo") {
            return Ok(None);
        }
        let imported_elements = self
            .session
            .project_import_history(onecad_core::edit::HistoryDirection::Redo)
            .map(|project| {
                self.validate_import_redo_namespace(project)?;
                Ok::<_, DomainError>(project.elements.clone())
            })
            .transpose()?;
        let Some(outcome) = self.session.redo()? else {
            return Ok(None);
        };
        if let Some(elements) = imported_elements {
            self.restore_imported_elements(&elements);
        }
        let dirty_floor = outcome.dirty_floor;
        if let Some(session) = &mut self.sketch_session {
            session.history_valid = false;
        }
        let report = self.revert_report(outcome);
        self.after_mutation(dirty_floor);
        self.note_regen_request(report.regen.is_some());
        self.drop_stale_sketch_session();
        Ok(Some(report))
    }

    /// Whether a revert must stand down because a drag gesture is open (SP-0 D3
    /// audit of HISTORY-HARDEN H8).
    ///
    /// H8 gave undo/redo a real dirty floor, checkpoint eviction and a
    /// `RevertToEnd`, but never looked at [`active_gesture`](Self::active_gesture).
    /// The regen half of that is harmless — replay never issues `SketchUpsert`, so
    /// it cannot touch the worker's solver store. The DOCUMENT half is not:
    /// `begin_gesture` snapshots a `before` memento and the runtime lock is
    /// released between begin and end, so ⌘Z mid-drag (nothing in
    /// `useShortcuts`/`SketchController` gates it on the pointer being down)
    /// interleaves like this:
    ///
    /// 1. `begin_gesture` captures `before` = sketch S₁;
    /// 2. `undo` reverts the last edit ⇒ the document holds S₀;
    /// 3. pointer-up: `end_gesture` builds `after` from **S₁** and commits
    ///    `SketchDragGesture { before: S₁, after }`, which writes S₁+drag straight
    ///    back into the document.
    ///
    /// The undo is silently un-done — a confident wrong answer, the exact class
    /// this stack exists to eliminate. Standing down is the same shape the
    /// `read_only` early-return already uses: `None` ⇒ the api layer emits an
    /// unchanged projection, schedules no regen and notes no mutation. It is also
    /// what every mainstream CAD does with an undo chord mid-drag.
    ///
    /// Refusing on ANY open gesture (not just one on the reverted sketch) is
    /// deliberate: the outcome only names a dirty floor, not the sketches an
    /// inverse restores, so "is this revert the drag's sketch?" is not answerable
    /// here without over-reaching into the edit layer. A gesture is a momentary
    /// pointer-down state; refusing for its duration costs nothing.
    fn revert_blocked_by_gesture(&self, what: &str) -> bool {
        if self.native_gesture.is_some() {
            tracing::warn!("{what}: refused while a native gesture owns the document");
            return true;
        }
        let Some(g) = self.active_gesture.as_ref() else {
            return false;
        };
        tracing::warn!(
            sketch = %g.sketch_id,
            gesture = g.gesture_id,
            "{what}: refused — a drag gesture is open (its `before` memento would resurrect the reverted state)"
        );
        true
    }

    /// Turns a session-level [`UndoOutcome`] into the runtime-level [`RevertReport`]:
    /// evict the checkpoints the revert invalidated, then name the regen the caller
    /// must schedule (HISTORY-HARDEN H8).
    ///
    /// Two rules, both load-bearing and deliberately using DIFFERENT floors:
    ///
    /// * **Eviction takes the RAW floor.** Undo/redo used to bypass the truncation
    ///   eviction entirely (WP-FIX W2). That exemption rested on undo's request being
    ///   `ToEnd { from: 0 }`, whose checkpoint ceiling is `0.checked_sub(1) == None`:
    ///   a revert could never SELECT a checkpoint, so leaving stale ones around was
    ///   merely untidy. H8 threads a real floor, so a revert now selects one — and the
    ///   only thing standing between it and a checkpoint minted over the state the
    ///   revert just undid is the planner's stored-prefix-hash filter, i.e. a single
    ///   guard on a cache the revert is now allowed to read. It gets the same
    ///   truncation eviction every other mutation gets. The RAW floor is used (not the
    ///   clamped one) so an undo-of-append at index `i` drops only the checkpoints at
    ///   `≥ i`, keeping the still-valid one below it — a truncation, not a wipe.
    /// * **The regen request takes the CLAMPED floor** — `min(floor, applied − 1)`
    ///   over the cursor AFTER the inverse applied. Without the clamp an
    ///   undo-of-append yields `from == applied`, which the planner answers with an
    ///   empty plan ⇒ `NoOp` ⇒ the undone body STAYS on screen. `applied == 0`
    ///   saturates to `from: 0`, the planner's clear-publish path.
    ///
    /// The request is minted HERE, as a [`RegenRequest::RevertToEnd`], so no caller can
    /// accidentally hand the H6a edit-lane veto a `from > 0` that came from an undo.
    fn revert_report(&mut self, outcome: UndoOutcome) -> RevertReport {
        self.forget_reverted_edits();
        let Some(floor) = outcome.dirty_floor else {
            // Nothing the timeline regenerates moved (a sketch-visibility undo).
            return RevertReport { regen: None };
        };
        self.checkpoints.invalidate_from(floor);
        let applied = self.session.document().timeline.cursor();
        let from = floor.min(applied.saturating_sub(1));
        tracing::debug!(
            floor,
            from,
            applied,
            "revert: dirty floor threaded (checkpoints evicted from the raw floor)"
        );
        RevertReport {
            regen: Some(RegenRequest::RevertToEnd { from }),
        }
    }

    /// Drops an open sketch session whose enter watermark now EXCEEDS the (shrunk)
    /// undo depth (finding 2a). A document undo/redo that pops below the session's
    /// enter point invalidates the depth-based watermark: a later finish/cancel would
    /// squash a range that no longer maps to the session's steps. Dropping the session
    /// keeps the granular steps (safe: no squash, just a noisier stack). Called after
    /// every depth-shrinking runtime mutation (undo/redo).
    fn drop_stale_sketch_session(&mut self) {
        if let Some(s) = &self.sketch_session {
            if s.retained_watermark(self.session.evictions()) > self.session.undo_depth() {
                self.sketch_session = None;
            }
        }
    }

    /// Records an edit-lane content edit that accepted geometry does not yet
    /// reflect. `position_before` is the undo position the
    /// edit was applied at.
    ///
    /// A pure append (`dirty.from` at or past the previous end of the timeline)
    /// is not one: it adds records and moves nothing that existed, so no stored
    /// anchor is stale because of it. Its own request still claims its step.
    fn note_content_edit(
        &mut self,
        outcome: &CommandOutcome,
        position_before: u64,
        records_before: usize,
    ) {
        let (onecad_core::edit::RegenHint::ToEnd, Some(dirty)) = (outcome.regen, outcome.dirty)
        else {
            return;
        };
        if dirty.from >= records_before {
            return;
        }
        self.unaccepted_edit = Some(match self.unaccepted_edit {
            Some(edit) => UnacceptedEdit {
                floor: edit.floor.min(dirty.from),
                undo_mark: edit.undo_mark.min(position_before),
            },
            None => UnacceptedEdit {
                floor: dirty.from,
                undo_mark: position_before,
            },
        });
    }

    /// A revert that unwound past the first unaccepted edit restored the state
    /// accepted geometry was built from: nothing is left to claim (H8).
    fn forget_reverted_edits(&mut self) {
        if self
            .unaccepted_edit
            .is_some_and(|edit| self.undo_position() <= edit.undo_mark)
        {
            self.unaccepted_edit = None;
        }
    }

    /// The floor of the edits a plan for `request` carries, from which
    /// [`ShownSteps::claim`](accepted_inputs::ShownSteps::claim) derives its SCHEMA
    /// §7.2 `editedFrom`.
    ///
    /// The request names only the edit that queued it. A regen that was
    /// cancelled or superseded never published, so its edit is still newer than
    /// every stored anchor; the plan that finally runs must claim it too, even
    /// when it was queued by a later edit, an undo of a DIFFERENT edit, or a
    /// worker-restart replay. Otherwise the resolver's descriptor-tie veto is
    /// silently disarmed for geometry that did move. A revert that restored the
    /// accepted state still claims nothing.
    fn edit_claim(&self, request: RegenRequest) -> Option<usize> {
        let outstanding = self.unaccepted_edit.map(|edit| edit.floor);
        match request {
            RegenRequest::ToStep(_) => None,
            RegenRequest::ToEnd { from } => Some(outstanding.map_or(from, |floor| floor.min(from))),
            RegenRequest::RevertToEnd { .. } => outstanding,
        }
    }

    /// Re-mirror a mutation while retaining verdicts below its dirty floor, bump
    /// the fencing revision, and mark unsaved. None means no timeline invalidation.
    fn after_mutation(&mut self, dirty_floor: Option<usize>) {
        self.pending_sketch_finish = None;
        if let Some(session) = &mut self.sketch_session {
            session.history_redo = 0;
        }
        self.sync_regen_timeline(dirty_floor);
        if dirty_floor.is_some_and(|floor| floor < self.regen.timeline.cursor()) {
            self.owed_geometry.note_applied_change();
        }
        self.note_anchor_lineage();
        // Mirror the authoritative document's SEEDED repair gates (SCHEMA §7.3)
        // into the regen copy — that copy is what `begin_regen` reads for its
        // execution ceiling and what `save` persists. Only the seeded subset is
        // synced: worker-published repair items live solely on the regen side and
        // must not be clobbered by an edit.
        let seeded = self.session.document().repair.seeded_items();
        self.regen.repair.sync_seeded(seeded);
        // Re-register the regen bodies' document rows: `Inverse::RestoreBodies`
        // restores the WHOLE registry, so an undo erases rows adopted after the edit
        // it reverts. Insert-only — user-authored name/visible survive.
        self.session.adopt_regen_bodies(&self.regen.bodies);
        self.fencing.bump_revision();
        self.persisted_generation = self
            .persisted_generation
            .checked_add(1)
            .expect("persisted generation exhausted");
        self.dirty = true;
    }

    /// Records that the mutation just applied asked its caller for a regen.
    ///
    /// A dirty timeline alone is not that: a draft added behind the cursor and a
    /// correction made while opening dirty it and queue nothing. Recording those
    /// would leave the hooks waiting for a job that never comes.
    fn note_regen_request(&mut self, requested: bool) {
        if requested {
            self.regen_requested_at = self.fencing.revision().0;
        }
    }

    /// Whether the job just finished was superseded ONLY by mutations that queue
    /// no regen (rename, colour, visibility): same worker epoch, and no
    /// regen-requesting edit since the job was prepared. Then nobody else will
    /// produce the geometry it owed. Any other supersede has its own successor
    /// (the edit's request, an undo's, the restart replay), and re-running here
    /// would race it and could hand its awaiter a terminal for the wrong work.
    fn superseded_without_successor(
        &self,
        expected: (
            onecad_core::ids::DocumentRevision,
            onecad_core::ids::WorkerEpoch,
        ),
    ) -> bool {
        self.fencing.get().1 == expected.1 && self.regen_requested_at <= expected.0 .0
    }

    /// Consumes the "geometry owed, no successor queued" mark of the last
    /// `finish_regen`. The regen driver re-prepares its request when it is set.
    pub fn take_stranded_regen(&mut self) -> bool {
        std::mem::take(&mut self.stranded_regen)
    }

    fn require_generation_capacity(&self) -> Result<(), DomainError> {
        if self.persisted_generation == u64::MAX {
            return Err(DomainError::Validation(
                "persisted generation exhausted".into(),
            ));
        }
        Ok(())
    }

    /// Rebuilds the regen mirror timeline from the authoritative session timeline
    /// (records + cursor). Only the invalidated suffix starts Dirty: checkpoint
    /// replay does not execute the unchanged prefix, so its verdicts must survive.
    ///
    /// WP-VE.1: the mirror is the document's **effective** form — every
    /// expression-driven `Scalar` resolved against the current variable table on
    /// this copy, never on the stored records. Rebuilding it here (rather than
    /// inside `begin_regen`) is what keeps ONE substituted record set behind the
    /// planner hash, the wire lowering, and the executor's replay-from-0
    /// re-plan. A step whose expression cannot resolve is stamped
    /// `StepState::Error` immediately — the state is a pure function of
    /// (records, variables), so it needs no worker round-trip to be true.
    fn sync_regen_timeline(&mut self, dirty_floor: Option<usize>) {
        let doc = self.session.document();
        let (mut mirror, unresolved) =
            onecad_core::regen::substituted_timeline(&doc.timeline, &doc.variables);
        let feature_pattern_errors = lower_feature_patterns(&mut mirror);
        log_unresolved_variables(&unresolved, "edit");
        timeline_states::retain_prefix_states(&self.regen.timeline, &mut mirror, dirty_floor);
        self.regen.timeline = mirror;
        self.unresolved_variables = unresolved;
        self.feature_pattern_errors = feature_pattern_errors;
        self.mark_parameter_repair_state();
    }

    // ── Regen (the driver body) ──────────────────────────────────────────────

    /// Compiles and drives a regen plan to its terminal **inline** (holding the
    /// caller's `&mut self`). Kept for direct callers/tests; the live app path uses
    /// the lock-free [`begin_regen`](Self::begin_regen) → drive →
    /// [`finish_regen`](Self::finish_regen) split so a slow worker never blocks
    /// edits and fencing goes live.
    ///
    /// Because this variant holds the runtime lock for the whole run, the fencing
    /// gate cannot change during it (no edit can land) — sound, but fencing is
    /// inert here by construction.
    pub async fn run_regen(&mut self, request: RegenRequest, cancel: CancelToken) -> RegenReport {
        let Some(prepared) = self.begin_regen(request) else {
            return self.noop_report();
        };
        let mut driven = prepared.drive(cancel.clone()).await;
        // Phase 2.5/2.6 (WP-D1): a halted publish gets ONE from-0 isolation pass,
        // and only its result is finished — the halted one is never published.
        if let Some(isolation) = self.begin_isolation_regen(&driven) {
            driven = adopt_isolated(driven, isolation.drive(cancel).await);
        }
        self.finish_regen(driven)
    }

    async fn run_regen_requiring_checkpoint(
        &mut self,
        request: RegenRequest,
        cancel: CancelToken,
    ) -> RegenReport {
        let Some(prepared) = self.begin_regen(request) else {
            return self.noop_report();
        };
        // This continuation depends on identities bound into the checkpoint.
        // A from-zero isolation retry would lose that proof.
        let driven = prepared.drive_with_checkpoint_policy(cancel, true).await;
        self.finish_regen(driven)
    }

    /// A `NoOp` [`RegenReport`] stamped at the current revision — shared by the inline
    /// [`run_regen`](Self::run_regen) empty-plan path and the production driver's
    /// empty-plan branch (`lib.rs`), so a no-op-producing request STILL emits exactly
    /// one completion and the frontend awaiter's `regen-finished{noop}` anti-hang
    /// terminal fires in production (MODEL-HARDEN finding 4). No plan was compiled, so
    /// `source_revision` is the current revision — nothing older to correlate against.
    ///
    /// **`failed_steps` is NOT empty here** (W5 result truth). A broken `Scalar`
    /// binding gates the plan strictly below the offending step
    /// ([`begin_regen`](Self::begin_regen)), and a gate at step 0 leaves nothing
    /// legal to execute at all — which is exactly the single-feature document a
    /// user meets when they delete a variable an extrude is still bound to. That
    /// noop is a no-op only in the sense that no OP ran: a step really is in
    /// `StepState::Error`, and reporting silence made the frontend's correlation
    /// call the edit a success. The steps come from
    /// [`unresolved_variables`](Self::sync_regen_timeline), which is a pure
    /// function of (records, variables) and needs no worker round-trip — so a
    /// document with no broken binding still reports exactly nothing.
    #[must_use]
    pub fn noop_report(&self) -> RegenReport {
        let rev = self.fencing.revision().0;
        RegenReport {
            runtime_session: self.instance.to_string(),
            outcome: Outcome::NoOp,
            revision: rev,
            source_revision: rev,
            snapshot_id: 0,
            changed: Vec::new(),
            removed: Vec::new(),
            needs_repair: Vec::new(),
            failed_steps: self
                .unresolved_variables
                .values()
                .map(|u| FailedStep {
                    record_id: u.record_id.to_string(),
                    message: u.message.clone(),
                    diagnostics: Vec::new(),
                })
                .chain(self.feature_pattern_errors.values().filter(|error| {
                    matches!(
                        error.disposition,
                        onecad_core::regen::feature_pattern::FeaturePatternFailureDisposition::InvalidCommand
                    )
                }).map(|error| FailedStep {
                        record_id: error.record_id.to_string(),
                        message: error.message.clone(),
                        diagnostics: Vec::new(),
                    }))
                .collect(),
            diagnostics: Vec::new(),
            affected_bodies: BTreeMap::new(),
            timings: RegenTimings::default(),
        }
    }

    /// Phase 1 (**locked**): compile the plan against the current timeline, capture
    /// the fencing tokens, and **clone** the regen session so the executor can drive
    /// lock-free on the copy. `None` for an empty plan. Enforces D1 body-id
    /// adoption via [`AdoptingEngine`].
    pub fn begin_regen(&mut self, request: RegenRequest) -> Option<PreparedRegen> {
        let revision = self.fencing.revision().0;
        let preview = matches!(request, RegenRequest::ToStep(_));
        let mut prepared = self.prepare_regen(request);
        if prepared.is_none() && !preview && self.owed_geometry.empty_plan_replays() {
            prepared = self.prepare_regen(RegenRequest::RevertToEnd { from: 0 });
        }
        self.owed_geometry
            .note_begin(revision, prepared.is_some() && !preview);
        prepared
    }

    /// The body of [`begin_regen`](Self::begin_regen), before the owed-geometry
    /// bookkeeping (ONECAD-536) records what the prepared job now covers.
    fn prepare_regen(&mut self, request: RegenRequest) -> Option<PreparedRegen> {
        // ONECAD-369: commit preempts preview — a publishing regen must never
        // queue behind a full edit-preview replay on the kernel lane.
        self.cancel_edit_preview();
        let planning_started = std::time::Instant::now();
        let ctx = PlanContext {
            policy_versions: PolicyVersions::default(),
            occt_fingerprint: self.occt_fingerprint.clone(),
        };
        let graph = DependencyGraph::new(); // linear timeline: order is authoritative.
                                            // Hand the checkpoint metadata to the planner (SCHEMA §7.7): a compatible
                                            // checkpoint at/below the dirty floor accelerates the base (incremental regen).
                                            //
                                            // An unaccepted input at step 1 is claimed with `editedFrom: 0`, which the
                                            // executor drops from the replay that replaces an unrestorable checkpoint
                                            // (SCHEMA §7.2 `checkpointFallbackReplay`): such a plan starts from 0.
        let shown = self.shown_steps();
        let claims_from_start = shown.claim(None, usize::MAX, &BTreeSet::new()) == Some(0);
        let checkpoint_metas = if claims_from_start || self.regen.elements.has_quarantined() {
            Vec::new()
        } else {
            self.offered_checkpoints()
        };
        // SCHEMA §7.3 `TransformBody` edit-safety gate: a seeded NeedsRepair step's
        // refs may only re-resolve through the repair flow, so the plan stops
        // strictly BELOW the lowest seeded step (publish ≤ m−1, Invariant 6).
        //
        // WP-VE.1 shares that ceiling: a step whose `Scalar` expression names a
        // missing variable MUST NOT execute on its stale cached value, so the plan
        // stops strictly below the lowest broken binding too. Whichever gate is
        // lower wins; the step itself already carries `StepState::Error` from
        // `sync_regen_timeline`, and everything after it stays Dirty — the same
        // shape as any other failed step.
        let gate = [
            self.parameter_repair_gate(None),
            self.regen.repair.first_seeded_step(),
            self.unresolved_variables.keys().next().copied(),
            self.feature_pattern_errors.keys().next().copied(),
        ]
        .into_iter()
        .flatten()
        .min();
        let ceiling = match gate {
            None => None,
            // A gate on step 0 leaves nothing legal to execute at all.
            Some(0) => {
                tracing::info!(
                    "begin_regen: repair/variable gate at step 0 → nothing may execute (noop)"
                );
                return None;
            }
            Some(s) => Some(s - 1),
        };
        let mut plan = RegenPlanner::plan_with_ceiling(
            &self.regen.timeline,
            &graph,
            &checkpoint_metas,
            request,
            &ctx,
            ceiling,
        );
        // An empty plan publishes nothing: with only suppressed steps above it, a checkpoint
        // would leave what an undo or the rollback bar took away on screen.
        if plan.is_empty() && plan.restore.is_some() {
            plan = RegenPlanner::without_checkpoint(&self.regen.timeline, plan.target_step);
        }
        if plan.is_empty() {
            self.last_regen_used_checkpoint = false;
            // TRUST F2: an empty op list is NOT always "nothing to do". When the request
            // covers the whole applied prefix and every op in it is suppressed (or nothing
            // is applied at all), the correct result is NO geometry — reporting NoOp here
            // left the last published bodies on screen AND in the saved container.
            if let Some(mut prepared) = self.prepare_clear_regen(&plan) {
                prepared.planner_ms = planning_started.elapsed().as_millis() as u64;
                tracing::info!("begin_regen: EMPTY plan → CLEAR publish (all ops suppressed)");
                return Some(prepared);
            }
            tracing::info!("begin_regen: EMPTY plan (noop)");
            return None;
        }
        let job = self.next_job_id();
        // The target the planner SETTLED on (request clamp + §7.3/WP-VE.1 ceiling) —
        // captured before `into_request` consumes the plan, because a WP-D1 isolation
        // pass must re-plan against exactly this ceiling, not re-derive it.
        let target_step = plan.target_step;
        let (plan_rev, epoch) = self.fencing.get();
        let artifacts = PlanArtifacts {
            tessellate: Some(TessellateSpec {
                lod: DISPLAY_LOD,
                include_edges: true,
            }),
        };
        // `edited_from` comes from the REQUEST and the outstanding edits, not the plan
        // (SCHEMA §7.2). Which steps of this pass it outdated is decided per input.
        let edited_from = self.edit_claim(request);
        let claim = shown.claim(edited_from, target_step, &BTreeSet::new());
        let mut plan_req = plan
            .into_request(job, plan_rev, epoch, PolicyVersions::default(), artifacts)
            .with_edited_from(claim);
        // Attach the selected checkpoint's stored artifacts so the executor's
        // RestoreCheckpoint reconstructs the base from them (review F3). A missing
        // stored checkpoint leaves them `None` ⇒ the worker reports `restored:false`
        // ⇒ replay-from-0 (Invariant 7).
        self.last_regen_used_checkpoint = plan_req.base_checkpoint.is_some();
        if let Some(cp) = &plan_req.base_checkpoint {
            if let Some(mut stored) = self.checkpoints.load(cp.step_index) {
                if let Some(context) = &mut stored.artifacts.context {
                    context.rebase_elements(&self.regen.elements);
                }
                plan_req.base_checkpoint_artifacts = Some(stored.artifacts);
            }
        }
        let replay_scope = anchor_staleness::ReplayScope {
            floor: match plan_req.base_checkpoint {
                Some(_) => plan_req.start_step().unwrap_or(0),
                None => 0,
            },
            to_end: !matches!(request, RegenRequest::ToStep(_)),
        };
        let base_hash_prefix = hash_prefix(plan_req.expected_base_hash.as_str());
        let step_count = plan_req.ops.len();
        tracing::info!(
            job = %job.0,
            rev = plan_rev.0,
            epoch = epoch.0,
            base = %base_hash_prefix,
            steps = step_count,
            checkpoint = self.last_regen_used_checkpoint,
            "begin_regen: steps=[{}]",
            plan_req
                .ops
                .iter()
                .map(|o| format!("{}:{}", o.operation.op_type(), o.record_id))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let prior: Vec<BodyId> = self
            .latest_snapshot
            .as_ref()
            .map(|s| s.bodies.iter().map(|b| b.body).collect())
            .unwrap_or_default();
        let executed: BTreeSet<RecordId> = plan_req.ops.iter().map(|o| o.record_id).collect();
        let clock = Arc::new(EngineClock::default());
        Some(PreparedRegen {
            work: PreparedWork::Plan {
                plan_req: Box::new(plan_req),
                // D1: worker-minted `created` ids must match an op in the plan the
                // engine is handed and be unique. Replay-from-0 base is empty, so
                // collisions are in-plan.
                engine: Box::new(
                    AdoptingEngine::new(self.engine.clone(), HashSet::new())
                        .with_clock(clock.clone()),
                ),
            },
            scratch: self.clone_regen_session(),
            fencing: self.fencing.clone(),
            publisher: self.publisher.clone(),
            checkpoints_in_use: self.checkpoint_users.clone(),
            instance: self.instance,
            expected: (plan_rev, epoch),
            lod: DISPLAY_LOD,
            prior,
            executed,
            job: Some(job),
            base_hash_prefix,
            step_count,
            mesh_sink: MeshSink::default(),
            planner_ms: planning_started.elapsed().as_millis() as u64,
            clock,
            target_step,
            replay_scope,
            edited_from,
            isolation: None,
        })
    }

    /// Phase 1 for the **CLEAR** case (TRUST F2): a regen whose op list is empty
    /// *because every op it covers is suppressed* (or because nothing is applied at
    /// all) must still publish — as **no geometry** — instead of reporting `NoOp` and
    /// leaving the previous bodies on screen and in the saved container.
    ///
    /// `None` (⇒ keep the `NoOp` terminal) whenever the emptiness is the benign kind:
    /// any unsuppressed applied op inside the plan's target range — a request past the
    /// applied end ("nothing new to do") or a checkpoint-based plan whose restored base
    /// still holds the geometry — or a document with no geometry to clear at all.
    ///
    /// An empty `ExecutePlan` is outside the wire contract. The unlocked clear drive
    /// instead resets and reopens the existing worker session, validating its empty
    /// head and adopting the advanced epoch. The normal fenced finish publishes the
    /// empty snapshot. This also keeps read contexts usable before the next feature.
    fn prepare_clear_regen(&self, plan: &RegenPlan) -> Option<PreparedRegen> {
        let target = self.fully_suppressed_target(plan)?;
        // Only meaningful if there IS geometry to drop. A never-regenerated blank
        // document keeps its `NoOp` terminal (no spurious empty publish).
        let mut prior: Vec<BodyId> = self.regen.bodies.bodies().iter().map(|b| b.id).collect();
        if let Some(snap) = &self.latest_snapshot {
            for b in &snap.bodies {
                if !prior.contains(&b.body) {
                    prior.push(b.body);
                }
            }
        }
        if prior.is_empty() {
            return None;
        }
        let (plan_rev, epoch) = self.fencing.get();
        Some(PreparedRegen {
            work: PreparedWork::Clear {
                target,
                document_id: self.session.document().id,
                engine: self.engine.clone(),
            },
            scratch: self.clone_regen_session(),
            fencing: self.fencing.clone(),
            publisher: self.publisher.clone(),
            checkpoints_in_use: self.checkpoint_users.clone(),
            instance: self.instance,
            expected: (plan_rev, epoch),
            lod: DISPLAY_LOD,
            prior,
            // Nothing executed ⇒ no record's `outputs` is refreshed. Every op in range is
            // suppressed, and `sync_record_outputs` skips suppressed records anyway (their
            // last-known outputs are what an un-suppress cascade needs).
            executed: BTreeSet::new(),
            // No plan was compiled: there is no job id, no expected base hash and no
            // steps. The regen lane renders `job=clear` for this path.
            job: None,
            base_hash_prefix: String::new(),
            step_count: 0,
            // Session reset returns no tessellation artifacts.
            mesh_sink: MeshSink::default(),
            // Stamped by the caller once the whole phase-1 compile is done; no worker
            // runs on this path, so the clock stays at zero.
            planner_ms: 0,
            clock: Arc::new(EngineClock::default()),
            target_step: target.saturating_sub(1),
            replay_scope: anchor_staleness::ReplayScope {
                floor: 0,
                to_end: target >= self.regen.timeline.cursor(),
            },
            edited_from: None,
            // A CLEAR publishes NO geometry and never halts, so it is never a
            // candidate for isolation and never IS one.
            isolation: None,
        })
    }

    /// `Some(steps_covered)` iff every applied op in `[0, plan.target_step]` is
    /// suppressed — i.e. the geometry the (empty) `plan` describes is no geometry at
    /// all. `steps_covered` is the number of leading timeline steps the clear spans
    /// (`0` when nothing is applied).
    ///
    /// Decided off the **compiled plan**, not the raw request, because only the plan
    /// knows the target the planner actually settled on after clamping to the applied
    /// prefix and to the SCHEMA §7.3 repair ceiling. Keying on the request's `start`
    /// instead (the earlier `start != 0 ⇒ None` rule) refused the clear for every
    /// suffix request — including the roll-to-row whose whole applied range is
    /// suppressed, which then kept its stale bodies on screen.
    ///
    /// The guard that keeps a benign empty plan a `NoOp` is the suppressed-ness of the
    /// range itself: a request past the applied end, and a checkpoint-accelerated plan
    /// whose restored base still holds geometry, both cover at least one UNSUPPRESSED
    /// applied op in `[0, target]` and so return `None` here.
    fn fully_suppressed_target(&self, plan: &RegenPlan) -> Option<usize> {
        let applied = self.regen.timeline.cursor();
        if applied == 0 {
            return Some(0); // nothing applied ⇒ nothing to show.
        }
        let target = plan.target_step.min(applied - 1);
        let records = self.regen.timeline.records();
        records
            .get(0..=target)?
            .iter()
            .all(|rec| rec.suppressed)
            .then_some(target + 1)
    }

    /// Phase 2.5 (**locked**), WP-D1: after a regen HALTED at some record `H`,
    /// compile one further from-0 pass that excludes `H` and everything whose
    /// independence of it is not provable — so a broken feature cannot delete or
    /// block bodies outside its dependency closure. `None` ⇒ finish `driven`
    /// normally.
    ///
    /// The caller drives the returned plan with the lock released, exactly like
    /// any other regen, and hands the result to [`finish_regen`](Self::finish_regen)
    /// **instead of** `driven`: the halted pass's own result is dropped, so exactly
    /// one snapshot, one `document-changed` and one regen-finished event go out.
    /// Its step states, diagnostics and repair items ride along in
    /// [`IsolationCarry`] and are merged back at commit.
    ///
    /// Refused, in order:
    ///
    /// * a pass that already carries a carry — **one pass, no recursion** (design
    ///   point 5): a second halt publishes `≤ m−1` the ordinary way;
    /// * anything but a `Published` halt — a crash / supersede / cancel commits
    ///   nothing at all, so there is no truncation to repair;
    /// * a moved fencing tuple or a foreign runtime instance — the covering regen
    ///   is already on the way and `finish_regen` will report `Superseded`
    ///   (design point 6: no second fencing mechanism);
    /// * a scope with nothing provably independent above the halt — the pass would
    ///   reproduce the halted result exactly, so it is not worth a full replay.
    ///   This is the COMMON case (a fillet that fails with a shell after it), and
    ///   it is what keeps the extra ~0.5 s off almost every failure.
    pub fn begin_isolation_regen(&mut self, driven: &DrivenRegen) -> Option<PreparedRegen> {
        if driven.isolation.is_some() {
            return None; // one pass, never a cascade.
        }
        let Outcome::Published(snap) = &driven.outcome else {
            return None;
        };
        if driven.instance != self.instance || self.fencing.get() != driven.expected {
            return None;
        }
        let halted_step = halted_step_of(snap)?;
        // Records from the SAME source the graph is built from. The regen mirror's
        // `outputs` are refreshed only when the timeline is re-synced, while
        // `session.graph()` is rebuilt on every commit that changed them — and
        // `isolation_scope` reads `outputs` (for taint) alongside the graph's
        // producer index, so mixing the two vintages would let the taint set and
        // the edges disagree about the very same record. Index-safe: the mirror is
        // a `records().to_vec()` clone with the same cursor, so a step index means
        // the same record in both.
        let scope = isolation_scope(
            self.session.document().timeline.records(),
            self.session.graph(),
            halted_step,
            driven.target_step,
        );
        if !scope.is_worth_running() {
            return None;
        }
        // From step 0 and with NO checkpoint, always (design point 2): the base is
        // then the empty prefix, so the extra exclusion cannot make
        // `expectedBaseHash` describe an op sequence the plan never executes, and
        // decision D5 keeps it base-valid.
        let plan = RegenPlanner::without_checkpoint_excluding(
            &self.regen.timeline,
            driven.target_step,
            &scope.excluded,
        );
        if plan.is_empty() {
            return None;
        }
        let planning_started = std::time::Instant::now();
        let claim =
            self.shown_steps()
                .claim(driven.edited_from, driven.target_step, &scope.excluded);
        let job = self.next_job_id();
        let (plan_rev, epoch) = self.fencing.get();
        let plan_req = plan
            .into_request(
                job,
                plan_rev,
                epoch,
                PolicyVersions::default(),
                PlanArtifacts {
                    tessellate: Some(TessellateSpec {
                        lod: DISPLAY_LOD,
                        include_edges: true,
                    }),
                },
            )
            // The same edit context the halted pass claimed: the geometry is still
            // post-edit however the base is rebuilt. An unaccepted input of an
            // excluded record is not one of the steps this pass runs. This is NOT
            // the F12 checkpoint fallback, so the §10 v5 clean-replay
            // reinforcement stays available to a pass without a claim.
            .with_edited_from(claim);
        self.last_regen_used_checkpoint = false;
        let excluded_steps = scope.excluded_steps.clone();
        tracing::info!(
            job = %job.0,
            halted = halted_step,
            excluded = ?excluded_steps,
            independent = ?scope.independent_steps,
            "begin_isolation_regen: replaying from 0 without the halted record's closure"
        );
        let carry = IsolationCarry {
            halted_step,
            halted_state: snap
                .step_states
                .iter()
                .find(|(step, _)| *step == halted_step)
                .map_or(StepState::Dirty, |(_, state)| state.clone()),
            stopped_reason: snap.stopped_reason,
            diagnostics: snap
                .diagnostics_by_step
                .iter()
                .filter(|(step, _)| excluded_steps.contains(step))
                .map(|(step, ds)| (*step, ds.clone()))
                .collect(),
            repair_items: driven
                .scratch
                .repair
                .items_for_step(halted_step)
                .into_iter()
                .cloned()
                .collect(),
            excluded_steps,
        };
        let step_count = plan_req.ops.len();
        let executed: BTreeSet<RecordId> = plan_req.ops.iter().map(|o| o.record_id).collect();
        let base_hash_prefix = hash_prefix(plan_req.expected_base_hash.as_str());
        let clock = Arc::new(EngineClock::default());
        Some(PreparedRegen {
            work: PreparedWork::Plan {
                plan_req: Box::new(plan_req),
                engine: Box::new(
                    AdoptingEngine::new(self.engine.clone(), HashSet::new())
                        .with_clock(clock.clone()),
                ),
            },
            scratch: self.clone_regen_session(),
            fencing: self.fencing.clone(),
            publisher: self.publisher.clone(),
            checkpoints_in_use: self.checkpoint_users.clone(),
            instance: self.instance,
            expected: (plan_rev, epoch),
            lod: DISPLAY_LOD,
            // What the user currently SEES — the halted pass committed nothing, so
            // this is still the pre-regen head and the `removed` delta stays honest.
            prior: driven.prior.clone(),
            executed,
            job: Some(job),
            base_hash_prefix,
            step_count,
            mesh_sink: MeshSink::default(),
            planner_ms: planning_started.elapsed().as_millis() as u64,
            clock,
            target_step: driven.target_step,
            // Always from step 0, whatever base the halted pass used.
            replay_scope: anchor_staleness::ReplayScope {
                floor: 0,
                ..driven.replay_scope
            },
            edited_from: driven.edited_from,
            isolation: Some(Box::new(carry)),
        })
    }

    /// Phase 3 (**locked**): commit a driven regen back into the live session.
    ///
    /// A `Published` snapshot commits **only if** the fencing tokens are unchanged
    /// since [`begin_regen`](Self::begin_regen) — i.e. no edit landed during the
    /// lock-free worker IO. If they advanced, the worker already accepted lock-free
    /// but the document moved on: the snapshot is stale, so it is **not** committed
    /// (the pending edit's regen reconverges) and the outcome is reported as
    /// `Superseded`. This upholds single-writer for the session mutation.
    ///
    /// A regen prepared on a DIFFERENT [`instance`](Self::instance) takes the same
    /// `Superseded` path: the fencing tuple is per-document, so it cannot rule out a
    /// job that outlived a runtime-slot swap (VF-B2).
    pub fn finish_regen(&mut self, driven: DrivenRegen) -> RegenReport {
        let same_instance = driven.instance == self.instance;
        let report = self.settle_regen(driven);
        if same_instance {
            self.owed_geometry.note_finish(
                report.source_revision,
                &report.outcome,
                report.worker_unavailable(),
            );
        }
        report
    }

    /// The body of [`finish_regen`](Self::finish_regen), before the owed-geometry
    /// bookkeeping (ONECAD-536) records how the job ended.
    fn settle_regen(&mut self, driven: DrivenRegen) -> RegenReport {
        let DrivenRegen {
            outcome,
            mut scratch,
            base_elements,
            prior,
            instance,
            expected,
            lod,
            executed,
            job,
            base_hash_prefix,
            step_count,
            mesh_sink,
            timings,
            isolation,
            edited_from,
            replay_scope,
            target_step,
            ..
        } = driven;
        // WP-D1: an isolation pass excluded the halted record, so the worker
        // returned no row for it — fold the halted pass's own verdict back in
        // BEFORE anything is committed or reported. Done here rather than at
        // publish time because `self.regen.timeline` (which the frontend's feature
        // statuses are read from) is exactly this `scratch`.
        let outcome = match (&isolation, &outcome) {
            (Some(carry), Outcome::Published(snap)) => {
                Outcome::Published(merge_isolation(carry, &mut scratch, snap))
            }
            _ => outcome,
        };
        self.stranded_regen = false;
        let job = JobLabel(job);
        // The revision this regen was PREPARED for (fenced at begin_regen). Threaded
        // into EVERY outcome — including Superseded/Failed — for commit correlation.
        let source_revision = expected.0 .0;
        let same_instance = instance == self.instance;
        // The worker accepted whatever published, also when this document moved on since.
        if let (true, Outcome::Published(snap)) = (same_instance, &outcome) {
            self.drop_checkpoints_of_earlier_imports(snap, scratch.timeline.records());
        }
        if !same_instance {
            tracing::warn!(
                job = %job,
                srcRev = source_revision,
                "regen from a different runtime instance discarded (the document slot was \
                 swapped while the job was in flight)"
            );
        }
        if let Outcome::Published(snap) = &outcome {
            if same_instance
                && self.fencing.get() == expected
                && self.persisted_generation < u64::MAX
            {
                let snapshot_id = snap.id.0;
                let existing_body_metadata: HashSet<BodyId> = self
                    .session
                    .document()
                    .bodies
                    .bodies()
                    .iter()
                    .map(|meta| meta.id)
                    .collect();
                self.carry_inflight_promotions(&mut scratch, &base_elements);
                let (changed, removed) = self.commit_snapshot(scratch, snap, lod, &prior);
                if replay_scope.to_end || target_step + 1 >= self.regen.timeline.cursor() {
                    self.owed_geometry.note_head_published();
                }
                self.settle_edit_claim(snap, edited_from);
                self.rearm_rebind_after_publish();
                self.settle_anchor_lineage(snap, replay_scope);
                // The worker already tessellated every one of these bodies while
                // preparing and shipped the MESH1 blobs in the plan terminal's tail.
                // Seed them now so the `document-changed` this commit is about to emit
                // resolves to cache HITS instead of one Tessellate round-trip per body.
                // INSIDE the commit guard on purpose: the same fencing check that gates
                // `commit_snapshot` gates the cache fill, so geometry the document did
                // not adopt can never be served for its generation.
                self.seed_mesh_cache(&mesh_sink);
                // Write the just-produced body provenance back onto the records so the
                // dependency graph gains its body edges (see `sync_record_outputs`).
                self.sync_record_outputs(&executed);
                // Component Library P3 WP-3.1: a reseated mate's `placement`
                // is derived data the same way `outputs` is — write it back
                // onto the document's own record right beside it.
                self.sync_mate_placements(&executed);
                // UX-2026-09-14 WP-1: and the re-seated frame of every face-hosted
                // sketch this plan reached — DERIVED document state, not a record
                // field, so no planner or prefix hash moves and nothing enters the
                // undo stack. Inside the same fencing guard as every writeback
                // above, so a `Superseded` prepare discards it.
                self.sync_sketch_placements(&executed, &snap.sketch_placement_by_step);
                // WP-I: and the mate's ORIENTATION evidence, adopted once per
                // record. It rides here, not on some later unlocked pass,
                // because `mate` is part of the canonical planner line: the
                // adoption MOVES this op's planner hash and every prefix hash
                // after it, and only inside this commit are those recomputed
                // together — exactly as the `matePlacement` writeback above.
                self.sync_mate_evidence(&executed);
                // WP-VE.1: likewise for an expression-driven `Scalar` — its
                // `value` IS the last evaluated number, and this regen just
                // evaluated it.
                self.sync_variable_values(&executed);
                self.settle_accepted_inputs(snap);
                // Label freshly-imported bodies from their STEP product names BEFORE
                // the rows are adopted — `adopt_regen_bodies` is insert-only, so this
                // is the one moment the name can reach `document.bodies`.
                self.apply_import_body_names();
                // Give every just-published body a document metadata row, so the body
                // commands (rename / visibility) can address it at all.
                self.session.adopt_regen_bodies(&self.regen.bodies);
                self.inherit_v2_pattern_child_display_metadata(&existing_body_metadata);
                // Published geometry can update persisted derived fields. This fences
                // overlapping saves without dirtying a clean document on cold open.
                self.persisted_generation = self
                    .persisted_generation
                    .checked_add(1)
                    .expect("persisted generation exhausted");
                // Post-commit: the live repair state now reflects this regen. A lean
                // per-item set drives the `needs-repair` event (empty ⇒ repairs
                // cleared → banner drop).
                let needs_repair = self.needs_repair_items();
                // Finding 1: a from-0 regen can PUBLISH sibling bodies while leaving the
                // newly-committed op in Error (stale axis/region). Derive the per-record
                // failure + created/modified-body maps from the just-committed regen
                // mirror so the frontend correlates its own commit's recordId precisely.
                let failed_steps = failed_steps_of(&self.regen.timeline, &snap.diagnostics_by_step);
                let diagnostics = snap.diagnostics.clone();
                let affected_bodies = affected_bodies_of(&self.regen.timeline, &self.regen.bodies);
                let report = RegenReport {
                    runtime_session: instance.to_string(),
                    outcome,
                    revision: self.fencing.revision().0,
                    source_revision,
                    snapshot_id,
                    changed,
                    removed,
                    needs_repair,
                    failed_steps,
                    diagnostics,
                    affected_bodies,
                    timings,
                };
                log_regen_outcome(job, &base_hash_prefix, step_count, &report);
                return report;
            }
            // Window race: worker accepted lock-free but the document advanced.
            self.stranded_regen = same_instance && self.superseded_without_successor(expected);
            tracing::warn!(
                job = %job,
                rev = self.fencing.revision().0,
                srcRev = source_revision,
                snapshot = snap.id.0,
                "regen: SUPERSEDED (window race — accepted lock-free, document advanced)"
            );
            let report = RegenReport {
                runtime_session: instance.to_string(),
                outcome: Outcome::Superseded,
                revision: self.fencing.revision().0,
                source_revision,
                snapshot_id: 0,
                changed: Vec::new(),
                removed: Vec::new(),
                needs_repair: Vec::new(),
                failed_steps: Vec::new(),
                diagnostics: Vec::new(),
                affected_bodies: BTreeMap::new(),
                timings,
            };
            log_regen_outcome(job, &base_hash_prefix, step_count, &report);
            return report;
        }
        // Finding 5: an `EngineFailed` outcome whose fencing tokens MOVED since
        // `begin_regen` is really a supersede — a later covering regen is already on the
        // way — so reporting `failed` here would send a spurious failure to a commit that
        // is about to be resolved by that covering regen. Downgrade it to `Superseded`
        // (a hard failure with UNCHANGED fencing is still reported as `failed`). Cancelled
        // and NoOp keep their own terminal. A failure that belongs to ANOTHER runtime
        // instance is likewise not this document's to report (VF-B2).
        if matches!(outcome, Outcome::Superseded) {
            // The executor's own revision gate refused before accepting.
            self.stranded_regen = same_instance && self.superseded_without_successor(expected);
        }
        let outcome = if matches!(outcome, Outcome::EngineFailed(_))
            && (!same_instance || self.fencing.get() != expected)
        {
            // The failure itself is the only place this error is ever visible:
            // the report about to be built reports `superseded` and DROPS it.
            if let Outcome::EngineFailed(original_error) = &outcome {
                tracing::warn!(
                    job = %job,
                    rev = self.fencing.revision().0,
                    srcRev = source_revision,
                    original_error = %original_error,
                    "regen: FAILED downgraded to superseded (fencing moved)"
                );
            }
            self.stranded_regen = same_instance && self.superseded_without_successor(expected);
            Outcome::Superseded
        } else {
            outcome
        };
        let diagnostics = match &outcome {
            Outcome::EngineFailed(EngineError::OpFailed { diagnostics, .. }) => diagnostics.clone(),
            _ => Vec::new(),
        };
        let report = RegenReport {
            runtime_session: instance.to_string(),
            outcome,
            revision: self.fencing.revision().0,
            source_revision,
            snapshot_id: 0,
            changed: Vec::new(),
            removed: Vec::new(),
            needs_repair: Vec::new(),
            failed_steps: Vec::new(),
            diagnostics,
            affected_bodies: BTreeMap::new(),
            timings,
        };
        log_regen_outcome(job, &base_hash_prefix, step_count, &report);
        report
    }

    /// The current document repair items (SCHEMA §9 state), for a test/repair-panel
    /// projection. Order-stable (sorted by `(step, refId)` in [`RepairState`]).
    ///
    /// [`RepairState`]: onecad_core::document::repair::RepairState
    /// `Some(recordId)` iff a new placement gesture on `body` may **fold into** an
    /// existing `TransformBody` record instead of appending a new one (SCHEMA §7.3
    /// cumulative-placement rule). Core-owned lineage query — see
    /// [`can_fold_transform`](onecad_core::document::transform::can_fold_transform)
    /// for the exact rule; the frontend has no lineage of its own.
    #[must_use]
    pub fn can_fold_transform(&self, body: BodyId) -> Option<RecordId> {
        onecad_core::document::transform::can_fold_transform(self.session.document(), body)
    }

    /// A feature's upstream/downstream transitive closures (H10 dependency view) —
    /// the same class of read-only lineage query as [`can_fold_transform`]: the
    /// frontend sees a flat history list, never edges between records. `None` when
    /// `record` is not a known timeline node. A SUPPRESSED record is still listed —
    /// suppression is a node flag on the graph, not removal from it.
    #[must_use]
    pub fn feature_dependencies(&self, record: RecordId) -> Option<FeatureDependenciesDto> {
        let graph = self.session.graph();
        if !graph.contains(record) {
            return None;
        }
        Some(FeatureDependenciesDto {
            upstream: graph
                .upstream(record)
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
            downstream: graph
                .downstream(record)
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
        })
    }

    #[must_use]
    pub fn repair_items(&self) -> &[RepairItem] {
        self.regen.repair.items()
    }

    /// A body's reconciled document metadata — the exact row
    /// [`merged_bodies`](Self::merged_bodies) would save, so `geom_stamp` /
    /// `split_of` read here are what a reopen restores.
    #[must_use]
    pub fn body_meta(&self, body: BodyId) -> Option<onecad_core::document::body::BodyMeta> {
        self.merged_bodies().get(body).cloned()
    }

    /// Lean per-item NeedsRepair summaries for the `needs-repair` event, resolving
    /// each item's timeline step to its op record id (`opId`) and the body that step
    /// OPERATES ON (`bodyId`).
    ///
    /// The body is the record's first derived input body. For every op whose inputs
    /// can go into NeedsRepair — Fillet/Chamfer (body recovered from the edge refs),
    /// Shell (`targetBodyId`), Hole (`targetBodyId`), Extrude ToFace (the boolean
    /// target when it has one) — that IS the operated body, because `derive_inputs`
    /// pushes it first. An op with NO input bodies (a NewBody extrude whose ToFace
    /// target broke) falls back to what the step PRODUCED, which is the body a
    /// candidate `TopoKey` for it would be promoted against.
    fn needs_repair_items(&self) -> Vec<NeedsRepairItemDto> {
        let records = self.regen.timeline.records();
        let mut out: Vec<_> = self
            .regen
            .repair
            .items()
            .iter()
            .map(|item| {
                let record = records.get(item.step_index);
                let op_id = record.map(|r| r.record_id.to_string()).unwrap_or_default();
                let body_id = record.and_then(|r| {
                    r.op.derive_inputs()
                        .bodies
                        .first()
                        .copied()
                        .or_else(|| r.outputs.first().copied())
                        .map(|b| b.to_string())
                });
                needs_repair_item_dto(op_id, body_id, item)
            })
            .collect();
        out.extend(
            self.feature_pattern_errors
                .values()
                .filter(|error| {
                    matches!(
                error.disposition,
                onecad_core::regen::feature_pattern::FeaturePatternFailureDisposition::NeedsRepair
            )
                })
                .map(|error| NeedsRepairItemDto {
                    op_id: error.record_id.to_string(),
                    ref_id: error
                        .source_record_id
                        .map(|id| format!("{}.source.{id}", error.record_id))
                        .unwrap_or_else(|| format!("{}.source", error.record_id)),
                    reason: "missing-source".into(),
                    scoring_version: None,
                    candidate_count: 0,
                    body_id: None,
                    seed_edge_id: None,
                    resolved_axis: None,
                    frozen_axis: None,
                    resolved_sidedness: None,
                    instance: None,
                    source_record_id: None,
                    input_index: None,
                }),
        );
        out
    }

    /// Moves the driven scratch state into the live session and records the
    /// changed/removed bodies for the `document-changed` event.
    fn commit_snapshot(
        &mut self,
        scratch: RegenSession,
        snap: &Arc<ModelSnapshot>,
        lod: Lod,
        prior: &[BodyId],
    ) -> (Vec<(BodyId, MeshKey)>, Vec<BodyId>) {
        let _ = lod;
        // VF-B6 split-ordinal tripwire — decided BEFORE the mirror is overwritten,
        // because `self.regen.bodies` IS the previous regen's stamp set and the only
        // source that both survives save/reopen (it is seeded from the persisted
        // registry at open) and is refreshed by every commit. `document.bodies` is
        // adopted insert-only, so it cannot be trusted to hold the PREVIOUS regen's
        // stamps for a body it already knew about.
        let tripwire = ordinal_tripwire::evaluate(
            &self.regen.bodies,
            &scratch.bodies,
            self.session.document(),
        );
        let prev_snapshot = self.latest_snapshot.as_ref().map(|s| s.id);
        let mut scratch = scratch;
        self.guard_staged_leaks(&mut scratch);
        self.regen = scratch;
        // Root geometry can grow independently of embedded definitions; retire
        // their caches before publishing to preserve the aggregate scene budget.
        self.component_cache.clear();
        self.latest_snapshot = Some(snap.clone());
        // First publish retires the container's last-saved geometry: real geometry
        // now exists, and these blobs describe a document state the timeline may
        // already have moved past.
        if !self.cached_meshes.is_empty() {
            tracing::debug!(
                entries = self.cached_meshes.len(),
                "regen: first publish — dropping the container's last-saved mesh cache"
            );
            self.cached_meshes.clear();
        }
        // VF-M4: the promotion cache is snapshot-keyed, so a commit retires every
        // generation but {this one, the one before it} — the window the
        // descriptor-pinned reuse rung reads. Ordered AFTER the tripwire evaluate
        // above, which must see the pre-swap mirror.
        // The caller has already fenced (tokens unchanged since begin_regen), so the
        // live epoch IS the one this geometry was computed under.
        let epoch = self.fencing.get().1;
        self.retire_promotions_of_other_epochs(epoch);
        self.prune_promoted(snap.id, prev_snapshot);
        self.head_epoch = epoch;
        // NOT `self.dirty = true` here. A genuine edit already dirties via
        // `after_mutation` at apply()/undo()/redo() time, before any regen
        // starts — setting it again here is redundant for that case. But
        // this path ALSO runs for edit-free regens (open_document's from-0
        // replay, a worker-restart replay), and unconditionally dirtying
        // there wrongly flags a freshly-opened, unmodified document as
        // unsaved.
        self.apply_ordinal_tripwire(tripwire);
        let changed: Vec<(BodyId, MeshKey)> =
            snap.bodies.iter().map(|b| (b.body, b.mesh_key)).collect();
        let current: HashSet<BodyId> = snap.bodies.iter().map(|b| b.body).collect();
        let removed: Vec<BodyId> = prior
            .iter()
            .copied()
            .filter(|b| !current.contains(b))
            .collect();
        (changed, removed)
    }

    /// Clears the outstanding edit claim once accepted geometry covers it: a
    /// publish that carried the claim and whose last valid step reached the
    /// edited one. An input it halted at stays unaccepted
    /// ([`accepted_inputs`]) and so refused, and a reference
    /// re-picked afterwards is authored against this post-edit head.
    /// A preview or an empty publish resolved nothing under the veto, so the
    /// edit stays owed.
    fn settle_edit_claim(&mut self, snap: &ModelSnapshot, edited_from: Option<usize>) {
        let Some(edit) = self.unaccepted_edit else {
            return;
        };
        if edited_from.is_some_and(|claimed| claimed <= edit.floor)
            && snap.step_index.is_some_and(|last| last >= edit.floor)
        {
            self.unaccepted_edit = None;
        }
    }

    /// Every publish replaces the worker's element partition, so a rebind that
    /// completed against an earlier head proves nothing about this one.
    ///
    /// Re-armed after EVERY publish, edit publishes included (ONECAD-537): an
    /// entry whose anchor predates a change of its body (ONECAD-542) is `anchor_stale`
    /// and resolves only under the §7.5 `editContext`, so no stored anchor can
    /// decide a §10 descriptor tie after an edit. The transport-failure budget
    /// still bounds the retries; a ladder answer stays terminal for its head.
    fn rearm_rebind_after_publish(&mut self) {
        if self.rebind_transport_failures < MAX_REBIND_TRANSPORT_FAILURES {
            self.rebind_attempted = false;
        }
    }

    /// Keeps persistent ids promoted while this regen was out.
    ///
    /// The scratch was cloned at `begin_regen`; a promotion that landed afterwards
    /// exists only in the live index and would vanish when the scratch replaces
    /// it. Only durable evidence is carried: the worker binding belonged to the
    /// replaced head, so the id stays unbound until the ladder re-binds it. An id
    /// the scratch was seeded with is never restored here: its absence means the
    /// regen itself retired it.
    fn carry_inflight_promotions(
        &self,
        scratch: &mut RegenSession,
        base_elements: &BTreeSet<ElementId>,
    ) {
        for (id, live) in self.regen.elements.iter() {
            if !live.is_durable() {
                continue;
            }
            match scratch.elements.get(id) {
                None if !base_elements.contains(id) => {
                    scratch.elements.insert(id.clone(), live.clone());
                }
                // Evidence filled onto a row the job did see (H5 fill-iff-None).
                Some(seen)
                    if !seen.is_durable() && seen.body == live.body && seen.kind == live.kind =>
                {
                    scratch.elements.insert(id.clone(), live.clone());
                }
                _ => {}
            }
        }
    }

    /// Plants / retires the VF-B6 ordinal-permutation gates a just-committed regen
    /// decided on (see `ordinal_tripwire`).
    ///
    /// **The seeds carry NO command inverse.** `commit_snapshot` is not an
    /// `EditCommand`, so the VF-M8 single-snapshot rule (every edit-lane repair
    /// mutation rides one `RestoreRepair` at the head of the command's inverse) does
    /// not apply and `DocumentSession::fold_repair_inverse` is not reachable from
    /// here. These gates are instead **self-healing state derived from geometry
    /// stamps**: each one records the ordinal→rank-key anchor it was raised against,
    /// so undoing the offending edit re-runs regen, the ordering matches the anchor
    /// again, and this very function clears the gate. An undo restores the geometry;
    /// the gate follows it. Nothing else may plant an `OrdinalPermutation` item.
    ///
    /// Both copies of the repair state are written: `document.repair` is
    /// authoritative (it is what a save persists and what `after_mutation` re-syncs
    /// from), and `regen.repair` is what `begin_regen` reads for its execution
    /// ceiling — so a gate planted here bites on the very next regen.
    ///
    /// **One-regen lag on the lift, by construction.** The ceiling is sampled in
    /// `begin_regen`, i.e. BEFORE the commit that clears a gate, so the regen that
    /// self-heals still stopped below the formerly-gated step; the next regen runs
    /// it. Until then the published snapshot's `repair_summary` (built by the
    /// executor from the scratch state, also before this point) still counts the
    /// gate, while `repair_items()` is already empty. Benign and self-correcting —
    /// but it is why the lift takes two regens, not one.
    fn apply_ordinal_tripwire(&mut self, tripwire: ordinal_tripwire::Tripwire) {
        if tripwire.is_empty() {
            return;
        }
        for op in &tripwire.healed {
            if self.session.clear_ordinal_gates(*op) {
                tracing::info!(op = %op, "regen: ordinal tripwire CLEARED (order matches the anchor)");
            }
        }
        if !tripwire.items.is_empty() {
            tracing::warn!(
                items = tripwire.items.len(),
                "regen: ordinal tripwire TRIPPED — an N-body op's children changed geometric \
                 rank; downstream refs seeded NeedsRepair rather than silently re-bound"
            );
            self.session.seed_regen_repair_gates(tripwire.items.clone());
        }
        ordinal_tripwire::apply(&mut self.regen.repair, &tripwire);
    }

    /// Writes the bodies each op produced/modified in the just-committed regen back
    /// onto its record's derived `outputs`, so the session's [`DependencyGraph`] gains
    /// its body-producer edges.
    ///
    /// Without this the graph only ever has sketch edges: `outputs` is minted nowhere
    /// else (records arrive from the frontend with it empty), so
    /// `SetOperationSuppression { cascade: true }` on an extrude could never reach the
    /// fillet standing on its body — the downstream closure was empty and the fillet
    /// would regen against a body that no longer exists. Derived data, so it takes no
    /// undo entry and does not bump the fencing revision.
    ///
    /// **Non-destructive outside `executed`** (TRUST F1). The write is scoped to the
    /// records this regen actually ran: a checkpoint-accelerated regen restores its base
    /// from the immutable artifacts, and that reconstructed registry carries an EMPTY
    /// lifecycle log — so [`produced_bodies_of`], which folds only that log, knows nothing
    /// about the pre-checkpoint prefix. Feeding it as the whole truth erased every earlier
    /// record's `outputs`, which killed the suppression cascade for the whole prefix, and
    /// the wipe persisted because `outputs` is serialized with the record. Suppressed
    /// records are skipped (see the session method's contract).
    ///
    /// [`DependencyGraph`]: onecad_core::history::DependencyGraph
    fn sync_record_outputs(&mut self, executed: &BTreeSet<RecordId>) {
        let produced = produced_bodies_of(&self.regen.timeline, &self.regen.bodies);
        self.session.sync_record_outputs(&produced, executed);
    }

    /// Component Library P3 WP-3.1 (spec §5.5): writes a reseated mate's
    /// `placement` from `self.regen.timeline` (already updated by the
    /// executor, see `RegenExecutor::run`) onto the document's own record —
    /// the same derived-writeback treatment `sync_record_outputs` gives
    /// `outputs`, right beside it.
    fn sync_mate_placements(&mut self, executed: &BTreeSet<RecordId>) {
        self.session
            .sync_mate_placements(&self.regen.timeline, executed);
    }

    /// UX-2026-09-14 WP-1 (SCHEMA §7.2 `sketchPlacement`): adopts the worker's
    /// re-seated frames onto `Document.sketches[..].resolved_plane` — the same
    /// derived, no-undo treatment [`sync_mate_placements`](Self::sync_mate_placements)
    /// gives `placement`, except that the SKETCH's authoritative `plane` is left
    /// alone (it is the authored frame; see `DocumentSession::sync_sketch_placements`
    /// for why the record must not move).
    fn sync_sketch_placements(
        &mut self,
        executed: &BTreeSet<RecordId>,
        placements: &BTreeMap<usize, onecad_core::regen::SketchPlacement>,
    ) {
        self.session
            .sync_sketch_placements(&self.regen.timeline, executed, placements);
    }

    /// Kernel-hardening WP-I (SCHEMA §7.2 `mateResolved`): adopts the mate
    /// orientation evidence from `self.regen.timeline` onto the document's own
    /// record — the same derived-writeback treatment
    /// [`sync_mate_placements`](Self::sync_mate_placements) gives `placement`,
    /// right beside it — and notes each adoption for the `MATE_AXIS_ADOPTED`
    /// info diagnostic.
    ///
    /// Runs at most once per record: both timelines refuse a mate that already
    /// carries a `target_axis`.
    fn sync_mate_evidence(&mut self, executed: &BTreeSet<RecordId>) {
        // ONE-SHOT: the notice belongs to the projection of the regen that
        // ADOPTED, and to no later one. Cleared here rather than at some other
        // point in the commit so it can never drift from the write below —
        // and only on a COMMITTED regen, so a superseded prepare leaves the
        // adopting regen's notice standing.
        self.mate_axis_adopted.clear();
        let adopted = self
            .session
            .sync_mate_evidence(&self.regen.timeline, executed);
        self.note_adopted_mates(&adopted);
        for record in adopted {
            let label = self
                .session
                .document()
                .timeline
                .record_by_id(record)
                .map_or_else(|| record.to_string(), |rec| rec.name.clone());
            self.mate_axis_adopted.insert(
                record,
                format!(
                    "`{label}` mate: the target's axis and sidedness were recorded \
                     from this regen as the reference (first build that freezes \
                     them); a reversal AFTER this point is reported instead of \
                     silently followed"
                ),
            );
        }
    }

    /// WP-VE.1: writes each executed record's RESOLVED expression-driven scalar
    /// values from the regen mirror onto the document's own record — the same
    /// derived, no-undo writeback as [`sync_mate_placements`](Self::sync_mate_placements),
    /// so a document saved after a regen carries the variable table's current
    /// numbers rather than whatever the record was last hand-edited with.
    fn sync_variable_values(&mut self, executed: &BTreeSet<RecordId>) {
        self.session
            .sync_variable_values(&self.regen.timeline, executed);
    }

    fn inherit_v2_pattern_child_display_metadata(&mut self, existing: &HashSet<BodyId>) {
        let inherit: Vec<(BodyId, Vec<BodyId>)> = self
            .session
            .document()
            .timeline
            .records()
            .iter()
            .filter_map(|record| match &record.op {
                Operation::Known(KnownOperation::LinearPattern(params))
                    if params.result_policy_version == Some(2) && !params.fuse_result =>
                {
                    params
                        .source_body
                        .map(|source| (source, record.outputs.clone()))
                }
                Operation::Known(KnownOperation::CircularPattern(params))
                    if params.result_policy_version == Some(2) && !params.fuse_result =>
                {
                    params
                        .source_body
                        .map(|source| (source, record.outputs.clone()))
                }
                _ => None,
            })
            .collect();
        for (source, children) in inherit {
            for child in children {
                if child != source && !existing.contains(&child) {
                    self.session.inherit_body_display_metadata(source, child);
                }
            }
        }
    }

    /// The body registry the document should be *seen* and *saved* with:
    /// [`merge_body_metadata`] of the regen mirror and the authoritative document. The
    /// single reconciliation point — `save`, `write_autosave` and `projection` all read
    /// bodies through it, so what the tree shows is exactly what a reopen restores.
    fn merged_bodies(&self) -> BodyRegistry {
        merge_body_metadata(&self.regen.bodies, &self.session.document().bodies)
    }

    /// The body registry a **save** writes: [`merged_bodies`](Self::merged_bodies) plus
    /// the document-only rows (TRUST F4). Diverges from the projection deliberately —
    /// see [`merge_body_metadata_for_save`].
    fn saved_bodies(&self) -> BodyRegistry {
        merge_body_metadata_for_save(&self.regen.bodies, &self.session.document().bodies)
    }

    fn document_for_persistence(&self) -> Document {
        let mut document = self.session.document().clone();
        document.bodies = self.saved_bodies();
        document.elements = self.elements_for_persistence();
        document.repair = self.regen.repair.clone();
        self.stamp_refused_inputs(&mut document);
        document
    }

    /// Deep-clones the regen session so the executor drives on a copy (lock-free).
    fn clone_regen_session(&self) -> RegenSession {
        RegenSession {
            bodies: self.regen.bodies.clone(),
            timeline: self.regen.timeline.clone(),
            repair: self.regen.repair.clone(),
            elements: self.regen.elements.clone(),
        }
    }

    fn next_job_id(&mut self) -> JobId {
        self.job_seq += 1;
        JobId(Uuid::from_u128(u128::from(self.job_seq)))
    }

    // ── Mesh pull ────────────────────────────────────────────────────────────

    /// Fetches a body's MESH1 blob (pull model), caching it. `generation` pins the
    /// snapshot; `None` ⇒ the latest snapshot's generation. `None` on miss (no
    /// document geometry, a stale generation, or a provider failure).
    ///
    /// Bytes are returned behind an `Arc` so the command hands the webview a
    /// the host's zero-copy binary response.
    ///
    /// ## The pre-publish window
    ///
    /// Before the first snapshot this serves [`cached_meshes`](Self::cached_meshes)
    /// — the geometry the last explicit save embedded in the container — so a
    /// reopened document paints instantly rather than after the from-0 regen. Two
    /// bounds keep that honest:
    ///
    /// * **Only until the first publish.** The moment a snapshot exists the cache is
    ///   gone (`commit_snapshot` clears it) and this never consults it again.
    /// * **Only for an unpinned generation.** `None`/`0` means "whatever is current";
    ///   the snapshot publisher mints generations from **1**, so no caller can ever
    ///   have asked for these bytes by generation. A request that names a specific
    ///   generation is asking for a snapshot that does not exist here, and gets a
    ///   miss rather than bytes from a different one.
    pub async fn get_mesh(
        &mut self,
        body: BodyId,
        lod: Lod,
        generation: Option<u64>,
    ) -> Option<Arc<Vec<u8>>> {
        match self.prepare_mesh_fetch(body, lod, generation).drive().await {
            Ok(ready) => ready,
            Err(driven) => self.adopt_mesh_fetch(driven),
        }
    }

    pub fn prepare_mesh_fetch(
        &mut self,
        body: BodyId,
        lod: Lod,
        generation: Option<u64>,
    ) -> PreparedMeshFetch {
        let Some(snapshot) = self.latest_snapshot.as_ref() else {
            return PreparedMeshFetch::Ready(
                matches!(generation, None | Some(0))
                    .then(|| self.cached_meshes.get(&(body, lod)).cloned())
                    .flatten(),
            );
        };
        let generation = generation.unwrap_or(snapshot.generation);
        let key = MeshKey {
            body,
            lod,
            generation,
        };
        if let Some(bytes) = self.mesh_cache.get(&key) {
            return PreparedMeshFetch::Ready(Some(bytes));
        }
        if generation != snapshot.generation {
            return PreparedMeshFetch::Ready(None);
        }
        PreparedMeshFetch::Fetch {
            provider: self.meshes.clone(),
            key,
            snapshot: snapshot.id,
            instance: self.instance,
            worker_epoch: self.head_epoch,
        }
    }

    pub fn adopt_mesh_fetch(&mut self, driven: DrivenMeshFetch) -> Option<Arc<Vec<u8>>> {
        let current = self.latest_snapshot.as_ref()?;
        if self.instance != driven.instance
            || self.head_epoch != driven.worker_epoch
            || self.fencing.get().1 != driven.worker_epoch
            || current.id != driven.snapshot
            || current.generation != driven.key.generation
        {
            return None;
        }
        let bytes = driven.bytes?;
        self.mesh_cache.put(driven.key, bytes.clone());
        Some(bytes)
    }

    /// Drains a just-committed regen's inline MESH1 artifacts into the cache, so the
    /// [`get_mesh`](Self::get_mesh) calls the `document-changed` event triggers hit
    /// instead of re-tessellating geometry the worker already produced.
    ///
    /// Callable **only** from the committing branch of
    /// [`finish_regen`](Self::finish_regen): the keys carry the published
    /// generation, which is meaningful only once that publish is the live snapshot.
    fn seed_mesh_cache(&mut self, sink: &MeshSink) {
        let seeded = {
            let mut guard = sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        if seeded.is_empty() {
            return;
        }
        let bytes: usize = seeded.iter().map(|(_, b)| b.len()).sum();
        for (key, blob) in seeded {
            self.mesh_cache.put(key, blob);
        }
        tracing::debug!(
            meshes = self.mesh_cache.len(),
            bytes,
            "regen: seeded the mesh cache from the plan's inline tessellate artifacts"
        );
    }

    // ── Save ─────────────────────────────────────────────────────────────────

    /// Atomically saves the document (+ merged regen geometry outputs) to `path`,
    /// on the **explicit-save** cache policy ([`SaveCaches::explicit`]).
    /// Timestamps come from the caller (the pure core never reads the wall clock).
    ///
    /// Checkpoints are **not** written: they are in-session acceleration only (SCHEMA
    /// §7.7 V2 policy). Worker restore is in-session-map-only, so a container-loaded
    /// checkpoint could never actually be restored — it only cost container growth and
    /// a replay detour. Meshes and the preview thumbnail ARE written: unlike a
    /// checkpoint they need no worker session to be useful, they are read straight
    /// into the viewport at open, and they are the only thing that lets a reopened
    /// document paint before its from-0 regen finishes.
    ///
    /// # Errors
    /// [`IoError`] on a serialization or filesystem failure. Before rename, the
    /// target is untouched; a later directory-sync failure leaves durability unconfirmed.
    pub fn save(&mut self, path: &Path, meta: SaveMeta) -> Result<(), IoError> {
        let payload = self.build_save_payload(meta, SaveCaches::explicit());
        let generation = self.persisted_generation();
        Self::write_payload(path, &payload)?;
        self.mark_saved(path, generation);
        Ok(())
    }

    /// Snapshots everything a container write needs, **detached from `&self`** —
    /// the only half of a save that must run under the runtime lock (VF-B7 / F1a).
    ///
    /// Serialization and deflate (an import blob is up to 256 MiB) then happen off
    /// the single-writer lock on a blocking thread via
    /// [`write_payload`](Self::write_payload), so a save/autosave never blocks an
    /// edit. The import carrier is cloned by refcount, not by `memcpy` (the blob
    /// bytes live behind an `Arc`).
    ///
    /// `&mut self` because a save that carries a viewport capture ADOPTS it as the
    /// document's live preview here — one step, under the lock, so the "carry
    /// forward when the next save has none" rule can never observe a half-applied
    /// state. Everything else is still a snapshot: the mesh side only `peek`s the
    /// LRU (no recency perturbation, no IO).
    #[must_use]
    pub fn build_save_payload(&mut self, meta: SaveMeta, caches: SaveCaches) -> SavePayload {
        let mut doc = self.document_for_persistence();
        // `none()` (the autosave lane) writes NO cache section at all; any other
        // lane writes the preview it has, fresh capture or carried forward.
        let persists = caches.persists_caches();
        if let Some(png) = caches.preview_png {
            self.preview_png = Some(Arc::new(png));
        }
        crate::library_archive::prune_metadata(&mut doc);
        let archives = crate::library_archive::snapshot_for_save(
            &doc,
            &self.library_archives,
            &self.known_library_archives,
        );
        let mut library_error = if self.library_archives_incomplete {
            Some("one or more carried component archives are unavailable".to_string())
        } else {
            None
        };
        let scratch_size = archives
            .values()
            .map(|archive| archive.len())
            .max()
            .unwrap_or(0)
            .checked_mul(2)
            .and_then(|size| size.checked_add(4096));
        let archive_scratch = match scratch_size {
            Some(_) if archives.is_empty() => None,
            Some(size) => match self
                .archive_budget
                .reserve(size, crate::resource_admission::ArchiveUse::Scratch)
            {
                Ok(retention) => Some(retention),
                Err(error) => {
                    library_error = Some(error);
                    None
                }
            },
            None => {
                library_error = Some("archive scratch size overflow".into());
                None
            }
        };
        SavePayload {
            #[cfg(test)]
            test_limits: self.test_save_limits,
            doc,
            caches: ContainerCaches {
                geometry: BTreeMap::new(),
                meshes: if caches.meshes {
                    self.saved_mesh_caches()
                } else {
                    Vec::new()
                },
                // Checkpoints are in-session only (SCHEMA §7.7 V2 policy).
                checkpoints: Vec::new(),
                preview_png: persists
                    .then(|| self.preview_png.as_ref().map(|p| p.as_ref().clone()))
                    .flatten(),
            },
            imports: self.imports.clone(),
            library_archives: archives,
            _archive_scratch: archive_scratch,
            library_error,
            meta,
        }
    }

    /// The mesh cache entries an explicit save embeds: every body of the head
    /// snapshot whose display-quality MESH1 blob is already resident.
    ///
    /// `peek` only — this runs under the single-writer lock, so it must not fetch,
    /// tessellate, or even perturb LRU recency. A body whose blob was already
    /// evicted is simply not persisted; it arrives with the open-regen like before.
    ///
    /// Body order is sorted by id (deterministic across processes), which also makes
    /// the [`MAX_SAVED_MESH_BYTES`] truncation deterministic: the same document
    /// always drops the same tail.
    fn saved_mesh_caches(&self) -> Vec<MeshCacheBlob> {
        let Some(snap) = self.latest_snapshot.as_ref() else {
            return Vec::new();
        };
        let mut bodies: Vec<BodyId> = snap.bodies.iter().map(|b| b.body).collect();
        bodies.sort_unstable();
        bodies.dedup();

        let mut out = Vec::new();
        let mut bytes = 0usize;
        let mut dropped = 0usize;
        for (i, body) in bodies.iter().enumerate() {
            let key = MeshKey {
                body: *body,
                lod: DISPLAY_LOD,
                generation: snap.generation,
            };
            let Some(blob) = self.mesh_cache.peek(&key) else {
                continue;
            };
            if bytes + blob.len() > MAX_SAVED_MESH_BYTES {
                dropped = bodies.len() - i;
                break;
            }
            bytes += blob.len();
            // `blob` is the LRU's own `Arc` — the carrier shares the allocation
            // rather than copying it (VF-B7; the writer's copy happens off-lock).
            out.push(MeshCacheBlob {
                body: *body,
                lod: lod_str(DISPLAY_LOD).to_string(),
                bytes: blob,
            });
        }
        if dropped > 0 {
            tracing::info!(
                persisted = out.len(),
                dropped,
                bytes,
                budget = MAX_SAVED_MESH_BYTES,
                "save: mesh cache budget reached — the remaining bodies will paint after the \
                 open-regen instead of immediately"
            );
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn set_test_save_limits(&mut self, limits: onecad_core::io::container::SaveLimits) {
        self.test_save_limits = Some(limits);
    }

    /// Writes a [`SavePayload`] to `path` atomically. Deliberately **takes no
    /// `self`**: this is the blocking, lock-free half of a save (see
    /// [`build_save_payload`](Self::build_save_payload)) and is meant to be handed
    /// to `tokio::task::spawn_blocking`.
    ///
    /// # Errors
    /// [`IoError`] on a serialization or filesystem failure. Before rename, the
    /// target is untouched; a later directory-sync failure leaves durability unconfirmed.
    pub fn write_payload(path: &Path, payload: &SavePayload) -> Result<(), IoError> {
        if let Some(error) = &payload.library_error {
            return Err(IoError::Corrupt(error.clone()));
        }
        crate::library_archive::require_complete(&payload.doc, &payload.library_archives)
            .map_err(IoError::Corrupt)?;
        #[cfg(test)]
        if let Some(limits) = payload.test_limits {
            return ContainerWriter::save_with_test_limits(
                path,
                &payload.doc,
                &payload.caches,
                &payload.imports,
                &payload.library_archives,
                &payload.meta,
                limits,
            );
        }
        ContainerWriter::save_with_imports_and_library(
            path,
            &payload.doc,
            &payload.caches,
            &payload.imports,
            &payload.library_archives,
            &payload.meta,
        )
    }

    #[cfg(test)]
    pub(crate) fn write_payload_with_test_hook(
        path: &Path,
        payload: &SavePayload,
        hook: &mut dyn FnMut(onecad_core::io::container::SaveTestStage) -> std::io::Result<()>,
    ) -> Result<(), IoError> {
        if let Some(error) = &payload.library_error {
            return Err(IoError::Corrupt(error.clone()));
        }
        crate::library_archive::require_complete(&payload.doc, &payload.library_archives)
            .map_err(IoError::Corrupt)?;
        ContainerWriter::save_with_test_hook(
            path,
            &payload.doc,
            &payload.caches,
            &payload.imports,
            &payload.library_archives,
            &payload.meta,
            hook,
        )
    }

    /// Adopts the result of a **successful** container write: `path` becomes the
    /// live save target, and the document goes clean **only if no edit landed since
    /// the captured persisted `generation`**.
    ///
    /// The conditional is load-bearing now that the write runs off the runtime lock:
    /// an edit applied while the bytes were being deflated is NOT in those bytes, so
    /// clearing `dirty` unconditionally would advertise unsaved work as saved. The
    /// path is adopted either way — the file at `path` is a real (if slightly older)
    /// container, and a subsequent Save must target it rather than re-prompting.
    pub fn mark_saved(&mut self, path: &Path, generation: u64) -> bool {
        self.path = Some(path.to_path_buf());
        self.title = title_for_path(path);
        if self.persisted_generation != generation {
            self.dirty = true;
            return false;
        }
        self.dirty = false;
        self.pending_display_generation = None;
        self.saved_history = Some(self.history_now());
        true
    }

    /// Writes an autosave copy of the document (+ merged regen outputs) to `path`
    /// **without** touching the live save path or the dirty flag — a crash-recovery
    /// snapshot, not a real save. Reuses the same atomic [`ContainerWriter`] the
    /// autosave layout ([`io::recovery`]) points at. Timestamps come from the caller
    /// (the pure core never reads the wall clock). No cache section is written at
    /// all: no checkpoints (in-session-only policy — see [`save`](Self::save)), and
    /// no meshes/preview ([`SaveCaches::none`] — a recovery container is read once,
    /// by a path that regens from 0 anyway).
    ///
    /// [`io::recovery`]: onecad_core::io::recovery
    ///
    /// # Errors
    /// [`IoError`] on a serialization or filesystem failure. Before rename, the
    /// target is untouched; a later directory-sync failure leaves durability unconfirmed.
    pub fn write_autosave(&mut self, path: &Path, meta: SaveMeta) -> Result<(), IoError> {
        Self::write_payload(path, &self.build_save_payload(meta, SaveCaches::none()))
    }

    /// The document's stable id (the autosave container + crash-marker key,
    /// SCHEMA §7 recovery layout).
    #[must_use]
    pub fn document_uuid(&self) -> DocumentId {
        self.session.document().id
    }

    /// Adopts a recovered document's real on-disk path and title, and marks it
    /// unsaved. Called after opening an autosave container during crash recovery: a
    /// subsequent Save then targets the ORIGINAL path (not the autosave copy), and
    /// the recovered edits stay dirty until the user saves. `original` `None` ⇒ a
    /// never-saved document (Save falls back to Save As).
    ///
    /// **The title has to be restored explicitly.** [`open`](Self::open) derives it
    /// from the file it read, and here that file is `<documentId>.onecad` — so a
    /// recovered document used to come up titled with a raw UUID, which reads as the
    /// wrong document entirely. The fallbacks run title → original path's stem →
    /// leave whatever `open` derived, so a marker written before the title field
    /// existed still gets the saved document's real name.
    pub fn mark_recovered(&mut self, original: Option<PathBuf>, title: Option<String>) {
        if let Some(title) = title.filter(|t| !t.is_empty()) {
            self.title = title;
        } else if let Some(path) = original.as_deref() {
            self.title = title_for_path(path);
        }
        self.path = original;
        self.dirty = true;
        self.saved_history = None;
    }

    /// Detaches this runtime from the file it was loaded from: no path, no
    /// borrowed title, dirty.
    ///
    /// "New from template" (Component Library WP-B3) loads a template container
    /// and then calls this, so the first Save prompts for a location instead of
    /// writing back over the template. A template is immutable BY BEING NOT
    /// TARGETED, not by a filesystem permission — the copy is the user's
    /// document and the template stays exactly as shipped.
    pub fn detach_from_file(&mut self, title: &str) {
        self.path = None;
        self.title = title.to_string();
        self.dirty = true;
    }

    // ── STEP import (SCHEMA §7.3 `ImportStep`) ───────────────────────────────

    /// Authors one `ImportStep` record from a [`PreparedImport`] the caller built
    /// off the worker probe ([`crate::imports::prepare_import`]), persisting its
    /// blobs into the document's carrier and materializing them for the worker.
    ///
    /// `at_cursor` mirrors [`EditCommand::AddOperation`]: `true` inserts at the
    /// rollback cursor (the in-editor "Import STEP…" lane, so the import lands where
    /// the user is looking), `false` appends at the end.
    ///
    /// The blobs are stored + materialized BEFORE the record is applied, so the
    /// record is never visible to a regen that cannot resolve its source. On a
    /// materialization failure nothing is authored at all.
    ///
    /// # Errors
    /// [`ApiError::InvalidCommand`] when the session rejects the record, or
    /// [`ApiError::Io`] when the blob cannot be written to the workspace.
    pub fn add_import_record(
        &mut self,
        prepared: &PreparedImport,
        at_cursor: bool,
    ) -> Result<CommandOutcome, ApiError> {
        self.require_generation_capacity()?;
        for (sha, blob) in &prepared.blobs {
            if blob.bytes.len() as u64 > MAX_IMPORT_BLOB_BYTES {
                return Err(ApiError::Io(format!(
                    "import blob {sha} is {} bytes, over the {MAX_IMPORT_BLOB_BYTES}-byte limit",
                    blob.bytes.len()
                )));
            }
            self.import_workspace
                .materialize(sha, blob.codec, &blob.bytes)
                .map_err(|e| {
                    ApiError::Io(format!(
                        "cannot stage import source {sha} for the geometry worker: {e}"
                    ))
                })?;
        }
        let record = OperationRecord::new(
            RecordId(Uuid::new_v4()),
            0,
            import_record_name(&prepared.params.source_name),
            Operation::Known(KnownOperation::ImportStep(prepared.params.clone())),
        );
        let record_id = record.record_id;
        tracing::info!(
            record = %record_id,
            source = %prepared.params.source_name,
            solids = prepared.solid_count,
            at_cursor,
            "importStep: authoring record"
        );
        let outcome = self.apply(EditCommand::AddOperation { record, at_cursor })?;
        for (sha, blob) in &prepared.blobs {
            self.imports.insert(sha.clone(), blob.clone());
        }
        // Product names cannot be applied yet — the bodies are worker-minted and do
        // not exist until this record executes. Parked until adoption.
        if prepared.product_names.iter().any(|n| !n.is_empty()) {
            self.import_names
                .insert(record_id, prepared.product_names.clone());
        }
        if !prepared.diagnostics.is_empty() {
            self.import_diagnostics
                .insert(record_id, prepared.feature_diagnostics());
        }
        Ok(outcome)
    }

    /// Imports another `.onecad` project's timeline and sketches into this document.
    ///
    /// The source records are appended at the rollback cursor (same lane as
    /// "Import STEP…"). Source [`RecordId`]s are preserved so worker-minted body ids
    /// stay deterministic; if any collide with this document the import is refused.
    /// Source sketches are added with their original ids; collisions are also refused.
    /// Import blobs referenced by source `ImportStep` records are copied into this
    /// document's carrier and workspace.
    ///
    /// This is a static snapshot: editing the source file later does NOT update this
    /// document (live XREF is out of scope for V1).
    pub fn import_project(&mut self, path: &std::path::Path) -> Result<CommandOutcome, ApiError> {
        self.require_generation_capacity()?;
        use onecad_core::io::project_import::{
            find_import_collisions, read_project_for_import, ImportCollisions,
        };

        let imported = read_project_for_import(path).map_err(|e| ApiError::Io(e.to_string()))?;
        self.validate_project_import_namespace(&imported)?;

        if let Some(collision) = find_import_collisions(self.session.document(), &imported) {
            return Err(ApiError::InvalidCommand(match collision {
                ImportCollisions::RecordId(id) => {
                    format!("cannot import: source record id {id} already exists in this document")
                }
                ImportCollisions::SketchId(id) => {
                    format!("cannot import: source sketch id {id} already exists in this document")
                }
                ImportCollisions::ElementId(id) => {
                    format!("cannot import: source element id {id} already exists in this document")
                }
                ImportCollisions::BodyId(id) => {
                    format!("cannot import: source body id {id} already exists in this document")
                }
            }));
        }

        let project = onecad_core::edit::project_import::ProjectImportEdit {
            records: imported.records,
            sketches: imported.sketches,
            elements: imported.elements,
        };
        project.validate()?;
        if self.read_only
            || self.active_gesture.is_some()
            || self.native_gesture.is_some()
            || self.session.transaction_open()
        {
            return Err(ApiError::InvalidCommand(
                "project import requires an idle writable document".into(),
            ));
        }
        // Temporary ownership releases every staged hold if admission fails.
        let mut prepared_workspace = crate::imports::ImportWorkspace::new(self.document_uuid());
        for (sha, blob) in &imported.import_blobs {
            if blob.bytes.len() as u64 > MAX_IMPORT_BLOB_BYTES {
                return Err(ApiError::Io(format!(
                    "import blob {sha} is {} bytes, over the {MAX_IMPORT_BLOB_BYTES}-byte limit",
                    blob.bytes.len()
                )));
            }
            prepared_workspace
                .materialize(sha, blob.codec, &blob.bytes)
                .map_err(|e| {
                    ApiError::Io(format!(
                        "cannot stage import source {sha} for the geometry worker: {e}"
                    ))
                })?;
        }
        let combined = self.apply_authoritative(EditCommand::ImportProject {
            project: Box::new(project),
        })?;
        self.import_workspace.adopt(prepared_workspace);
        for (sha, blob) in imported.import_blobs {
            self.imports.insert(sha, blob);
        }

        tracing::info!(
            path = %path.display(),
            records = combined.dirty.as_ref().map_or(0, |d| d.to.saturating_sub(d.from) + 1),
            "importProject: imported"
        );
        Ok(combined)
    }

    /// Stages one Component Library geometry blob (spec §2.1 `embedded` /
    /// `document` source) into this document's carrier + worker workspace.
    ///
    /// The SAME section, cap, and materialization path a STEP import uses — a
    /// baked component solid is an import source in every respect that matters:
    /// irreplaceable input for exactly one record, unreconstructable by regen,
    /// and needed as a FILE by the worker. Reusing the section is also what makes
    /// [`referenced_import_shas`](onecad_core::io::imports::referenced_import_shas)
    /// pin it at save.
    ///
    /// Idempotent: staging bytes already carried re-materializes the path (cheap,
    /// and correct after a workspace sweep) and leaves the carrier alone.
    ///
    /// Must be called BEFORE the record that names the blob is authored — and
    /// before the placement PREVIEW, which lowers the same source through the
    /// same wire path.
    ///
    /// # Errors
    /// [`ApiError::Io`] when the bytes are over the cap or the workspace write
    /// fails; [`ApiError::InvalidCommand`] when the bytes do not hash to
    /// `sha256` (a mis-keyed blob must never enter the carrier — the section is
    /// content-addressed and every later read re-verifies it).
    pub fn stage_component_blob(
        &mut self,
        sha256: &str,
        codec: ImportSourceCodec,
        bytes: &[u8],
    ) -> Result<(), ApiError> {
        if bytes.len() as u64 > MAX_IMPORT_BLOB_BYTES {
            return Err(ApiError::Io(format!(
                "component geometry blob {sha256} exceeds the {MAX_IMPORT_BLOB_BYTES}-byte limit"
            )));
        }
        self.stage_component_blob_shared(
            sha256,
            codec,
            Arc::new(onecad_core::io::imports::OwnedSource::untracked(
                bytes.to_vec(),
            )),
        )
    }

    /// Stages an owned shared payload without duplicating its bytes.
    pub fn stage_component_blob_shared(
        &mut self,
        sha256: &str,
        codec: ImportSourceCodec,
        bytes: Arc<onecad_core::io::imports::OwnedSource>,
    ) -> Result<(), ApiError> {
        if bytes.len() as u64 > MAX_IMPORT_BLOB_BYTES {
            return Err(ApiError::Io(format!(
                "component geometry blob {sha256} is {} bytes, over the \
                 {MAX_IMPORT_BLOB_BYTES}-byte limit",
                bytes.len()
            )));
        }
        let actual = crate::imports::sha256_hex(&bytes);
        if actual != sha256 {
            return Err(ApiError::InvalidCommand(format!(
                "component geometry blob is keyed {sha256} but its bytes hash to {actual}"
            )));
        }
        self.import_workspace
            .materialize(sha256, codec, &bytes)
            .map_err(|e| {
                ApiError::Io(format!(
                    "cannot stage component geometry {sha256} for the geometry worker: {e}"
                ))
            })?;
        self.imports
            .entry(sha256.to_string())
            .or_insert_with(|| ImportBlob { codec, bytes });
        Ok(())
    }

    /// Roll back only imports added before a refused transaction, while locked.
    pub(crate) fn discard_uncommitted_component_blobs(&mut self, prior: &[String]) {
        let added: Vec<_> = self
            .imports
            .keys()
            .filter(|key| !prior.contains(key))
            .cloned()
            .collect();
        for sha in added {
            self.imports.remove(&sha);
            self.import_workspace.release(&sha);
        }
    }

    /// Re-materializes an already carried import blob for the worker from the
    /// bytes this document holds (no library needed). `Ok(false)` when the blob is
    /// not carried. Idempotent: the same call [`stage_component_blob`](Self::stage_component_blob)
    /// makes, so a workspace that lost its file (sweep, reopen) is repaired.
    ///
    /// # Errors
    /// As [`stage_component_blob`](Self::stage_component_blob).
    pub fn restage_carried_blob(&mut self, sha256: &str) -> Result<bool, ApiError> {
        let Some(blob) = self.imports.get(sha256).cloned() else {
            return Ok(false);
        };
        self.stage_component_blob_shared(sha256, blob.codec, blob.bytes.clone())?;
        Ok(true)
    }

    /// The import blobs currently carried (a save writes the referenced subset).
    /// Tests / diagnostics.
    #[must_use]
    pub fn import_blob_shas(&self) -> Vec<String> {
        self.imports.keys().cloned().collect()
    }

    /// The directory this document's import blobs are materialized into (tests).
    #[must_use]
    pub fn import_workspace_dir(&self) -> &Path {
        self.import_workspace.dir()
    }

    /// Loads every import blob from an opened container into the carrier and
    /// materializes it for the worker.
    ///
    /// A missing / corrupt / oversized blob is SKIPPED with a diagnostic, never an
    /// open failure: `io::imports` designs the blast radius to be exactly one
    /// timeline step, so the document opens, the tree renders, and only that one
    /// `ImportStep` fails (loudly) at its own step.
    pub(crate) fn stage_library_archive(
        &mut self,
        archive: &crate::library_archive::CapturedArchive,
    ) -> Result<(), ApiError> {
        let sha = &archive.reference.archive_sha256;
        if let Some(existing) = self.library_archives.get(sha) {
            if existing.as_slice() != archive.bytes.as_slice() {
                return Err(ApiError::InvalidCommand(
                    "component archive hash collision".into(),
                ));
            }
        } else if self
            .library_archive_bytes()
            .checked_add(archive.bytes.len())
            .is_none_or(|total| total > 32 * 1024 * 1024)
        {
            return Err(ApiError::InvalidCommand(
                "document component archives exceed the 32 MiB limit".into(),
            ));
        }
        self.known_library_archives.insert(sha.clone());
        self.verified_library_archives.insert((
            sha.clone(),
            archive.revision.clone(),
            archive.reference.component_id.clone(),
            archive.reference.component_version.clone(),
        ));
        self.library_archives
            .insert(sha.clone(), archive.bytes.clone());
        Ok(())
    }

    pub(crate) fn library_archive_checkpoint(
        &self,
    ) -> (Vec<String>, std::collections::BTreeSet<String>) {
        (
            self.library_archives.keys().cloned().collect(),
            self.known_library_archives.clone(),
        )
    }

    pub(crate) fn restore_library_archive_checkpoint(
        &mut self,
        checkpoint: &(Vec<String>, std::collections::BTreeSet<String>),
    ) {
        self.library_archives
            .retain(|sha, _| checkpoint.0.contains(sha));
        self.known_library_archives = checkpoint.1.clone();
    }

    pub(crate) fn library_archive_verified(
        &self,
        sha: &str,
        revision: &str,
        id: &str,
        version: &str,
    ) -> bool {
        self.verified_library_archives.contains(&(
            sha.to_string(),
            revision.to_string(),
            id.to_string(),
            version.to_string(),
        ))
    }

    pub(crate) fn captured_library_archive(
        &self,
        component_id: &str,
        component_version: &str,
        revision: &str,
    ) -> Result<Option<crate::library_archive::ArchiveHandle>, ApiError> {
        let refs = crate::library_archive::references(self.session.document())?;
        let Some(entry) = refs.get(revision) else {
            return Ok(None);
        };
        if entry.component_id != component_id || entry.component_version != component_version {
            return Err(ApiError::InvalidCommand(
                "component archive identity mismatch".into(),
            ));
        }
        let bytes = self
            .library_archives
            .get(&entry.archive_sha256)
            .cloned()
            .ok_or_else(|| {
                ApiError::InvalidCommand("component source archive unavailable".into())
            })?;
        Ok(Some((entry.clone(), bytes)))
    }

    /// Bytes held by archive closures, for host aggregate admission.
    pub fn library_archive_bytes(&self) -> usize {
        self.library_archives
            .values()
            .map(|bytes| bytes.len())
            .sum()
    }

    fn load_library_archives(&mut self, loaded: &LoadedContainer) -> Result<(), IoError> {
        let refs = match crate::library_archive::references(loaded.document()) {
            Ok(refs) => refs,
            Err(_) => {
                self.library_archives_incomplete = true;
                return Ok(());
            }
        };
        self.known_library_archives = refs
            .values()
            .map(|entry| entry.archive_sha256.clone())
            .collect();
        let mut remaining = 32 * 1024 * 1024u64;
        for info in loaded.library_archives() {
            if info.declared_size > remaining {
                if !self.known_library_archives.contains(&info.sha256) {
                    self.library_archives_incomplete = true;
                }
                continue;
            }
            let size = usize::try_from(info.declared_size)
                .map_err(|_| IoError::TooLarge("archive size overflow".into()))?;
            let retention = self
                .archive_budget
                .reserve(size, crate::resource_admission::ArchiveUse::Retained)
                .map_err(IoError::TooLarge)?;
            let mut bytes = onecad_core::io::library::ArchiveBytes::zeroed(size, retention);
            if loaded
                .read_library_archive_into(&info.sha256, bytes.buffer_mut())
                .is_err()
            {
                if !self.known_library_archives.contains(&info.sha256) {
                    self.library_archives_incomplete = true;
                }
                continue;
            }
            bytes.set_used(size)?;
            for (revision, reference) in refs
                .iter()
                .filter(|(_, reference)| reference.archive_sha256 == info.sha256)
            {
                let scratch_size = size
                    .checked_mul(2)
                    .and_then(|n| n.checked_add(4096))
                    .ok_or_else(|| IoError::TooLarge("archive decode size overflow".into()))?;
                let _scratch = self
                    .archive_budget
                    .reserve(scratch_size, crate::resource_admission::ArchiveUse::Scratch)
                    .map_err(IoError::TooLarge)?;
                let request = onecad_library::resolve::ResolveRequest {
                    component_id: &reference.component_id,
                    component_version: &reference.component_version,
                    component_revision: revision,
                };
                if onecad_library::archive::decode(
                    bytes.as_slice(),
                    &info.sha256,
                    &request,
                    32 * 1024 * 1024,
                )
                .is_ok()
                {
                    self.verified_library_archives.insert((
                        info.sha256.clone(),
                        revision.clone(),
                        reference.component_id.clone(),
                        reference.component_version.clone(),
                    ));
                }
            }
            remaining -= info.declared_size;
            self.library_archives
                .insert(info.sha256.clone(), Arc::new(bytes));
        }
        Ok(())
    }

    fn load_import_blobs(&mut self, loaded: &LoadedContainer) {
        for info in loaded.import_blobs() {
            match loaded.read_import_blob(&info.sha256) {
                Ok(bytes) => {
                    if let Err(e) =
                        self.import_workspace
                            .materialize(&info.sha256, info.codec, &bytes)
                    {
                        tracing::warn!(
                            sha = %info.sha256,
                            error = %e,
                            "import blob could not be staged for the worker — that step will fail"
                        );
                    }
                    self.imports.insert(
                        info.sha256.clone(),
                        ImportBlob {
                            codec: info.codec,
                            bytes: Arc::new(onecad_core::io::imports::OwnedSource::untracked(
                                bytes,
                            )),
                        },
                    );
                }
                Err(e) => tracing::warn!(
                    sha = %info.sha256,
                    error = %e,
                    "import blob unreadable — the document opens, that ImportStep step will fail"
                ),
            }
        }
    }

    /// Loads the "paint at open" caches out of a just-opened container: the
    /// `preview.png` thumbnail and every `meshes/<bodyId>.<lod>.mesh` blob.
    ///
    /// Everything here is best-effort by construction (Invariant 7: a cache
    /// degrades performance, never correctness). A stale container, an unreadable
    /// entry, a blob that is not valid MESH1 — all of it degrades to "no cached
    /// geometry", which is exactly the behavior before this feature existed.
    ///
    /// **Staleness is all-or-nothing.** A container-level `opsHash` mismatch means
    /// the timeline no longer matches the geometry those blobs were tessellated
    /// from, so painting ANY of them would show the user a body their document does
    /// not describe. One log line, then nothing is loaded.
    fn load_open_caches(&mut self, loaded: &LoadedContainer) {
        match loaded.read_cache(PREVIEW_PATH) {
            Ok(CacheRead::Present(bytes)) => self.preview_png = Some(Arc::new(bytes)),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "open: preview.png unreadable — no thumbnail"),
        }

        let entries = loaded.mesh_cache_entries();
        if entries.is_empty() {
            return;
        }
        if loaded.outcome.stale_caches {
            tracing::info!(
                entries = entries.len(),
                "open: container mesh caches are STALE (opsHash mismatch) — skipping all of them; \
                 the viewport stays empty until the open-regen publishes"
            );
            return;
        }
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        let reads = match loaded.read_caches(&paths) {
            Ok(reads) => reads,
            Err(e) => {
                tracing::warn!(error = %e, "open: mesh cache batch read failed — none loaded");
                return;
            }
        };

        let mut bytes_total = 0usize;
        let mut skipped = 0usize;
        for (entry, (_, read)) in entries.iter().zip(reads) {
            let blob = match read {
                CacheRead::Present(bytes) => bytes,
                CacheRead::Stale | CacheRead::Missing => {
                    skipped += 1;
                    continue;
                }
            };
            if let Err(e) = onecad_protocol::mesh::validate_mesh_blob(&blob) {
                tracing::warn!(
                    body = %entry.body, error = %e,
                    "open: container mesh cache entry is not valid MESH1 — skipped"
                );
                skipped += 1;
                continue;
            }
            if bytes_total + blob.len() > MAX_LOADED_MESH_BYTES {
                tracing::info!(
                    loaded = self.cached_meshes.len(),
                    bytes = bytes_total,
                    "open: mesh cache budget reached — remaining entries wait for the regen"
                );
                break;
            }
            bytes_total += blob.len();
            self.cached_meshes.insert(
                (entry.body, crate::worker::lod_from_str(&entry.lod)),
                Arc::new(blob),
            );
        }
        tracing::info!(
            loaded = self.cached_meshes.len(),
            skipped,
            bytes = bytes_total,
            "open: seeded last-saved geometry from the container (paints before the regen)"
        );
    }

    /// Names the bodies an `ImportStep` just minted from the STEP product names
    /// captured at import time.
    ///
    /// Runs on the **regen mirror**, immediately before
    /// [`adopt_regen_bodies`](onecad_core::edit::DocumentSession::adopt_regen_bodies)
    /// inserts the document metadata rows — so the name lands in the row the tree
    /// reads, the save persists, and a reopen restores. It is therefore also the
    /// point after which a user rename WINS: `merge_body_metadata` overlays
    /// `document.bodies` onto the mirror unconditionally, and `adopt_regen_bodies`
    /// is insert-only.
    ///
    /// Best effort by design (SCHEMA §7.3: names are recoverable evidence, never
    /// identity): a count mismatch between the probe's `productNames` and the bodies
    /// the op actually produced means the two lists cannot be zipped by ordinal
    /// without risking a wrong label, so the whole record is skipped. Empty names
    /// are skipped individually.
    fn apply_import_body_names(&mut self) {
        if self.import_names.is_empty() {
            return;
        }
        let produced = produced_bodies_of(&self.regen.timeline, &self.regen.bodies);
        for (record, names) in &self.import_names {
            let Some(bodies) = produced.get(record) else {
                continue; // not executed in this regen (rolled back / suppressed)
            };
            if bodies.len() != names.len() {
                tracing::debug!(
                    record = %record,
                    bodies = bodies.len(),
                    names = names.len(),
                    "importStep: productNames count differs from minted bodies — names skipped"
                );
                continue;
            }
            for (body, name) in bodies.iter().zip(names) {
                if !name.is_empty() {
                    self.regen.bodies.set_name(*body, name.clone());
                }
            }
        }
    }

    // ── Checkpoints (SCHEMA §7.7) ────────────────────────────────────────────

    /// Takes a checkpoint of the current head into the cache, on request: an explicit
    /// `save_document`. The regen driver mints its own ([`automatic_checkpoint`], and a
    /// published rollback's). No-op unless
    /// [`prepare_checkpoint`](Self::prepare_checkpoint) admits the mint. Best-effort:
    /// a worker failure skips the checkpoint (the cache is disposable — Invariant 7).
    pub async fn take_checkpoint_at_head(&mut self) {
        let Some(ticket) = self.prepare_checkpoint() else {
            return;
        };
        let saved = self
            .engine
            .save_checkpoint(ticket.step, &ticket.retain_steps)
            .await;
        if let Ok(artifacts) = saved {
            self.adopt_checkpoint(ticket, artifacts);
        }
    }

    /// The geometry engine behind this document, cloned out so a caller can drive a
    /// round-trip (e.g. `SaveCheckpoint`) **without holding the runtime lock**.
    /// Pairs with [`prepare_checkpoint`](Self::prepare_checkpoint) /
    /// [`adopt_checkpoint`](Self::adopt_checkpoint).
    #[must_use]
    pub fn engine_arc(&self) -> Arc<dyn GeometryEngine> {
        self.engine.clone()
    }

    /// The mesh provider behind this document, cloned out so a caller can pull
    /// MESH1 bytes for several bodies **without holding the runtime lock**
    /// across the worker round trips (the same R-WP11 rule
    /// [`engine_arc`](Self::engine_arc) exists for). The 3MF exporter is the
    /// first caller: it snapshots this alongside `head_body_ids` /
    /// `head_snapshot_id` under one short lock, then fetches every body's mesh
    /// after releasing it.
    #[must_use]
    pub fn meshes_arc(&self) -> Arc<dyn MeshProvider> {
        self.meshes.clone()
    }

    /// Admits (or refuses) a checkpoint mint at the current head, capturing the
    /// fencing tokens the artifacts must still be current against. `None` ⇒ skip.
    #[must_use]
    pub fn prepare_checkpoint(&self) -> Option<CheckpointTicket> {
        let applied = self.regen.timeline.cursor();
        if applied == 0 {
            return None;
        }
        let head_step = applied - 1;
        // The worker head must be the fully-regenerated document head (its last valid
        // step == head_step), else a checkpoint keyed at head_step would mis-describe
        // the worker's actual geometry.
        let head = self.latest_snapshot.as_ref()?;
        if head.step_index != Some(head_step) {
            tracing::info!(
                "checkpoint: SKIPPED at save — head step {head_step} not fully regenerated \
                 (snapshot step {:?}); the save proceeds without an acceleration base",
                head.step_index
            );
            return None;
        }
        let fencing = self.fencing.get();
        // VF-M2: a restarted worker is a fresh process holding NO geometry, while
        // `latest_snapshot` still describes the pre-restart head — so the check above
        // passes and SaveCheckpoint would mint an EMPTY-prefix checkpoint OVER the
        // valid one (the store's per-step insert overwrites), losing the acceleration
        // base and persisting a corrupt cache entry. Wait for the replay to republish.
        if fencing.1 != self.head_epoch {
            tracing::info!(
                "checkpoint: SKIPPED at save — head geometry was produced under worker epoch \
                 {} but the worker is now at epoch {}; the restart replay must land first",
                self.head_epoch.0,
                fencing.1 .0
            );
            return None;
        }
        Some(CheckpointTicket {
            step: head_step,
            retain_steps: self.checkpoint_steps(),
            fencing,
            context: self.checkpoint_context(head, head_step),
            automatic: None,
            _user: self.checkpoint_users.clone(),
        })
    }

    /// Stores just-saved checkpoint artifacts against the ticket that admitted them.
    /// A fencing move since [`prepare_checkpoint`](Self::prepare_checkpoint) means the
    /// artifacts no longer describe the head — a logged skip, never an error (the
    /// cache is disposable, Invariant 7).
    pub fn adopt_checkpoint(
        &mut self,
        ticket: CheckpointTicket,
        mut artifacts: CheckpointArtifacts,
    ) {
        if self.fencing.get() != ticket.fencing {
            tracing::info!(
                "checkpoint: DISCARDED at step {} — fencing moved during SaveCheckpoint \
                 (prepared at rev {} epoch {}, now rev {} epoch {})",
                ticket.step,
                ticket.fencing.0 .0,
                ticket.fencing.1 .0,
                self.fencing.get().0 .0,
                self.fencing.get().1 .0
            );
            return;
        }
        if artifacts.step != ticket.step {
            tracing::info!("checkpoint: DISCARDED answer for a different step");
            return;
        }
        // A duplicate artifact must not stand in for a missing body. Worker order
        // need not be the registry's creation order.
        let bodies = ticket.context.bodies.bodies();
        let mut expected: BTreeSet<_> = bodies.iter().map(|body| body.id).collect();
        let same_bodies = expected.len() == artifacts.artifacts.len()
            && artifacts
                .artifacts
                .iter()
                .all(|saved| expected.remove(&saved.envelope.body));
        artifacts.context = same_bodies.then_some(ticket.context);
        let fingerprint = artifacts
            .representative_envelope()
            .map(|env| env.occt_fingerprint.clone());
        let kept = match ticket.automatic {
            Some(history) => self.adopt_automatic_checkpoint(ticket.step, &history, artifacts),
            None => {
                self.checkpoints.save(ticket.step, artifacts);
                true
            }
        };
        // Replace the initial placeholder only from a checkpoint we accepted.
        if let Some(fingerprint) = fingerprint.filter(|_| kept) {
            self.occt_fingerprint = fingerprint;
        }
    }

    /// Whether the most recent [`begin_regen`](Self::begin_regen) compiled a
    /// checkpoint-accelerated (incremental) plan. Observability for tests.
    #[must_use]
    pub fn last_regen_used_checkpoint(&self) -> bool {
        self.last_regen_used_checkpoint
    }

    /// The number of checkpoints in the cache (tests / diagnostics).
    #[must_use]
    pub fn checkpoint_count(&self) -> usize {
        self.checkpoints.list().len()
    }

    /// The steps the cached checkpoints sit at, ascending.
    #[must_use]
    pub fn checkpoint_steps(&self) -> Vec<usize> {
        let mut steps: Vec<usize> = self.checkpoints.list().iter().map(|m| m.step).collect();
        steps.sort_unstable();
        steps
    }

    // ── Projection ───────────────────────────────────────────────────────────

    /// Check an assembly edit against the native host's visible-body admission cap.
    pub fn check_assembly_body_budget(
        &self,
        edit: &onecad_core::edit::assembly::AssemblyEdit,
        maximum: usize,
    ) -> Result<(), ApiError> {
        assembly_budget::check(self, edit, maximum)
    }

    /// Returns whether the document contains any assembly occurrences.
    #[must_use]
    pub fn has_assembly_occurrences(&self) -> bool {
        self.session
            .document()
            .assembly
            .occurrences
            .iter()
            .next()
            .is_some()
    }

    /// Returns definition-local body metadata and stable occurrence placements.
    ///
    /// # Errors
    /// Returns an error if the assembly's references are invalid.
    pub fn assembly_projection(&self) -> Result<crate::dto::AssemblyProjectionDto, ApiError> {
        self.assembly_projection_bounded(usize::MAX)
    }

    /// Bounds projected metadata before cloning any document-owned fields.
    pub fn assembly_projection_bounded(
        &self,
        maximum_bytes: usize,
    ) -> Result<crate::dto::AssemblyProjectionDto, ApiError> {
        let document = self.session.document();
        self.assembly_projection_charge(maximum_bytes)?;
        let root = self
            .regen
            .bodies
            .bodies()
            .iter()
            .map(|meta| crate::assembly_projection::body(meta, document.bodies.get(meta.id)))
            .collect();
        let mut projection = crate::assembly_projection::project_with_root(document, root)?;
        projection.persisted_generation = self.persisted_generation();
        for binding in &mut projection.joint_bindings {
            if self
                .transient_joint_repairs
                .contains(&(binding.joint, binding.side))
            {
                binding.needs_repair = true;
            }
        }
        for definition in &mut projection.definitions {
            if definition.id == document.root_definition_id.to_string() {
                definition.mesh_generation = self
                    .latest_snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.generation);
            } else if let Some((id, _)) = document
                .definitions
                .iter()
                .find(|(id, _)| id.to_string() == definition.id)
            {
                definition.mesh_generation = self.component_generation(*id);
            }
        }
        for (binding, source) in projection
            .joint_bindings
            .iter_mut()
            .zip(&document.assembly.joint_bindings)
        {
            binding.verified = projection.definitions.iter().any(|definition| {
                definition.id == source.definition.to_string()
                    && definition.mesh_generation.is_some()
            });
        }
        Ok(projection)
    }

    pub fn assembly_projection_charge(&self, maximum_bytes: usize) -> Result<usize, ApiError> {
        crate::assembly_projection::preflight(
            self.session.document(),
            &self.regen.bodies,
            maximum_bytes,
        )
    }

    /// Builds the frontend [`DocumentProjection`] from the authoritative document
    /// + the regen mirror (states) + the latest snapshot (body geometry).
    #[must_use]
    pub fn projection(&self) -> DocumentProjection {
        let doc = self.session.document();

        // Bodies: EXACTLY `merged_bodies` — the same registry a save writes, so the
        // tree shows what a reopen would restore. Membership is the regen mirror's
        // alone. A `document.bodies` row the regen does not carry is NOT projected: it
        // is either a row adopted for a body a later regen dropped (a suppressed or
        // deleted feature — projecting it would put a phantom, mesh-less row in the
        // tree) or an `AddBody` registration, which a save has never persisted either.
        let mut bodies = BTreeMap::new();
        for b in self.merged_bodies().bodies() {
            bodies.insert(
                b.id.to_string(),
                BodyDto {
                    id: b.id.to_string(),
                    created_by: b.created_by.to_string(),
                    name: b.name.clone(),
                    visible: b.visible,
                    health: b.health,
                    color: b.color,
                    face_colors: b
                        .face_colors
                        .iter()
                        .map(|(k, v)| (k.to_string(), *v))
                        .collect(),
                },
            );
        }

        // Sketches: real dof/status come from the last solver-lane solve
        // (`sketch_solve`, updated by enter/upsert/end-gesture, SCHEMA §7.4);
        // Solver fields are published only when the cached result certifies this
        // exact geometry token; open/restore and post-edit projections omit them.
        let mut sketches = BTreeMap::new();
        for (id, sk) in &doc.sketches {
            let geometry_token = sketch_geometry_token(sk);
            let solve = self
                .sketch_solve
                .get(id)
                .filter(|solved| solved.token == sketch_solve_token(sk));
            sketches.insert(
                id.to_string(),
                SketchDto {
                    id: id.to_string(),
                    name: sk.name.clone(),
                    visible: doc.sketch_visible(*id),
                    dof: solve.map(|solved| solved.dof),
                    status: solve.map(|solved| solved.status.tree_status()),
                    solve_geometry_token: solve.map(|_| geometry_token.clone()),
                    geometry_token,
                    host_face: sketch_host_face(sk),
                },
            );
        }

        // Datums: straight off the authoritative document. Unlike bodies there is
        // no regen mirror to reconcile against — a datum is pure core-owned state
        // that never crosses the OCW1 wire, so `document.datum_planes` IS the
        // truth (and is exactly what a save writes / a reopen restores).
        let mut datums = BTreeMap::new();
        for (id, d) in &doc.datum_planes {
            datums.insert(
                id.to_string(),
                DatumDto {
                    id: id.to_string(),
                    name: d.name.clone(),
                    kind: d.kind.name().to_string(),
                    base_plane_id: d.base_plane_id.clone(),
                    offset: d.offset,
                    plane: d.resolved_plane.into(),
                    resolved_valid: d.resolved_valid,
                },
            );
        }

        let features = doc
            .timeline
            .records()
            .iter()
            .enumerate()
            .map(|(i, rec)| self.feature_dto(i, rec))
            .collect();

        DocumentProjection {
            status: DocStatus::Ready,
            document_id: doc.id.to_string(),
            runtime_session: self.instance.to_string(),
            revision: self.fencing.revision().0,
            title: self.title.clone(),
            dirty: self.dirty,
            bodies,
            sketches,
            datums,
            features,
            // Variables: straight off the authoritative document, in declaration
            // order — the same table `list_variables` serves. It rides here (W5)
            // so a variable edit returns the SAME projection every other mutating
            // command does and can be correlated against its regen. Each row
            // carries its resolved value, inferred dimension and (if it is
            // broken) why — recomputed from the CURRENT table on every publish,
            // so a fixed variable's error clears without a regen round-trip.
            variables: variable_dtos(&doc.variables),
            // Timeline cursor + length drive the legacy-draft recovery hint
            // (`appliedOps < totalOps` ⇒ ops sit beyond the rollback bar).
            applied_ops: doc.timeline.cursor(),
            total_ops: doc.timeline.len(),
            // History reach (WP-U1): the frontend needs the DEPTHS to enable its
            // Undo/Redo rows and to tell an empty stack apart from a refused
            // revert, and the top-of-stack LABELS to name the step in both.
            undo_depth: self.session.undo_depth(),
            redo_depth: self.session.redo_depth(),
            undo_label: self.session.undo_label().map(str::to_owned),
            redo_label: self.session.redo_label().map(str::to_owned),
            geometry_source: self.geometry_source().to_string(),
        }
    }

    /// Which geometry the viewport is being fed right now (see
    /// [`DocumentProjection::geometry_source`]). Mirrors exactly what
    /// [`get_mesh`](Self::get_mesh) will serve: a snapshot wins, else the
    /// container's last-saved meshes, else nothing.
    fn geometry_source(&self) -> &'static str {
        if self.latest_snapshot.is_some() {
            GEOMETRY_SOURCE_LIVE
        } else if !self.cached_meshes.is_empty() {
            GEOMETRY_SOURCE_CACHED
        } else {
            GEOMETRY_SOURCE_NONE
        }
    }

    fn feature_dto(&self, index: usize, rec: &OperationRecord) -> FeatureDto {
        let kind = feature_kind(&rec.op);
        let label = if rec.name.is_empty() {
            default_label(&rec.op).to_string()
        } else {
            rec.name.clone()
        };
        let state = self
            .regen
            .timeline
            .state(index)
            .cloned()
            .unwrap_or(StepState::Dirty);
        // ONE call for the row's text AND its inline-editable primary dimension —
        // `dto::feature_value` decides both in a single match so a row can never
        // display one number and edit another (H3).
        let value = feature_value(&rec.op);
        FeatureDto {
            id: rec.record_id.to_string(),
            kind,
            op_type: op_type_name(&rec.op),
            label,
            value_text: value.text,
            primary_value: value.primary,
            primary_value_kind: value.primary_kind.map(ToString::to_string),
            // The variable binding, if any (WP-VE.2). Substitution rewrites a
            // Scalar's cached `value` and never its `expr`, so this is the stored
            // binding whichever record set this projection was built from.
            primary_expr: value.primary_expr,
            status: feature_status(&state),
            // Surface a step's worker failure reason (`StepState::Error{reason}`) so
            // the HistoryList row can tint + tooltip it end-to-end (Codex MAJOR-4).
            status_message: feature_status_message(&state),
            // This map and the step state share one atomic snapshot. A successful
            // retry replaces it without this entry, clearing stale evidence.
            // The expression diagnostic is MERGED on top afterwards: it is not a
            // worker verdict and must survive the per-snapshot replace.
            diagnostics: self.step_diagnostics(index),
            // From the RECORD, not the mirror state: the record is the single source
            // of truth for suppression (the state is derived), and the mirror can lag
            // the authoritative timeline between an edit and its regen.
            suppressed: rec.suppressed,
        }
    }

    /// The step's diagnostics: the worker's (replaced wholesale per snapshot)
    /// plus the Rust-side expression diagnostic (merged on top).
    ///
    /// The two have different lifetimes, which is why they are not one list at
    /// the source. A worker diagnostic belongs to a terminal and is replaced by
    /// the next one. An `EXPR_UNRESOLVED` is a pure function of (records,
    /// variables) — recomputed by `sync_regen_timeline` on EVERY edit — so it
    /// appears the instant the binding breaks (no regen round-trip needed) and
    /// disappears the instant it is fixed. Folding it into the snapshot map
    /// would make it either flicker (cleared by an unrelated republish) or stick
    /// (kept after the variable came back).
    fn step_diagnostics(&self, index: usize) -> Vec<onecad_core::regen::Diagnostic> {
        let mut out: Vec<onecad_core::regen::Diagnostic> = self
            .latest_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.diagnostics_by_step.get(&index))
            .map(|items| items.iter().take(64).cloned().collect())
            .unwrap_or_default();
        if matches!(self.regen.timeline.state(index), Some(StepState::Error { reason })
            if reason == "Component generator inputs require verified parameter repair")
        {
            out.push(onecad_core::regen::Diagnostic {
                severity: onecad_core::regen::Severity::Error,
                code: "COMPONENT_PARAMETERS_REQUIRE_REPAIR".into(),
                message: "Component generator inputs require verified parameter repair".into(),
                stage: None,
                reason_code: None,
                evidence: None,
            });
        }
        if let Some(item) = self.unresolved_variables.get(&index) {
            out.push(onecad_core::regen::Diagnostic {
                severity: onecad_core::regen::Severity::Error,
                code: EXPR_UNRESOLVED_CODE.to_string(),
                message: item.message.clone(),
                stage: None,
                reason_code: Some(expr_reason_code(item.kind).to_string()),
                evidence: None,
            });
        }
        if let Some(error) = self.feature_pattern_errors.get(&index) {
            out.push(onecad_core::regen::Diagnostic {
                severity: onecad_core::regen::Severity::Error,
                code: "FEATURE_PATTERN_SOURCE_INVALID".into(),
                message: error.message.clone(),
                stage: None,
                reason_code: Some(match error.disposition {
                    onecad_core::regen::feature_pattern::FeaturePatternFailureDisposition::InvalidCommand => "invalid-command",
                    onecad_core::regen::feature_pattern::FeaturePatternFailureDisposition::NeedsRepair => "needs-repair",
                }.into()),
                evidence: None,
            });
        }
        // WP-P B4, merged on top for the same reason: a projection's staleness is
        // a Rust-side verdict about the DOCUMENT, not a worker verdict about a
        // terminal, so folding it into the per-snapshot map would let an unrelated
        // republish clear it. It is a WARNING — the projected geometry is still
        // exactly what it was, it has simply stopped agreeing with its source, and
        // the user decides whether to update or detach.
        if let Some(item) = self
            .sketch_at_step(index)
            .and_then(|sketch| self.projection_stale.get(&sketch))
        {
            out.push(onecad_core::regen::Diagnostic {
                severity: onecad_core::regen::Severity::Warning,
                code: PROJECTION_STALE_CODE.to_string(),
                message: item.message.clone(),
                stage: None,
                reason_code: Some(PROJECTION_STALE_CODE.to_string()),
                // The frontend attributes the verdict to the OPEN sketch and counts
                // the stale entities from here — never by parsing `message`. Entity
                // ids are backend uuids (the frontend re-keys them like every other
                // per-entity map).
                evidence: Some(serde_json::json!({
                    "sketchId": item.sketch.to_string(),
                    "entityIds": item.entities.iter().map(|e| e.to_string()).collect::<Vec<_>>(),
                })),
            });
        }
        // WP-I, merged on top for the same reason: the adoption is a RUST-SIDE
        // migration notice about the DOCUMENT (this build froze the mate's axis
        // evidence for the first time), not a worker verdict about a terminal.
        // INFO, not a warning: nothing is wrong and nothing needs doing.
        if let Some(message) = self
            .session
            .document()
            .timeline
            .record(index)
            .and_then(|rec| self.mate_axis_adopted.get(&rec.record_id))
        {
            out.push(onecad_core::regen::Diagnostic {
                severity: onecad_core::regen::Severity::Info,
                code: MATE_AXIS_ADOPTED_CODE.to_string(),
                message: message.clone(),
                stage: None,
                reason_code: Some(MATE_AXIS_ADOPTED_CODE.to_string()),
                evidence: None,
            });
        }
        let record = self.session.document().timeline.record(index);
        if let Some(read) = record.and_then(|rec| self.import_diagnostics.get(&rec.record_id)) {
            out.extend(read.iter().take(64).cloned());
        }
        out
    }

    // ── Projected-geometry staleness (WP-P B4) ───────────────────────────────

    /// The per-sketch re-projection work a just-published snapshot owes.
    ///
    /// Returns one [`ProjectionProbe`] per sketch that (a) has a non-empty
    /// [`projections`](onecad_core::sketch::Sketch::projections) map and (b) has at
    /// least one SOURCE BODY whose geometry signature differs from the one the
    /// last completed check for that sketch answered against. A publish that moved
    /// none of a sketch's source bodies therefore costs zero worker round-trips.
    ///
    /// **Read-only.** The caller drives each probe with the lock RELEASED and
    /// hands the verdict back to
    /// [`adopt_projection_staleness`](Self::adopt_projection_staleness), which
    /// re-checks the head before writing anything.
    #[must_use]
    pub fn projection_probes(&self) -> Vec<ProjectionProbe> {
        let Some(snapshot) = self.latest_snapshot.as_ref() else {
            return Vec::new();
        };
        let live: BTreeMap<BodyId, Signature> = snapshot
            .bodies
            .iter()
            .map(|b| (b.body, b.signature.clone()))
            .collect();
        let mut out = Vec::new();
        for sketch in self.session.document().sketches.values() {
            if sketch.projections.is_empty() {
                continue;
            }
            let signatures: BTreeMap<BodyId, Signature> = sketch
                .projections
                .values()
                .filter_map(|src| live.get_key_value(&src.source_body))
                .map(|(body, sig)| (*body, sig.clone()))
                .collect();
            // A source body that has VANISHED from the snapshot leaves no signature
            // to compare, so it can never be "unchanged": the probe runs and the
            // ladder miss comes back as `absent`, which is the stale verdict. That
            // is deliberate — a vanished source must be reported, never re-bound.
            let all_present = sketch
                .projections
                .values()
                .all(|src| live.contains_key(&src.source_body));
            if all_present && self.projection_checked.get(&sketch.id) == Some(&signatures) {
                continue;
            }
            out.push(ProjectionProbe {
                sketch: sketch.id,
                snapshot: snapshot.id,
                plane: sketch.plane,
                sources: sketch
                    .projections
                    .iter()
                    .map(|(entity, src)| (*entity, src.clone()))
                    .collect(),
                signatures,
            });
        }
        out
    }

    /// Records one probe's verdict: the entities whose re-projected `projectedHash`
    /// no longer matches the one committed with them.
    ///
    /// **Drops its own result if the head moved.** A slow re-check answers against
    /// a snapshot that may no longer exist by the time it returns, and reporting
    /// staleness against a vanished head is worse than reporting nothing: the next
    /// publish re-probes anyway. Returns `true` when the verdict was adopted.
    pub fn adopt_projection_staleness(
        &mut self,
        probe: &ProjectionProbe,
        stale: Vec<EntityId>,
    ) -> bool {
        if self.latest_snapshot.as_ref().map(|s| s.id) != Some(probe.snapshot) {
            return false;
        }
        // The sketch may have been edited (or deleted) while the probe was out.
        let Some(sketch) = self.session.document().sketches.get(&probe.sketch) else {
            return false;
        };
        // The snapshot fence alone does not cover the ROWS: `project_to_sketch`,
        // `update_projection` and `detach_projection` all rewrite the provenance
        // map without publishing, so a verdict computed against the rows as they
        // were is about geometry that no longer exists — or silently ignores rows
        // that have since appeared. Either way the count-and-hash comparison sends
        // it back to the next publish (WP-P F8).
        let rows_moved = sketch.projections.len() != probe.sources.len()
            || probe.sources.iter().any(|(entity, source)| {
                sketch
                    .projections
                    .get(entity)
                    .map(|row| &row.projected_hash)
                    != Some(&source.projected_hash)
            });
        if rows_moved {
            return false;
        }
        // No timeline record yet (an unfinished sketch) — nowhere to hang the
        // diagnostic, so recording the signature would silence the check until
        // some unrelated body moved. Re-probe next publish (WP-P F9).
        if self.sketch_step_index(probe.sketch).is_none() {
            return false;
        }
        let stale: Vec<EntityId> = stale
            .into_iter()
            .filter(|e| sketch.projections.contains_key(e))
            .collect();
        self.projection_checked
            .insert(probe.sketch, probe.signatures.clone());
        if stale.is_empty() {
            self.projection_stale.remove(&probe.sketch);
            return true;
        }
        let message = format!(
            "{} projected {} in this sketch no longer {} its source geometry — update the \
             projection to re-cut it, or detach it to keep the current shape",
            stale.len(),
            if stale.len() == 1 {
                "entity"
            } else {
                "entities"
            },
            if stale.len() == 1 { "matches" } else { "match" },
        );
        self.projection_stale.insert(
            probe.sketch,
            ProjectionStale {
                sketch: probe.sketch,
                entities: stale,
                message,
            },
        );
        true
    }

    /// Drops a sketch's staleness verdict and its checked-signature baseline, so
    /// the next publish re-probes from scratch (`update_projection` /
    /// `detach_projection`).
    pub fn clear_projection_staleness(&mut self, sketch: SketchId) {
        self.projection_checked.remove(&sketch);
        self.projection_stale.remove(&sketch);
    }

    /// The stale-projection verdict for a sketch, if the last completed check
    /// found one (introspection / tests).
    #[must_use]
    pub fn projection_stale_entities(&self, sketch: SketchId) -> Vec<EntityId> {
        self.projection_stale
            .get(&sketch)
            .map(|item| item.entities.clone())
            .unwrap_or_default()
    }

    /// The timeline index of a sketch's own `Sketch` record, if it has one.
    fn sketch_step_index(&self, sketch: SketchId) -> Option<usize> {
        self.session.document().timeline.records().iter().position(
            |r| matches!(&r.op, Operation::Known(KnownOperation::Sketch(p)) if p.sketch == sketch),
        )
    }

    /// The sketch whose own `Sketch` record sits at `index`, if any — the inverse
    /// of [`sketch_step_index`](Self::sketch_step_index), used to render a
    /// per-sketch verdict onto the step the frontend shows it on.
    fn sketch_at_step(&self, index: usize) -> Option<SketchId> {
        match &self.session.document().timeline.records().get(index)?.op {
            Operation::Known(KnownOperation::Sketch(p)) => Some(p.sketch),
            _ => None,
        }
    }

    /// Applies a sketch edit that is only valid against the snapshot the picks
    /// behind it were taken from (WP-P).
    ///
    /// The fence is the point: promote → project → commit must be atomic with
    /// respect to the head, or a projection captured against one head lands in a
    /// sketch belonging to another and mints a `projectedHash` baseline that can
    /// never afterwards be detected as wrong.
    ///
    /// # Errors
    /// [`EngineError::OpFailed`] with `RefUnresolved` when the head moved, or the
    /// edit layer's own refusal.
    pub fn apply_sketch_edit_fenced(
        &mut self,
        snapshot: SnapshotId,
        sketch: SketchId,
        ops: Vec<SketchEditOp>,
    ) -> Result<CommandOutcome, EngineError> {
        self.gate_stale_pick(snapshot)?;
        self.apply(EditCommand::SketchEdit { sketch, ops })
            .map_err(|e| op_failed(e.to_string()))
    }

    // ── Sketch solver lane (SCHEMA §7.4) ─────────────────────────────────────

    /// Enters sketch mode: syncs the authoritative sketch to the worker solver lane
    /// (`SketchUpsert`) and returns the live session (entities/constraints wire form
    /// plus real dof/status). The sketch must already exist (a new sketch is created
    /// via [`EditCommand::AddSketch`] through [`apply`](Self::apply) first).
    ///
    /// # Errors
    /// [`EngineError`] on an unknown sketch or a worker-side failure.
    pub async fn enter_sketch(
        &mut self,
        sketch_id: SketchId,
    ) -> Result<SketchSessionDto, EngineError> {
        self.enter_sketch_with_outcome(sketch_id)
            .await
            .map(|(dto, _)| dto)
    }

    /// Entry can resolve legacy geometry; its mutation must reach regen/autosave.
    pub async fn enter_sketch_with_outcome(
        &mut self,
        sketch_id: SketchId,
    ) -> Result<(SketchSessionDto, Option<CommandOutcome>), EngineError> {
        let _claim = self.claim_upsert_lane(sketch_id).await?;
        let sketch = self.sketch_or_err(sketch_id, "enterSketch")?;
        self.pending_sketch_finish = None;
        // B1 squash: remember the pre-session sketch + undo watermark so finish/cancel
        // can collapse every in-session granular edit into ONE net undoable command. If
        // a session for the SAME sketch is already open (a double-enter / a model-mode
        // read that forgot to close), KEEP the older watermark + prior so the squash
        // still covers the whole range — resetting to a later point would strand the
        // earlier granular steps. But REFUSE the keep when the stack has since shrunk
        // below the stored watermark (finding 2b — a document undo popped below the
        // enter point): that watermark is stale, so fall through to a fresh session.
        let keep_existing = matches!(
            &self.sketch_session,
            Some(s) if s.sketch_id == sketch_id && s.history_valid && s.retained_watermark(self.session.evictions()) <= self.session.undo_depth() && s.history_epoch == self.engine.current_epoch()
        );
        // Capture before the solve correction, but install only after success:
        // a failed entry must not replace a previously open session.
        let undo_watermark = self.session.undo_depth();
        let evicted_at_enter = self.session.evictions();
        let (solved, after) = self.solve_sketch_candidate(&sketch).await?;
        let outcome = self.commit_sketch_solve(sketch.clone(), after.clone(), Vec::new())?;
        self.record_upsert(sketch_id, &solved);
        if !keep_existing {
            self.sketch_session = Some(SketchSession {
                token: Uuid::new_v4(),
                history_redo: 0,
                history_valid: true,
                history_epoch: self.engine.current_epoch(),
                sketch_id,
                prior: sketch.clone(),
                undo_watermark,
                evicted_at_enter,
                created_this_visit: false,
            });
        }
        let (plane, entities, constraints) = crate::worker::wire::sketch_wire(&after);
        Ok((
            SketchSessionDto {
                edit_session: self
                    .sketch_edit_token(sketch_id)
                    .map(|token| token.to_string()),
                history: self.sketch_history_availability(sketch_id),
                sketch_id: sketch_id.to_string(),
                plane,
                entities,
                constraints,
                dof: solved.dof,
                status: solved.status,
                truth: solved.truth,
                solve_current: true,
                // Surface the entering solve's conflicting constraints (SCHEMA §7.4) so
                // re-entering a conflicting sketch tints the offending constraints.
                conflicting: solved.conflicting,
                // Same projection for the per-entity state: entering a sketch colours
                // its pinned-down entities without waiting for the next upsert.
                entity_states: solved.entity_states,
                projections: crate::sketch_projection::projections_dto(&after),
            },
            outcome,
        ))
    }

    pub fn mark_open_sketch_created(&mut self, sketch_id: SketchId) {
        if let Some(session) = self
            .sketch_session
            .as_mut()
            .filter(|s| s.sketch_id == sketch_id)
        {
            session.created_this_visit = true;
        }
    }

    /// Reads a sketch's current geometry as a static snapshot — no worker call, no
    /// session/gesture state, no mutation (`getSketch`; the model-mode display-layer
    /// read). Returns the same [`SketchSessionDto`] shape as
    /// [`enter_sketch`](Self::enter_sketch), but `dof`/`status` come from the
    /// `sketch_solve` cache of the last solver-lane solve rather than a fresh solve;
    /// a sketch that has never been entered/upserted reads `dof:0`/`UnderConstrained`
    /// (the same "not yet solved" fallback [`SketchSolveStatus::parse`] documents).
    ///
    /// # Errors
    /// [`EngineError`] on an unknown sketch.
    pub fn get_sketch(&self, sketch_id: SketchId) -> Result<SketchSessionDto, EngineError> {
        let sketch = self.sketch_or_err(sketch_id, "getSketch")?;
        let (plane, entities, constraints) = crate::worker::wire::sketch_wire(&sketch);
        let token = sketch_solve_token(&sketch);
        let solved = self
            .sketch_solve
            .get(&sketch_id)
            .filter(|cached| cached.token == token);
        Ok(SketchSessionDto {
            edit_session: self
                .sketch_edit_token(sketch_id)
                .map(|token| token.to_string()),
            history: self.sketch_history_availability(sketch_id),
            sketch_id: sketch_id.to_string(),
            plane,
            entities,
            constraints,
            dof: solved.map_or(0, |s| s.dof),
            status: solved.map_or(SketchSolveStatus::UnderConstrained, |s| s.status),
            solve_current: solved.is_some(),
            truth: solved.map_or_else(Default::default, |s| s.truth.clone()),
            conflicting: solved.map_or_else(Vec::new, |s| s.conflicting.clone()),
            // Likewise no per-entity evidence: empty means "nothing to say"
            // (SCHEMA §7.4), which is exactly true of a cache-backed read.
            entity_states: crate::dto::EntityStates::new(),
            projections: crate::sketch_projection::projections_dto(&sketch),
        })
    }

    /// Captures an immutable, read-only region query for a persisted sketch.
    ///
    /// The returned query is driven after releasing the runtime lock. Unlike
    /// [`finish_sketch`](Self::finish_sketch), it never squashes or closes an
    /// edit session and never changes document/undo state.
    pub fn prepare_sketch_regions(
        &self,
        sketch_id: SketchId,
    ) -> Result<PreparedSketchRegions, EngineError> {
        // `drive()` runs unlocked and re-upserts this snapshot into the worker's
        // per-sketch `SketchStore` entry. Mid-gesture that is destructive, but NOT
        // for the reason this comment used to claim: `SolveDrag` never reads the
        // store (the worker's `Gesture` owns a private `Sketch` clone), so drag
        // replies cannot "apply onto stale state". The damage is at `EndGesture`,
        // which commits by reading the store BACK — it would apply the solved drag
        // positions onto this stale re-upserted clone and `put` them at a revision
        // derived from the pre-query one, which `SketchStore::put` assigns exactly
        // and therefore lets REGRESS. Full write-up + the deferred worker-side
        // monotonicity fix: [`solver_lane`].
        //
        // Keep the named refusal (a better message than the claim's) and THEN take
        // the claim, which is what actually closes the check-then-act window: this
        // check only looks at `active_gesture` right now, while the claim is held
        // through the whole unlocked drive.
        if self
            .active_gesture
            .as_ref()
            .is_some_and(|g| g.sketch_id == sketch_id)
        {
            return Err(op_failed(format!(
                "getSketchRegions: sketch {sketch_id} has an active drag gesture — retry after pointer-up"
            )));
        }
        let sketch = self.sketch_or_err(sketch_id, "getSketchRegions")?;
        let claim = self
            .solver_lane
            .claim(sketch_id, LaneOwner::RegionQuery)
            .map_err(|held| {
                op_failed(format!(
                    "getSketchRegions: {} is in flight for sketch {sketch_id} — retry",
                    held.describe()
                ))
            })?;
        Ok(PreparedSketchRegions {
            sketch,
            solver: self.solver.clone(),
            _claim: claim,
        })
    }

    /// Applies a batch of sketch edits authoritatively (one undoable
    /// [`EditCommand::SketchEdit`]) then re-solves on the worker for live dof/status
    /// (SCHEMA §7.4). Successful corrections share the triggering edit's history.
    ///
    /// # Errors
    /// [`EngineError`] on a read-only document, an invalid edit, or a worker failure.
    pub async fn sketch_upsert(
        &mut self,
        sketch_id: SketchId,
        ops: Vec<SketchEditOp>,
    ) -> Result<SketchUpsertDto, EngineError> {
        self.sketch_upsert_with_outcome(sketch_id, ops)
            .await
            .map(|(solved, _)| solved)
    }

    /// [`sketch_upsert`](Self::sketch_upsert) plus the exact edit outcome the app
    /// scheduler must consume. `None` means no authoritative geometry changed.
    pub async fn sketch_upsert_with_outcome(
        &mut self,
        sketch_id: SketchId,
        ops: Vec<SketchEditOp>,
    ) -> Result<(SketchUpsertDto, Option<CommandOutcome>), EngineError> {
        if self.read_only {
            return Err(op_failed("sketchUpsert: read-only document"));
        }
        let _claim = self.claim_upsert_lane(sketch_id).await?;
        let sketch = self
            .session
            .prepare_sketch_edit(sketch_id, &ops)
            .map_err(|e| op_failed(format!("sketchUpsert edit: {e}")))?;
        let (solved, after) = self.solve_sketch_candidate(&sketch).await?;
        let outcome = self.commit_sketch_solve(sketch, after, ops)?;
        self.record_upsert(sketch_id, &solved);
        Ok((solved, outcome))
    }

    /// Exits sketch mode / cancels an in-flight gesture without committing (SCHEMA
    /// §7.4 — discard scratch).
    ///
    /// With `discard = false` the document is unchanged: the in-session granular
    /// edits are merely collapsed into one net undo step (the exit-and-keep that
    /// Esc and Finish use).
    ///
    /// With `discard = true` (WP-U7 D-1 — the sketch chrome's **Cancel**) that net
    /// step is then UNDONE, so the sketch is back to the state it had at
    /// `enter_sketch`, and the redo entry the undo pushed is dropped (redoing it
    /// would re-create the session the user just discarded). A discard the runtime
    /// cannot honour reports itself in
    /// [`CancelSketchOutcome::kept_reason`] and keeps today's behaviour — it never
    /// reverts a step it is not sure belongs to the session.
    ///
    /// # Errors
    /// Never fails hard; a best-effort worker `EndGesture` (no commit) is ignored.
    pub async fn cancel_sketch(
        &mut self,
        sketch_id: SketchId,
        discard: bool,
    ) -> Result<CancelSketchOutcome, EngineError> {
        if discard && self.require_generation_capacity().is_err() {
            return Ok(CancelSketchOutcome::kept(Some(
                "persisted generation exhausted",
            )));
        }
        let created = self
            .sketch_session
            .as_ref()
            .filter(|session| session.sketch_id == sketch_id)
            .map(|session| {
                (
                    session.created_this_visit,
                    session.retained_watermark(self.session.evictions()),
                )
            });
        if discard && self.read_only {
            return Ok(CancelSketchOutcome::kept(Some("the document is read-only")));
        }
        if discard && matches!(self.active_gesture.as_ref(), Some(g) if g.sketch_id != sketch_id) {
            return Ok(CancelSketchOutcome::kept(Some(
                "another sketch gesture is active",
            )));
        }
        if discard
            && matches!(created, Some((true, watermark)) if !self.session.is_created_sketch_suffix(watermark, sketch_id)
                || self.session.document().sketch_dirty_step(sketch_id).is_some())
        {
            return Ok(CancelSketchOutcome::kept(Some(
                "the sketch creation is interleaved or has dependents",
            )));
        }
        if matches!(self.active_gesture.as_ref(), Some(g) if g.sketch_id == sketch_id) {
            let g = self.active_gesture.take().expect("matched active gesture");
            self.sketch_solve.remove(&g.sketch_id);
            // Discard worker scratch; session squash handles already authored edits.
            let _ = self.solver.cancel_gesture(g.gesture_id).await;
        }
        // B1 squash: the in-flight worker gesture is discarded, but any granular
        // sketch_upsert edits committed during the session collapse into one net
        // undoable command (same as finish) so the user reverts the whole session
        // with a single undo.
        let squash = self.squash_sketch_session(sketch_id);
        if !discard {
            self.pending_sketch_finish =
                (squash == SessionSquash::NetStep).then_some((sketch_id, self.undo_position()));
            tracing::info!("cancel_sketch: sketch={sketch_id} squashed (no timeline record)");
            return Ok(CancelSketchOutcome::kept(None));
        }
        match squash {
            // The one case a revert is provably the session's own work.
            SessionSquash::NetStep => {
                let Some(outcome) = self.session.undo() else {
                    tracing::info!(
                        "cancel_sketch: sketch={sketch_id} discard REFUSED (undo stood down)"
                    );
                    return Ok(CancelSketchOutcome::kept(Some(
                        "the edit could not be reverted",
                    )));
                };
                let mut dirty_floor = outcome.dirty_floor;
                let mut revert = self.revert_report(outcome);
                // A discarded session must not be redoable back into existence.
                self.session.clear_redo();
                tracing::info!(
                    "cancel_sketch: sketch={sketch_id} DISCARDED (net session step reverted)"
                );
                if matches!(created, Some((true, _))) {
                    let outcome = self.session.undo().expect("creation suffix preflighted");
                    dirty_floor =
                        timeline_states::earliest_dirty_floor(dirty_floor, outcome.dirty_floor);
                    revert = self.revert_report(outcome);
                    self.session.clear_redo();
                }
                self.after_mutation(dirty_floor);
                self.note_regen_request(revert.regen.is_some());
                Ok(CancelSketchOutcome {
                    discarded: true,
                    kept_reason: None,
                    revert: Some(revert),
                })
            }
            // Nothing was committed since enter (or it netted to zero): the
            // document already holds the state the discard asks for.
            SessionSquash::NoNetStep => {
                let creation_revert = if matches!(created, Some((true, _))) {
                    let outcome = self.session.undo().expect("creation suffix preflighted");
                    let dirty_floor = outcome.dirty_floor;
                    let revert = self.revert_report(outcome);
                    self.session.clear_redo();
                    self.after_mutation(dirty_floor);
                    self.note_regen_request(revert.regen.is_some());
                    Some(revert)
                } else {
                    None
                };
                tracing::info!("cancel_sketch: sketch={sketch_id} discarded (nothing to revert)");
                Ok(CancelSketchOutcome {
                    discarded: true,
                    kept_reason: None,
                    revert: creation_revert,
                })
            }
            SessionSquash::Refused(reason) | SessionSquash::NoSession(reason) => {
                tracing::info!(
                    "cancel_sketch: sketch={sketch_id} discard REFUSED ({reason}) — changes kept"
                );
                Ok(CancelSketchOutcome::kept(Some(reason)))
            }
        }
    }

    /// Computes the closed profile regions for a sketch (SCHEMA §7.4 `SketchRegions`)
    /// — the extrude/revolve profile source. Syncs the sketch first so the regions
    /// reflect the latest geometry. Regions are a rebuildable cache, so they are
    /// returned but not persisted (the worker re-derives the same normative
    /// `regionId` during regen).
    ///
    /// # Errors
    /// [`EngineError`] on an unknown sketch or a worker failure.
    pub async fn finish_sketch(
        &mut self,
        sketch_id: SketchId,
    ) -> Result<FinishSketchDto, EngineError> {
        self.finish_sketch_with_outcome(sketch_id)
            .await
            .map(|(dto, _)| dto)
            .map_err(|e| e.error)
    }

    /// [`finish_sketch`](Self::finish_sketch) plus the timeline-record outcome the
    /// api layer must forward to the regen scheduler (mirrors
    /// [`sketch_upsert_with_outcome`](Self::sketch_upsert_with_outcome)).
    ///
    /// The timeline record is upserted BEFORE the regions are computed, and a
    /// region refusal is reported without rolling it back — see the ordering
    /// comment at the `sketch_regions` call for why (sketch-regions-3).
    pub async fn finish_sketch_with_outcome(
        &mut self,
        sketch_id: SketchId,
    ) -> Result<(FinishSketchDto, Option<CommandOutcome>), FinishSketchError> {
        // The Enter/E finish handoff can land while a drag is still live (the
        // frontend's pointer-up cancel lost the race) — clear the dangling
        // gesture here too (cancel_sketch's take-once, scoped to this sketch)
        // so it cannot forever block prepare_sketch_regions's guard above nor
        // leak an orphaned gesture on the worker.
        if self
            .active_gesture
            .as_ref()
            .is_some_and(|g| g.sketch_id == sketch_id)
        {
            if let Some(g) = self.active_gesture.take() {
                self.solver.cancel_gesture(g.gesture_id).await?;
            }
        }
        let _claim = self.claim_upsert_lane(sketch_id).await?;
        let sketch = self.sketch_or_err(sketch_id, "finishSketch")?;
        let pending = self.pending_sketch_finish.take();
        let (solved, after) = self.solve_sketch_candidate(&sketch).await?;
        let mut outcome = self.commit_sketch_solve(sketch, after, Vec::new())?;
        self.record_upsert(sketch_id, &solved);
        // B1 squash: collapse every in-session granular edit into ONE net command.
        let squash = self.squash_sketch_session(sketch_id);
        // The regen plan resolves a modeling op's profile ONLY from a preceding
        // Sketch step, so the finished sketch must own an up-to-date timeline
        // record — without it every extrude off this sketch fails with "profile
        // sketch not found in plan" (the interactive flow authored none before).
        let append_to_sketch_edit =
            squash == SessionSquash::NetStep || pending == Some((sketch_id, self.undo_position()));
        match self.upsert_sketch_record(sketch_id, append_to_sketch_edit) {
            Ok(Some(record)) => match &mut outcome {
                Some(adoption) => merge_outcome(adoption, &record),
                None => outcome = Some(record),
            },
            Ok(None) => {}
            Err(e) => {
                return Err(FinishSketchError {
                    error: op_failed(format!("finishSketch: sketch record: {e}")),
                    committed: outcome.map(Box::new),
                });
            }
        }
        // ORDER MATTERS — regions are computed AFTER the record is committed.
        // The regions call is the one step here that a worker can refuse, and it
        // used to run FIRST: a refusal returned early, leaving the timeline record
        // pinned to the PRE-edit sketch while the document held the edited one, so
        // the next regen silently rebuilt stale geometry (sketch-regions-3). The
        // record is the durable half and the regions are a rebuildable cache, so
        // the cache is what fails: the record stays committed and the refusal
        // surfaces as an `opFailed` naming the worker's reason.
        // A refusal here happens AFTER the record was committed: the error carries
        // that outcome so the api layer still emits the projection, schedules the
        // regen and notes the mutation (adversarial review 2026-09-03 — without it
        // the committed record was unregenerated, invisible and unsaved).
        let regions = match self.solver.sketch_regions(&sketch_id.to_string()).await {
            Ok(regions) => regions,
            Err(e) => {
                return Err(FinishSketchError {
                    error: prefixed_engine_error("finishSketch", e),
                    committed: outcome.map(Box::new),
                });
            }
        };
        Ok((regions, outcome))
    }

    /// Creates or refreshes the sketch's `Sketch` timeline record from the
    /// current authoritative sketch. Unchanged content is a no-op so an
    /// edit-free finish never dirties regen.
    fn upsert_sketch_record(
        &mut self,
        sketch_id: SketchId,
        append_to_sketch_edit: bool,
    ) -> Result<Option<CommandOutcome>, DomainError> {
        self.require_generation_capacity()?;
        let Some(sketch) = self.session.document().sketch(sketch_id).cloned() else {
            return Ok(None);
        };
        let mut op = sketch_record_op(&sketch);
        let existing = self
            .session
            .document()
            .timeline
            .records()
            .iter()
            .find_map(|r| match &r.op {
                Operation::Known(KnownOperation::Sketch(p)) if p.sketch == sketch_id => {
                    Some((r.record_id, r.op.clone()))
                }
                _ => None,
            });
        // VF-B5a anti-time-travel guard: a legacy record backfilled at the FRONT of
        // the timeline can sit ahead of its host body's producer, and stamping
        // `host_face` on it would author an edge `validate_temporal` must reject —
        // turning an ordinary re-finish into a hard error. Drop the stamp for that
        // record instead; the gate's attachment bridge still covers the sketch.
        if let (Some((record_id, _)), Operation::Known(KnownOperation::Sketch(p))) =
            (existing.as_ref(), &mut op)
        {
            let host_body = p.host_face.as_ref().and_then(|f| f.primary.as_ref());
            if let Some(primary) = host_body {
                if !self
                    .session
                    .graph()
                    .produces_before(primary.body, *record_id)
                {
                    tracing::warn!(
                        "sketch record: sketch={sketch_id} record={record_id} precedes its host \
                         body {} — leaving hostFace unstamped (anti-time-travel)",
                        primary.body
                    );
                    p.host_face = None;
                }
            }
        }
        match existing {
            None => {
                let record = OperationRecord::new(RecordId(Uuid::new_v4()), 0, "Sketch", op);
                tracing::info!(
                    "sketch record: MINT sketch={sketch_id} record={}",
                    record.record_id
                );
                self.apply(EditCommand::AddOperation {
                    record,
                    at_cursor: true,
                })
                .map(Some)
            }
            Some((record, old)) if old != op => {
                tracing::info!("sketch record: REFRESH sketch={sketch_id} record={record}");
                if append_to_sketch_edit {
                    if self.read_only {
                        return Err(DomainError::ReadOnly);
                    }
                    if let Some(outcome) = self.session.refresh_finished_sketch_record(
                        sketch_id,
                        record,
                        op.clone(),
                    )? {
                        if let Some(dirty) = outcome.dirty {
                            self.checkpoints.invalidate_from(dirty.from);
                        }
                        self.after_mutation(outcome.dirty.map(|dirty| dirty.from));
                        self.note_regen_request(
                            outcome.regen != onecad_core::edit::RegenHint::None,
                        );
                        return Ok(Some(outcome));
                    }
                }
                self.apply(EditCommand::UpdateOperationParams { record, op })
                    .map(Some)
            }
            Some(_) => {
                tracing::debug!("sketch record: unchanged sketch={sketch_id}");
                Ok(None)
            }
        }
    }

    // ── Element identity (SCHEMA §7.5) ───────────────────────────────────────

    /// Promotes snapshot-scoped TopoKey picks to persistent, globally-unique
    /// `ElementId`s (SCHEMA §7.5 `AcquireElementIds`): the worker returns the
    /// resolved `topoKey → (kind, descriptor, anchor)` evidence and **Rust mints /
    /// owns the ids** ([`mint_element_ids`]). The promotion cache upholds Invariant 1
    /// (re-picking the same `(body, topoKey)` returns the same id) and the binding is
    /// recorded in the document element partition index.
    ///
    /// # Errors
    /// [`EngineError`] on a worker failure, a recoverable `OpFailed` when the
    /// pick was taken against a snapshot that is no longer the head (VF-M3), or a
    /// recoverable `OpFailed` when a pick is not TopoKey-shaped at all.
    pub async fn promote_selection(
        &mut self,
        snapshot: SnapshotId,
        body: BodyId,
        picks: Vec<(TopoKey, Option<AnchorIntent>)>,
    ) -> Result<Vec<PromotedElementDto>, EngineError> {
        self.require_generation_capacity()
            .map_err(|error| op_failed(error.to_string()))?;
        let minted = self.promote_inner(snapshot, body, picks).await?;
        let mut out = Vec::with_capacity(minted.len());
        let mut changed = false;
        for (id, ev) in minted {
            // A persisted promotion supersedes any staged evidence for the same id.
            self.staged.remove(&id);
            // Record the partition binding into the (regen-mirror) element index,
            // WITH the evidence a fresh session needs to find this element again
            // (DI-4). The anchor and descriptor are already in hand here and were
            // previously dropped on the floor, which is why an authored face colour
            // survived a save and then had nothing to paint after a reopen — the
            // worker's partition is minted on demand and dies with the process.
            let mut entry = ElementEntry::new(ev.body, ev.kind)
                .with_evidence(ev.anchor.clone(), ev.descriptor.clone());
            entry.import_source_identity = ev.import_source_identity.clone();
            self.stamp_anchor_freshness(&mut entry);
            changed |= self.regen.elements.get(&id) != Some(&entry);
            self.regen.elements.insert(id.clone(), entry);
            out.push(PromotedElementDto {
                topo_key: ev.topo_key.as_str().to_string(),
                element_id: id.as_str().to_string(),
                kind: kind_str(ev.kind).to_string(),
                body_id: crate::worker::wire::body_id_wire(ev.body),
            });
        }
        // `regen.elements` is PERSISTED — `build_save_payload` writes it out as
        // `doc.elements`. Marking dirty here (rather than at the two commands that
        // reach this method) is what keeps the class closed: any future caller of
        // `promote_selection` inherits it. Without this the promotion rode along in
        // the next save while `dirty` stayed false, so the close prompt was skipped
        // and — once the autosave learned to gate on dirtiness — the promotion was
        // never autosaved at all.
        //
        // NOT on a read-only document. `apply` refuses those outright, so nothing
        // else can dirty one, and a promotion is identity plumbing rather than user
        // intent: claiming unsaved work on a document that cannot be saved would arm
        // a crash marker and offer a face pick back as "unsaved changes".
        if changed && !self.read_only {
            self.persisted_generation = self
                .persisted_generation
                .checked_add(1)
                .expect("persisted generation exhausted");
            self.dirty = true;
        }
        Ok(out)
    }

    /// Gate, acquire, mint, bind and cache: the shared, non-persisting half of
    /// [`promote_selection`](Self::promote_selection) and staged promotion. The
    /// worker binding is process-scoped and the cache is in-memory, so nothing
    /// here reaches `doc.elements` or dirties the document.
    pub(crate) async fn promote_inner(
        &mut self,
        snapshot: SnapshotId,
        body: BodyId,
        picks: Vec<(TopoKey, Option<AnchorIntent>)>,
    ) -> Result<Vec<(ElementId, onecad_core::regen::WorkerElementEvidence)>, EngineError> {
        self.gate_stale_pick(snapshot)?;
        // The MESH1 id table is a TWO-NAMESPACE table: `Tessellate.cpp` substitutes
        // the minted ElementId for any element that already has a live binding, and
        // the viewport hands that label straight back as the pick's `topoKey`
        // (`Picker.ts`). The worker's `resolve_pick` parses only `f:N`/`e:N`/`v:N`,
        // so such a pick used to fall through to the anchor rung — and, when that
        // missed, come back as "an incomplete or mismatched batch", i.e. "Selection
        // is out of date" on a perfectly fresh pick (UX review 2026-09-11).
        //
        // Refuse it HERE, saying what it actually is. An ElementId is already the
        // persistent handle promotion mints, so re-promoting one would at best
        // duplicate it and at worst let the anchor rung bind a different element.
        //
        // The shape test is [`TopoKey::parse`], the one definition of the form
        // (`<f|e|v|b>:<u64>`), not a prefix list: `f:` and `face:1` both pass a
        // prefix test and then resolve to nothing a worker round-trip later.
        if let Some(key) = picks
            .iter()
            .map(|(topo_key, _)| topo_key)
            .find(|topo_key| !topo_key.is_valid())
            .map(TopoKey::as_str)
        {
            return Err(EngineError::OpFailed {
                code: onecad_core::regen::OpFailureCode::RefUnresolved,
                recoverable: true,
                message: if key.starts_with("el_") {
                    format!(
                        "pick '{key}' is an ElementId, not a TopoKey — it is already persistent \
                         and needs no promotion"
                    )
                } else {
                    format!("pick '{key}' is not a TopoKey — expected 'f:N', 'e:N' or 'v:N'")
                },
                diagnostics: Vec::new(),
            });
        }
        let mut requested_keys: Vec<String> = picks
            .iter()
            .map(|(topo_key, _)| topo_key.as_str().to_string())
            .collect();
        let req = AcquireRequest {
            snapshot_id: snapshot,
            body,
            picks: picks
                .into_iter()
                .map(|(topo_key, anchor)| Pick { topo_key, anchor })
                .collect(),
        };
        let mut evidence = self.engine.acquire_element_ids(req).await?;
        let mut returned_keys: Vec<String> = evidence
            .iter()
            .filter(|entry| entry.body == body)
            .map(|entry| entry.topo_key.as_str().to_string())
            .collect();
        requested_keys.sort();
        returned_keys.sort();
        if returned_keys != requested_keys || evidence.len() != requested_keys.len() {
            return Err(EngineError::OpFailed {
                code: onecad_core::regen::OpFailureCode::RefUnresolved,
                recoverable: true,
                message: format!(
                    "element promotion returned an incomplete or mismatched batch — re-pick \
                     (requested=[{}] returned=[{}])",
                    requested_keys.join(","),
                    returned_keys.join(",")
                ),
                diagnostics: Vec::new(),
            });
        }
        for item in &evidence {
            self.validate_import_evidence(item)?;
        }
        // Rust owns id identity: seed `existing` from the promotion cache so a
        // re-pick of the same (snapshot, body, topoKey) reuses the id (Invariant 1).
        let prev_gen = self.previous_promotion_generation(snapshot);
        for e in &mut evidence {
            if e.existing.is_some() {
                continue;
            }
            if let Some(hit) = self.promoted.get(&(snapshot, e.body, e.topo_key.clone())) {
                e.existing = Some(hit.element_id.clone());
                continue;
            }
            // Cross-generation reuse (Invariant 1 across a regen) is DESCRIPTOR-PINNED.
            // A regen that renumbers ordinals keeps the TopoKey and moves the geometry
            // under it, so the key alone proves nothing; byte-equal worker evidence
            // does. A false negative here just mints a fresh id — the safe direction
            // (a new sketch instead of silently re-entering the wrong one).
            if let Some(prev) = prev_gen {
                if let Some(hit) = self.promoted.get(&(prev, e.body, e.topo_key.clone())) {
                    if hit.kind == e.kind
                        && hit.descriptor.is_some()
                        && hit.descriptor == e.descriptor
                        && hit.import_source_identity == e.import_source_identity
                    {
                        e.existing = Some(hit.element_id.clone());
                    }
                }
            }
        }
        for item in &evidence {
            self.validate_import_evidence(item)?;
        }
        let minted = mint_element_ids(evidence);
        self.ensure_promotions_not_quarantined(&minted)?;
        self.validate_minted_import_identities(&minted)?;
        let bindings = minted
            .iter()
            .map(|(element_id, evidence)| ElementBinding {
                import_source_identity: evidence.import_source_identity.clone(),
                element_id: element_id.clone(),
                topo_key: evidence.topo_key.clone(),
                body: evidence.body,
                kind: evidence.kind,
                anchor: evidence.anchor.clone(),
            })
            .collect();
        self.engine
            .bind_element_ids(BindElementIdsRequest {
                snapshot_id: snapshot,
                bindings,
            })
            .await?;
        for (id, ev) in &minted {
            self.promoted.insert(
                (snapshot, ev.body, ev.topo_key.clone()),
                PromotionEntry {
                    element_id: id.clone(),
                    kind: ev.kind,
                    descriptor: ev.descriptor.clone(),
                    import_source_identity: ev.import_source_identity.clone(),
                },
            );
        }
        Ok(minted)
    }

    /// Refuses a promotion whose pick was taken against a snapshot that is no
    /// longer the head (VF-M3).
    ///
    /// A `TopoKey` is a 1-based ordinal into the snapshot's shape map, so the SAME
    /// key names a DIFFERENT face once a regen renumbers the ordinals. Promoting it
    /// anyway mints a persistent, op-referencable id for geometry the user never
    /// picked — the H5-B defect class this whole migration exists to kill. A loud
    /// recoverable refusal ("re-pick") is the only safe answer.
    ///
    /// **Skipped when there is no positive head.** `latest_snapshot` is `None`
    /// before the first publish, and a document *clear* publishes `SnapshotId(0)`
    /// (`drive_clear` — no `AcceptPrepared` happened, so there is no worker snapshot
    /// id to address). The frontend only ever adopts a POSITIVE published id, so
    /// gating on `0` would refuse every legitimate first pick.
    ///
    /// The code mirrors the worker's own refusal (`REF_UNRESOLVED`, SCHEMA §7.5) so
    /// the two halves of the gate report the same thing; both surface to the
    /// frontend as `ApiError::OpFailed`.
    /// The id of the last PUBLISHED snapshot, or `None` before the first
    /// publish. A promotion made server-side on the caller's behalf (the
    /// library's mate authoring, WP-H2) addresses this head — it has no older
    /// pick snapshot to be stale against.
    pub fn head_snapshot_id(&self) -> Option<SnapshotId> {
        self.latest_snapshot.as_ref().map(|s| s.id)
    }

    /// Geometry-only hash of the current authored prefix, for read-only export
    /// admission. Metadata edits preserve it; pending geometry edits do not.
    pub(crate) fn export_history_hash(&self) -> onecad_core::regen::HistoryPrefixHash {
        let timeline = &self.regen.timeline;
        onecad_core::regen::history_prefix_hash(&timeline.records()[..timeline.cursor()])
    }

    fn gate_stale_pick(&self, snapshot: SnapshotId) -> Result<(), EngineError> {
        let Some(head) = &self.latest_snapshot else {
            return Ok(());
        };
        if head.id == SnapshotId(0) || head.id == snapshot {
            return Ok(());
        }
        Err(EngineError::OpFailed {
            code: onecad_core::regen::OpFailureCode::RefUnresolved,
            recoverable: true,
            message: format!(
                "pick was taken against snapshot {}; head is {} — re-pick",
                snapshot.0, head.id.0
            ),
            diagnostics: Vec::new(),
        })
    }

    /// The newest promotion-cache generation strictly older than `snapshot`, or
    /// `None` when the cache holds nothing older.
    ///
    /// [`prune_promoted`](Self::prune_promoted) keeps at most two generations, so
    /// this is the single "previous" generation the descriptor-pinned reuse rung in
    /// [`promote_selection`](Self::promote_selection) consults. Derived from the
    /// cache rather than tracked in a field so the two can never disagree.
    fn previous_promotion_generation(&self, snapshot: SnapshotId) -> Option<SnapshotId> {
        self.promoted
            .keys()
            .map(|(s, _, _)| *s)
            .filter(|s| *s < snapshot)
            .max()
    }

    /// Drops promotion-cache entries older than the `{current, previous}` snapshot
    /// generations (VF-M4).
    ///
    /// Two generations is what the descriptor-pinned reuse rung needs and no more:
    /// a promoted-but-unconsumed element older than that re-mints a FRESH id on the
    /// next pick. That is the safe direction — a false negative creates a new sketch
    /// instead of re-entering the wrong one — and it bounds a map that would
    /// otherwise grow once per pick per snapshot for the life of the document.
    /// Drops the whole promotion cache when the publishing epoch differs from the
    /// head's. A restarted (or reset) worker numbers its snapshots from 1 again,
    /// so a bare `(snapshot, body, topoKey)` key from the earlier process can
    /// collide with a different face in the new one and hand its element id
    /// over on an exact-key hit. Durable ids and their evidence are untouched;
    /// only the snapshot-scoped shortcut is retired.
    fn retire_promotions_of_other_epochs(&mut self, publishing: onecad_core::ids::WorkerEpoch) {
        if publishing != self.head_epoch && !self.promoted.is_empty() {
            tracing::debug!(
                entries = self.promoted.len(),
                "promotion cache retired — the worker epoch changed under it"
            );
            self.promoted.clear();
        }
    }

    fn prune_promoted(&mut self, current: SnapshotId, previous: Option<SnapshotId>) {
        self.promoted
            .retain(|(s, _, _), _| *s == current || Some(*s) == previous);
    }

    /// Dry-run ladder resolution for repair dialogs (SCHEMA §7.5 `ResolveRefs`) —
    /// binds nothing.
    ///
    /// The lean `needs-repair` event carries no `ElementRef`, so the repair panel
    /// dry-runs with `refId` ONLY (an empty ref). Such a request is hydrated from the
    /// STORED ref at that op-input slot — the refId grammar `<recordId>.input<k>` the
    /// worker's `PlanExecutor` mints (`<opId>.input<i>`, `opId` = the record uuid) —
    /// so the ladder resolves against the FULL authored evidence (primary + anchor +
    /// intent) instead of an empty ref against an empty body ("No candidates" even when
    /// candidates exist). A request that already carries an `element` is left untouched.
    ///
    /// # Errors
    /// [`EngineError`] on a worker failure.
    pub async fn resolve_refs(
        &self,
        req: ResolveRequest,
    ) -> Result<Vec<RefResolution>, EngineError> {
        self.resolve_refs_with(req, None).await
    }

    /// [`resolve_refs`](Self::resolve_refs) with the `PrepareEdgeOp` seam the SCHEMA
    /// §9 `legacyReferenceFace` answer needs.
    ///
    /// Such an item names an **empty** slot — the Chamfer reference-face pair the
    /// repair is about to CREATE — so there is no stored ref to hydrate and no
    /// ladder to run. Its published `candidates[]` are DISPLAY evidence only: their
    /// TopoKeys are ordinals of the scratch predecessor the halted plan ran on, and
    /// §7.5 forbids promoting an ordinal across snapshots. The candidates are
    /// therefore re-derived LIVE on the echoed head, from the seed edge's
    /// `PrepareEdgeOp` `adjacentFaces`, at a deliberate tie (0.5 / margin 0) — the
    /// user MUST choose.
    ///
    /// `faces` is the same [`FaceBoundaryProjection`] the `prepare_edge_op` command
    /// drives (the app holds it beside the runtime rather than on it). Without it
    /// the item is answered with its reason intact and NO candidates rather than
    /// with the forbidden stale ones.
    ///
    /// # Errors
    /// [`EngineError`] on a worker failure.
    pub async fn resolve_refs_with(
        &self,
        req: ResolveRequest,
        seams: Option<RepairSeams<'_>>,
    ) -> Result<Vec<RefResolution>, EngineError> {
        // Candidate TopoKeys are ordinals into one snapshot. Unlike a generic
        // advisory read, this response can be promoted, so never enumerate a
        // newer head under the caller's older snapshot provenance.
        self.gate_stale_pick(req.snapshot_id)?;
        let snapshot = req.snapshot_id;
        // Order is part of the contract (the caller zips answers to requests), so
        // the locally-answered refs are spliced back at their own index.
        let mut local: Vec<(usize, RefResolution)> = Vec::new();
        let mut forwarded: Vec<(usize, ResolveRef)> = Vec::new();
        for (i, mut r) in req.refs.into_iter().enumerate() {
            if let Some(answer) = self.quarantined_resolution(snapshot, &r)? {
                local.push((i, answer));
                continue;
            }
            // WP-I: the two op-built `PlaceComponent` items are answered LOCALLY
            // and UNCONDITIONALLY — never forwarded, hydrated ref or not.
            // Forwarding one is not merely wasteful, it is WRONG: the ladder
            // resolving cleanly is the item's own premise (what halted is the
            // ORIENTATION the resolved face implies), so the worker answers
            // `autoBind` with no candidates and the panel renders "nothing to
            // choose from" over a repair that is sitting right there. Same
            // reasoning as the `legacyReferenceFace` seed below.
            if let Some(answer) = self.resolve_mate_repair(snapshot, &r.ref_id) {
                local.push((i, answer));
                continue;
            }
            if element_ref_is_empty(&r.element) {
                if let Some(stored) = self.stored_input_ref(&r.ref_id) {
                    r.element = stored;
                } else if let Some(seed) = self.legacy_reference_face_seed(&r.ref_id) {
                    local.push((
                        i,
                        self.resolve_legacy_reference_face(snapshot, &seed, seams)
                            .await?,
                    ));
                    continue;
                }
            }
            forwarded.push((i, r));
        }
        // Nothing answered locally ⇒ exactly the pre-WP-F path, engine answer and
        // all. Only a mixed batch needs re-splicing (and the length check that
        // makes the splice sound).
        // ONECAD-537/543: a ref whose own anchor is not proven fresh is dry-run
        // under the §7.5 edit context.
        if local.is_empty() {
            return self
                .dry_run_refs(snapshot, forwarded.into_iter().map(|(_, r)| r).collect())
                .await;
        }
        let mut out: Vec<Option<RefResolution>> = Vec::new();
        out.resize_with(local.len() + forwarded.len(), || None);
        for (i, resolution) in local {
            out[i] = Some(resolution);
        }
        if !forwarded.is_empty() {
            let indices: Vec<usize> = forwarded.iter().map(|(i, _)| *i).collect();
            let answers = self
                .dry_run_refs(snapshot, forwarded.into_iter().map(|(_, r)| r).collect())
                .await?;
            // The engine answers one resolution per requested ref, validated on the
            // way in; a short/long answer is a protocol break, not a slot to guess at.
            if answers.len() != indices.len() {
                return Err(EngineError::Protocol {
                    message: format!(
                        "ResolveRefs answered {} resolutions for {} refs",
                        answers.len(),
                        indices.len()
                    ),
                });
            }
            for (i, resolution) in indices.into_iter().zip(answers) {
                out[i] = Some(resolution);
            }
        }
        Ok(out.into_iter().flatten().collect())
    }

    /// How many element ids the document persists (`doc.elements`). Tests /
    /// diagnostics: a staged id is not counted until a commit adopts it.
    #[must_use]
    pub fn persisted_element_count(&self) -> usize {
        self.regen.elements.len()
    }

    /// Whether a DI-4 re-bind pass is still owed: this session has not attempted one
    /// and the document carries persisted elements with re-bind evidence.
    ///
    /// Cheap by construction — a map scan, no worker traffic — because the caller is
    /// every published regen.
    #[must_use]
    pub fn has_unbound_persisted_elements(&self) -> bool {
        !self.rebind_attempted
            && self
                .regen
                .elements
                .iter()
                .any(|(_, e)| e.has_rebind_evidence())
    }

    /// Re-bind persisted [`ElementId`]s into a FRESH session's partition (DI-4).
    ///
    /// The worker's element map is minted on demand and dies with the process, so
    /// after a reopen nothing knows which face a persisted id names: an authored
    /// face colour is still in the document, and both frontend paint paths come up
    /// empty because `elementInfo` answers `None`. `BindElementIds` had exactly one
    /// production caller — `promote_selection` — and nothing re-bound at open.
    ///
    /// Each entry that carries evidence is resolved through the SAME §7.5 ladder
    /// every other reference uses, and only an `AutoBind` — the worker's own
    /// confidence gate, score ≥ 0.85 and margin ≥ 0.10 — installs the stored id on
    /// the resolved `TopoKey`. Anything else is left unbound and reported: the
    /// colour stays in the file and goes unpainted, which is the honest outcome.
    /// Binding a best guess here would be the silent wrong-bind (H5-B) this whole
    /// migration exists to eliminate.
    ///
    /// An `Unchanged` result confirms an existing binding only when it echoes the
    /// requested persistent identity. It does not install a new binding.
    /// Returns `(bound, unresolved)` counts. Never fails the open: a worker error
    /// leaves every id unbound, exactly as before this existed — but re-arms the
    /// pass (bounded), since a transport failure is not a ladder answer.
    pub async fn rebind_persisted_elements(&mut self) -> (usize, usize) {
        let Some(ticket) = self.prepare_persisted_rebind() else {
            return (0, 0);
        };
        let result = ticket.drive().await;
        self.adopt_persisted_rebind(result)
    }

    /// Captures the one-shot persisted-id rebind under the document lock.
    /// [`PersistedRebind::drive`] performs all worker IO after the caller releases it.
    pub(crate) fn prepare_persisted_rebind(&mut self) -> Option<PersistedRebind> {
        self.rebind_attempted = true;
        let snapshot = self.head_snapshot_id()?;
        // Only entries with evidence, and only ones the CURRENT head still has a
        // body for — a ref into a body that no longer exists has nothing to
        // enumerate against, and the ladder would just report that back at the cost
        // of a round trip. The skip is still worth a line in the log: a stale
        // colour on a deleted body would otherwise vanish without a trace.
        let mut skipped_missing_body = 0usize;
        let pending: Vec<(ElementId, ElementEntry)> = self
            .regen
            .elements
            .iter()
            .filter(|(_, e)| e.has_rebind_evidence())
            .filter(|(_, e)| {
                let present = self.regen.bodies.contains(e.body);
                if !present {
                    skipped_missing_body += 1;
                }
                present
            })
            .map(|(id, e)| (id.clone(), e.clone()))
            .collect();
        if skipped_missing_body > 0 {
            tracing::debug!(
                target: "onecad_lib::document_runtime",
                skipped = skipped_missing_body,
                "rebind: persisted elements skipped — their body is not in the current head"
            );
        }
        (!pending.is_empty()).then(|| PersistedRebind {
            engine: self.engine.clone(),
            instance: self.instance,
            snapshot,
            epoch: self.head_epoch,
            pending,
        })
    }

    /// Adopts only the bookkeeping from an unlocked persisted-id rebind.
    /// Worker bindings are snapshot-scoped, so a result from a replaced runtime or
    /// superseded head is discarded and the current head gets its own attempt.
    pub(crate) fn adopt_persisted_rebind(
        &mut self,
        result: PersistedRebindResult,
    ) -> (usize, usize) {
        if self.instance != result.instance
            || self.head_snapshot_id() != Some(result.snapshot)
            || self.head_epoch != result.epoch
            || self.fencing.get().1 != result.epoch
            || self.engine.current_epoch() != result.epoch
        {
            self.rebind_attempted = false;
            return (0, 0);
        }
        match result.counts {
            Ok(counts) => {
                self.refused_anchors = result.refused;
                counts
            }
            Err(()) => {
                self.note_rebind_transport_failure();
                (0, result.pending)
            }
        }
    }

    /// The persisted element entries a sketch's projections are sourced from
    /// (WP-P). Only entries the current head still has a body for.
    fn projection_source_entries(&self, sketch: SketchId) -> Vec<(ElementId, ElementEntry)> {
        let Some(sketch) = self.session.document().sketch(sketch) else {
            return Vec::new();
        };
        let mut out: Vec<(ElementId, ElementEntry)> = Vec::new();
        for source in sketch.projections.values() {
            let id = &source.source_element_id;
            if out.iter().any(|(existing, _)| existing == id) {
                continue;
            }
            let Some(entry) = self.regen.elements.get(id) else {
                continue;
            };
            if !entry.has_rebind_evidence() || !self.regen.bodies.contains(entry.body) {
                continue;
            }
            out.push((id.clone(), entry.clone()));
        }
        out
    }

    /// Re-binds the elements a sketch projects from into the CURRENT head's
    /// partition, through the same §7.5 ladder every other reference uses (WP-P).
    ///
    /// **Why this is needed at all.** The worker's element map is minted on
    /// demand and is snapshot-scoped: a `TopoKey` is a 1-based ordinal, so a
    /// regen that renumbers sub-shapes leaves a promoted `ElementId` naming
    /// nothing. Re-projecting from it without this pass answers `absent` for
    /// every source once the source body has been edited even once — which is
    /// exactly when a projection most needs updating.
    ///
    /// **Only an `AutoBind` binds** (score ≥ 0.85, margin ≥ 0.10). Anything else
    /// is left unbound, the re-projection answers `absent`, and the projection is
    /// reported STALE. Binding a best guess here would be the silent wrong-bind
    /// this migration exists to eliminate: the projected geometry would silently
    /// re-cut itself to a different edge.
    ///
    /// Returns `(bound, unresolved)`. A transport failure binds nothing and is
    /// reported as unresolved rather than raised — the caller's next publish
    /// retries.
    ///
    /// The ladder round-trip is WORKER IO, so it is handed out as a ticket rather
    /// than driven here: the caller captures this under the runtime lock, drives
    /// [`rebind_entries_with`](Self::rebind_entries_with) with the lock RELEASED,
    /// and re-locks afterwards (WP-P F7). Nothing in this runtime is mutated by
    /// the drive — the binding lives in the worker's partition — so there is no
    /// state to fence on re-entry.
    ///
    /// `None` when there is no head yet, or nothing to re-bind.
    #[must_use]
    pub fn projection_rebind_ticket(&self, sketch: SketchId) -> Option<ProjectionRebind> {
        let snapshot = self.head_snapshot_id()?;
        let pending = self.projection_source_entries(sketch);
        (!pending.is_empty()).then(|| (self.engine.clone(), snapshot, pending))
    }

    /// Resolves `pending` through the §7.5 ladder against `snapshot` and installs
    /// ONLY the `AutoBind`s. `Err(())` is a transport failure (the ladder never
    /// answered), which the caller distinguishes from "the ladder said no".
    /// Rebinds against an engine handle instead of `&self`, so a caller holding
    /// only a cloned `Arc` can drive the ladder
    /// with the runtime lock released (WP-P F7).
    pub(crate) async fn rebind_entries_with(
        engine: &Arc<dyn GeometryEngine>,
        snapshot: SnapshotId,
        pending: &[(ElementId, ElementEntry)],
    ) -> Result<(usize, usize), ()> {
        Self::rebind_entries_report(engine, snapshot, pending)
            .await
            .map(|report| report.counts())
    }

    async fn rebind_entries_report(
        engine: &Arc<dyn GeometryEngine>,
        snapshot: SnapshotId,
        pending: &[(ElementId, ElementEntry)],
    ) -> Result<RebindReport, ()> {
        let by_entry: std::collections::HashMap<&str, &ElementEntry> = pending
            .iter()
            .map(|(id, entry)| (id.as_str(), entry))
            .collect();
        if by_entry.len() != pending.len()
            || pending.iter().any(|(_, entry)| entry.is_quarantined())
        {
            return Err(());
        }
        // ONECAD-537: a stale anchor resolves only under the §7.5 edit context,
        // in its own request; each reply is validated before anything binds.
        let answers = Self::resolve_rebind_refs(engine, snapshot, pending, &by_entry).await?;
        let resolutions = answers.resolutions;
        let mut refused = refused_anchors::RefusedAnchors {
            unsupported: answers.refused,
            vetoed: Vec::new(),
        };
        let mut bindings = Vec::new();
        let mut unresolved = Vec::new();
        let mut unchanged = 0usize;
        for res in &resolutions {
            let Some(entry) = by_entry.get(res.ref_id.as_str()) else {
                continue;
            };
            match &res.outcome {
                // The dry run leaves `element_id` EMPTY when the element is not in
                // the partition yet — which is every element right after a reopen —
                // so the TopoKey is what carries the answer here.
                ResolveOutcome::AutoBind {
                    topo_key: Some(key),
                    ..
                } => bindings.push(ElementBinding {
                    import_source_identity: entry.import_source_identity.clone(),
                    element_id: ElementId::new(res.ref_id.clone()),
                    topo_key: key.clone(),
                    body: entry.body,
                    kind: entry.kind,
                    anchor: entry.anchor.clone(),
                }),
                ResolveOutcome::Unchanged {
                    element_id: Some(id),
                } if id.as_str() == res.ref_id => unchanged += 1,
                outcome => {
                    let ambiguous = matches!(outcome, ResolveOutcome::NeedsRepair(item)
                        if item.reason == onecad_core::document::repair::RepairReason::Ambiguous);
                    if ambiguous && entry.anchor_stale {
                        refused.vetoed.push(ElementId::new(res.ref_id.clone()));
                    }
                    unresolved.push(res.clone());
                }
            }
        }
        let bound = bindings.len() + unchanged;
        if !bindings.is_empty() {
            if let Err(err) = engine
                .bind_element_ids(BindElementIdsRequest {
                    snapshot_id: snapshot,
                    bindings,
                })
                .await
            {
                tracing::warn!(
                    target: "onecad_lib::document_runtime",
                    error = %err,
                    "rebind: BindElementIds failed; persisted element ids stay unbound"
                );
                return Err(());
            }
        }
        if !unresolved.is_empty() || !refused.unsupported.is_empty() {
            tracing::info!(
                target: "onecad_lib::document_runtime",
                bound,
                unresolved = unresolved.len(),
                refused = refused.unsupported.len(),
                "rebind: some persisted element ids did not resolve confidently and stay unbound"
            );
        }
        Ok(RebindReport {
            bound,
            unresolved,
            refused,
        })
    }

    fn rebind_response_matches(
        resolution: &RefResolution,
        entry: &ElementEntry,
        snapshot: SnapshotId,
        revision: u64,
    ) -> bool {
        if resolution.snapshot_id != snapshot || resolution.revision != revision {
            return false;
        }
        if let ResolveOutcome::NeedsRepair(item) = &resolution.outcome {
            if item.ref_id != resolution.ref_id
                || item
                    .element_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() != resolution.ref_id)
            {
                return false;
            }
        }
        match resolution.body_id {
            Some(body) => body == entry.body,
            None => matches!(&resolution.outcome, ResolveOutcome::NeedsRepair(item)
                if item.reason == onecad_core::document::repair::RepairReason::NoCandidates
                    && item.candidates.is_empty()),
        }
    }

    /// A transport failure re-arms [`rebind_persisted_elements`] for the next
    /// published regen — the ladder never answered, so "attempted" would be a
    /// false terminal — bounded by [`MAX_REBIND_TRANSPORT_FAILURES`] so a
    /// persistently failing worker costs a fixed number of round trips, not one
    /// per publish for the whole session.
    fn note_rebind_transport_failure(&mut self) {
        self.rebind_transport_failures = self.rebind_transport_failures.saturating_add(1);
        if self.rebind_transport_failures < MAX_REBIND_TRANSPORT_FAILURES {
            self.rebind_attempted = false;
        }
    }

    /// The stored ref body's identity is the body used by repair candidate
    /// enumeration. It accompanies the snapshot/revision provenance to the UI.
    ///
    /// A SCHEMA §9 `legacyReferenceFace` item names an EMPTY slot, so it has no
    /// stored ref to read a body off; the record's own operated body answers
    /// instead. Without that fallback the repair panel could not promote the face
    /// the user picks — the whole point of the item.
    #[must_use]
    pub fn repair_candidate_body(&self, ref_id: &str) -> Option<String> {
        if let Some(body) = self
            .stored_input_ref(ref_id)
            .and_then(|reference| reference.primary)
            .map(|primary| primary.body.to_string())
        {
            return Some(body);
        }
        self.record_for_ref_id(ref_id)
            .and_then(|record| self.operated_body(record))
            .map(|body| body.to_string())
    }

    /// The timeline record a repair `refId` (`<recordId>.input<k>`) names.
    fn record_for_ref_id(&self, ref_id: &str) -> Option<&OperationRecord> {
        let (record_id, _) = parse_input_ref_id(ref_id)?;
        self.regen
            .timeline
            .records()
            .iter()
            .find(|r| r.record_id == record_id)
    }

    /// The body a record OPERATES ON — its first declared input body, else its
    /// first output. The same derivation [`needs_repair_items`](Self::needs_repair_items)
    /// hands the repair panel.
    fn operated_body(&self, record: &OperationRecord) -> Option<BodyId> {
        record
            .op
            .derive_inputs()
            .bodies
            .first()
            .copied()
            .or_else(|| record.outputs.first().copied())
    }

    /// Answers a SCHEMA §9 op-built `PlaceComponent` item (`mateAxisReversed` /
    /// `mateSeatOffFace`) from the LAST regen's own published item, with no
    /// worker traffic (kernel-hardening WP-I).
    ///
    /// **Echoing the published candidates is correct here, unlike for
    /// `legacyReferenceFace`.** That item's candidates are ordinals of a
    /// discarded scratch state and its repair PROMOTES the chosen TopoKey, so
    /// they had to be re-derived live. These ones came from the step that just
    /// ran on the published head, and the repair promotes nothing at all:
    /// `RepairMateAxis` carries an AXIS, not an element address. The candidates
    /// exist only so the panel can render the two choices, which is exactly what
    /// their `label`s are for.
    ///
    /// `None` for every other ref — including a mate item whose record has since
    /// been deleted — so the caller falls through to the ladder.
    fn resolve_mate_repair(&self, snapshot: SnapshotId, ref_id: &str) -> Option<RefResolution> {
        use onecad_core::document::repair::RepairReason;
        let item = self
            .regen
            .repair
            .items()
            .iter()
            .find(|item| item.ref_id == ref_id)?;
        if !matches!(
            item.reason,
            RepairReason::MateAxisReversed | RepairReason::MateSeatOffFace
        ) {
            return None;
        }
        let record = self.record_for_ref_id(ref_id)?;
        Some(RefResolution {
            ref_id: ref_id.to_string(),
            outcome: ResolveOutcome::NeedsRepair(item.clone()),
            snapshot_id: snapshot,
            revision: self.projection().revision,
            // The mate's TARGET body — the one the candidate TopoKeys are scoped
            // to — which is `PlaceComponent`'s only declared input body.
            body_id: self.operated_body(record),
        })
    }

    /// The SCHEMA §9 `legacyReferenceFace` item standing at `ref_id`, when the
    /// current repair state holds one for a Chamfer record that still carries a seed
    /// edge id (kernel-hardening WP-F).
    ///
    /// `None` for every other ref — including a legacy item whose record has since
    /// been deleted or type-flipped — so the caller falls through to the ladder.
    fn legacy_reference_face_seed(&self, ref_id: &str) -> Option<LegacyReferenceFaceSeed> {
        let item = self
            .regen
            .repair
            .items()
            .iter()
            .find(|item| item.ref_id == ref_id)?;
        if item.reason != onecad_core::document::repair::RepairReason::LegacyReferenceFace {
            return None;
        }
        let seed_edge = item.seed_edge_id.clone()?;
        let record = self.record_for_ref_id(ref_id)?;
        let Operation::Known(KnownOperation::Chamfer(p)) = &record.op else {
            return None;
        };
        // The seed edge's own slot: `edgeIds[i] == seedEdgeId` ⇒ `<opId>.input<i>`
        // (SCHEMA §7.3 slot order — the edge refs come first). Its typed ref is the
        // evidence the §10 ladder re-binds the edge from.
        let seed_index = p.edge_ids.iter().position(|id| *id == seed_edge)?;
        let seed_edge_ref = p.edges.get(seed_index)?.clone();
        Some(LegacyReferenceFaceSeed {
            ref_id: ref_id.to_string(),
            step_index: item.step_index,
            body: self.operated_body(record)?,
            chain_tangent_edges: p.chain_tangent_edges,
            // The seed edge's own anchor — it sits on the boundary of BOTH adjacent
            // faces, so it is an honest highlight position for either candidate, and
            // it costs no round trip.
            anchor: seed_edge_ref.anchor.clone().or_else(|| item.anchor.clone()),
            seed_edge_ref_id: format!("{}.input{seed_index}", record.record_id),
            seed_edge_ref,
            ui_label: item.ui_label.clone(),
            scoring_version: item.scoring_version,
            seed_edge,
        })
    }

    /// Re-derives a SCHEMA §9 `legacyReferenceFace` item's candidates LIVE on the
    /// echoed head — see [`resolve_refs_with`](Self::resolve_refs_with) for why the
    /// published ones must not be reused.
    async fn resolve_legacy_reference_face(
        &self,
        snapshot: SnapshotId,
        seed: &LegacyReferenceFaceSeed,
        seams: Option<RepairSeams<'_>>,
    ) -> Result<RefResolution, EngineError> {
        use onecad_core::document::repair::{LadderLevel, RepairCandidate, RepairReason};

        let mut candidates: Vec<RepairCandidate> = Vec::new();
        let mut reason = RepairReason::LegacyReferenceFace;
        if let Some(seams) = seams {
            // STAGE 1 — re-bind the SEED EDGE on the head through the §10 ladder.
            // Its id is not addressable here: the halted step never committed, so
            // the binding it resolved on the scratch state died with it and
            // `PrepareEdgeOp{elementId}` answers `REF_UNRESOLVED` (SCHEMA §9,
            // measured 2026-09-04). The record's own stored typed ref IS the
            // evidence the ladder needs, and this is the same dry run every other
            // ref takes.
            let bound = self
                .dry_run_seed_edge(
                    snapshot,
                    seed.body,
                    ResolveRef {
                        ref_id: seed.seed_edge_ref_id.clone(),
                        element: seed.seed_edge_ref.clone(),
                    },
                )
                .await?;
            // Only a CONFIDENT bind yields an address. A seed edge that is itself
            // `NeedsRepair` — or gone — is `no-candidates`: its own repair comes
            // first, and guessing which edge the user meant here would pick the
            // reference face of the wrong contour.
            let address = match bound.first().map(|b| &b.outcome) {
                Some(ResolveOutcome::AutoBind {
                    topo_key: Some(key),
                    ..
                }) => Some(EdgeAddress::TopoKey(key.as_str().to_string())),
                // An `unchanged` outcome — and an `autoBind` the worker echoed no
                // topoKey for — means the stored id still binds, so the id itself
                // is the address (§7.6 accepts either form).
                Some(ResolveOutcome::AutoBind { element_id, .. })
                    if !element_id.as_str().is_empty() =>
                {
                    Some(EdgeAddress::ElementId(element_id.as_str().to_string()))
                }
                Some(ResolveOutcome::Unchanged {
                    element_id: Some(id),
                }) if !id.as_str().is_empty() => {
                    Some(EdgeAddress::ElementId(id.as_str().to_string()))
                }
                _ => None,
            };

            // STAGE 2 — the adjacency handshake on that address.
            let prepared = match &address {
                None => None,
                Some(address) => {
                    let answer = seams
                        .faces
                        .prepare_edge_op(
                            snapshot,
                            wire::EdgeOpMode::Chamfer,
                            &[wire::EdgeOpPick {
                                body: Some(seed.body),
                                address: address.as_wire(),
                            }],
                            seed.chain_tangent_edges,
                        )
                        .await;
                    // A seed edge the head no longer HAS is `no-candidates`, not an
                    // error: `PrepareEdgeOp` reports it as a recoverable
                    // `REF_UNRESOLVED`, and the honest answer to "which faces may I
                    // pick" is "none". Every other engine failure is a real failure.
                    match answer {
                        Ok(prepared) => Some(prepared),
                        Err(EngineError::OpFailed {
                            code: onecad_core::regen::OpFailureCode::RefUnresolved,
                            ..
                        }) => None,
                        Err(other) => return Err(other),
                    }
                }
            };
            // A refusal is a successful answer with an empty closure (§7.6): the
            // seed edge is no longer chamferable, so there is nothing to offer.
            // Same for a closure that does not contain the pick.
            let entry = prepared.as_ref().and_then(|prepared| {
                prepared
                    .refusal
                    .is_none()
                    .then(|| prepared.edges.iter().find(|e| e.picked))
                    .flatten()
            });
            let adjacent = entry
                .and_then(|e| e.adjacent_faces.clone())
                .unwrap_or_default();
            // MEASURE each candidate on the head. The panel highlights a candidate
            // at its `world_pos` and anchors the ref it creates there, so the seed
            // EDGE's anchor is the one point that must NOT be used: it lies on BOTH
            // adjacent faces, so it would highlight the two candidates on top of
            // each other AND anchor the created ref where the anchor rung can never
            // separate them again. The face's own centre is what distinguishes them.
            for key in &adjacent {
                let info = seams
                    .elements
                    .query_element_by_topo_key(snapshot, seed.body, key)
                    .await?;
                // A candidate we cannot measure is DROPPED, never guessed at: an
                // unhighlightable candidate the user cannot tell from its twin is
                // worse than one fewer choice.
                let Some(info) = info else { continue };
                candidates.push(RepairCandidate {
                    topo_key: TopoKey::new(key.clone()),
                    // A deliberate tie: SCHEMA §9 says the user MUST choose, so
                    // neither face may score high enough to auto-bind.
                    score: 0.5,
                    margin: 0.0,
                    world_pos: Vec3::new_unchecked(info.center[0], info.center[1], info.center[2]),
                    summary: face_candidate_summary(&info),
                    label: None,
                    extra: Default::default(),
                });
            }
            if candidates.is_empty() {
                reason = RepairReason::NoCandidates;
            }
        }
        Ok(RefResolution {
            ref_id: seed.ref_id.clone(),
            outcome: ResolveOutcome::NeedsRepair(RepairItem {
                step_index: seed.step_index,
                ref_id: seed.ref_id.clone(),
                element_id: None,
                ladder_failed: LadderLevel::Descriptor,
                reason,
                candidates,
                scoring_version: seed.scoring_version,
                anchor: seed.anchor.clone(),
                ui_label: seed.ui_label.clone(),
                seeded: false,
                ordinal_anchor: None,
                seed_edge_id: Some(seed.seed_edge.clone()),
                resolved_axis: None,
                frozen_axis: None,
                resolved_sidedness: None,
                instance: None,
                source_record_id: None,
                input_index: None,
            }),
            snapshot_id: snapshot,
            revision: self.projection().revision,
            body_id: Some(seed.body),
        })
    }

    /// The STORED [`ElementRef`] at the op-input slot a repair `refId`
    /// (`<recordId>.input<k>`) names, or `None` when the id does not parse, the record
    /// is unknown, or that slot carries no typed element ref. Hydrates a lean
    /// refId-only [`resolve_refs`](Self::resolve_refs) request.
    fn stored_input_ref(&self, ref_id: &str) -> Option<ElementRef> {
        let (record_id, index) = parse_input_ref_id(ref_id)?;
        let record = self
            .regen
            .timeline
            .records()
            .iter()
            .find(|r| r.record_id == record_id)?;
        element_ref_input(&record.op, index).cloned()
    }

    /// The stored op's params as the serde JSON the `EditCommand` `op.params` path
    /// accepts (camelCase; `Scalar` = `{value}`), for a scalar parametric re-edit that
    /// must PRESERVE the op's non-scalar inputs (revolve `axis` / shell `openFaces` /
    /// fillet `edges`) rather than rebuild params from scratch. `None` when the record
    /// is unknown or its op carries no `params` object.
    #[must_use]
    pub fn operation_params(&self, record: RecordId) -> Option<serde_json::Value> {
        let rec = self
            .regen
            .timeline
            .records()
            .iter()
            .find(|r| r.record_id == record)?;
        let mut op = rec.op.clone();
        if let Operation::Known(KnownOperation::FeaturePattern(params)) = &mut op {
            // `sourceOps` is worker-only effective lowering context. Returning it
            // to a re-edit client would let derived payload leak back into stored
            // authoring state on the next whole-params update.
            params.extra.remove("sourceOps");
        }
        let op = serde_json::to_value(&op).ok()?;
        op.get("params").cloned()
    }

    pub(crate) fn operation_authority(&self, record: RecordId) -> Option<&Operation> {
        self.session
            .document()
            .timeline
            .records()
            .iter()
            .find(|candidate| candidate.record_id == record)
            .map(|candidate| &candidate.op)
    }

    /// Stored authoring data for typed hosts, without derived worker-only inputs.
    #[must_use]
    pub fn operation_record(&self, record: RecordId) -> Option<OperationRecord> {
        let mut record = self
            .session
            .document()
            .timeline
            .records()
            .iter()
            .find(|candidate| candidate.record_id == record)?
            .clone();
        if let Operation::Known(KnownOperation::FeaturePattern(params)) = &mut record.op {
            // `sourceOps` is worker-only effective lowering context. Returning it
            // to a re-edit client would let derived payload leak back into stored
            // authoring state on the next whole-params update.
            params.extra.remove("sourceOps");
        }
        Some(record)
    }

    // ── Sketch-flow helpers ──────────────────────────────────────────────────

    /// A CLONE of the named sketch — plane, entities, constraints and the WP-P
    /// provenance map — for authoring commands that must do worker IO with the
    /// runtime lock released.
    ///
    /// # Errors
    /// [`EngineError`] when the sketch does not exist.
    pub fn sketch_snapshot(&self, id: SketchId, verb: &str) -> Result<Sketch, EngineError> {
        self.sketch_or_err(id, verb)
    }

    /// True when a drag gesture is open on `sketch`.
    ///
    /// A projection commit rewrites the sketch body wholesale; landing that under
    /// an open gesture would make `EndGesture` apply solved drag positions onto a
    /// sketch that no longer has the entities it was solving.
    #[must_use]
    pub fn has_active_gesture(&self, sketch: SketchId) -> bool {
        self.active_gesture
            .as_ref()
            .is_some_and(|g| g.sketch_id == sketch)
            || self
                .native_gesture
                .as_ref()
                .is_some_and(|g| g.sketch == sketch)
    }

    fn sketch_or_err(&self, id: SketchId, verb: &str) -> Result<Sketch, EngineError> {
        self.session
            .document()
            .sketch(id)
            .cloned()
            .ok_or_else(|| op_failed(format!("{verb}: unknown sketch {id}")))
    }

    /// Collapses all in-session granular sketch edits into ONE net undoable
    /// command (B1). Consumes the [`SketchSession`] watermark set by
    /// [`enter_sketch`](Self::enter_sketch) and asks the session to squash every
    /// undo step committed since. A crash between enter and finish/cancel leaves
    /// the granular steps (acceptable — no squash without a live watermark).
    ///
    /// Returns what it did to the undo stack — [`cancel_sketch`](Self::cancel_sketch)'s
    /// discard may only revert a [`SessionSquash::NetStep`].
    fn squash_sketch_session(&mut self, sketch_id: SketchId) -> SessionSquash {
        match self.sketch_session.as_ref() {
            // Only the matching session is consumed; a different sketch's open
            // session (a frontend ordering bug) is left intact.
            Some(session) if session.sketch_id == sketch_id => {}
            _ => return SessionSquash::NoSession("the sketch edit session had already closed"),
        }
        let session = self.sketch_session.take().expect("checked Some above");
        if session.history_redo > 0 && session.history_redo == self.session.redo_depth() {
            self.session.clear_redo();
        }
        if !session.history_valid {
            return SessionSquash::Refused("the history boundary changed");
        }
        // Old model steps may roll out without losing any visit edits. If visit
        // edits themselves rolled out, the retained tail cannot prove contiguity
        // over the full entry snapshot, so keep it unchanged.
        let evictions = self.session.evictions();
        if session.evicted_since_enter(evictions) > session.undo_watermark {
            return SessionSquash::Refused("history was trimmed");
        }
        let count = self
            .session
            .undo_depth()
            .saturating_sub(session.retained_watermark(evictions));
        match self
            .session
            .squash_sketch_session(sketch_id, session.prior, count)
        {
            SketchSquashOutcome::NetStep => SessionSquash::NetStep,
            SketchSquashOutcome::Empty | SketchSquashOutcome::NetZero => SessionSquash::NoNetStep,
            SketchSquashOutcome::Refused => {
                SessionSquash::Refused("the session was interleaved with other edits")
            }
        }
    }

    fn record_solve(&mut self, sketch: SketchId, solved: &SketchUpsertDto) {
        if let Some(current) = self.session.document().sketch(sketch) {
            self.sketch_solve.insert(
                sketch,
                sketch_adoption::CachedSketchSolve {
                    dof: solved.dof,
                    status: solved.status,
                    token: sketch_solve_token(current),
                    conflicting: solved.conflicting.clone(),
                    truth: solved.truth.clone(),
                },
            );
        }
    }

    fn next_gesture_id(&mut self) -> u64 {
        self.gesture_seq += 1;
        self.gesture_seq
    }
}

/// A compiled, fenced regen ready to drive **lock-free** (phase 2). Produced by
/// [`DocumentRuntime::begin_regen`] under the lock; [`drive`](PreparedRegen::drive)
/// runs the executor on the cloned scratch with the runtime lock released, so a
/// concurrent edit can advance the fencing tokens and supersede a stale prepare.
pub struct PreparedRegen {
    work: PreparedWork,
    scratch: RegenSession,
    fencing: Arc<FencingCell>,
    publisher: Arc<SnapshotPublisher>,
    /// See [`DocumentRuntime::checkpoint_users`].
    checkpoints_in_use: Arc<()>,
    /// The [`DocumentRuntime::instance`] this regen was compiled against — phase 3
    /// commits only back into that same runtime.
    instance: Uuid,
    expected: (
        onecad_core::ids::DocumentRevision,
        onecad_core::ids::WorkerEpoch,
    ),
    lod: Lod,
    prior: Vec<BodyId>,
    /// The records this regen executes — the scope
    /// [`DocumentRuntime::sync_record_outputs`] is allowed to overwrite (TRUST F1).
    executed: BTreeSet<RecordId>,
    /// Correlation key for the whole phase 1→3 chain; `None` on the CLEAR path
    /// (no plan was compiled, so no job exists — the lane renders `job=clear`).
    job: Option<JobId>,
    /// Short `expectedBaseHash` prefix — the fencing evidence a regen line is read
    /// against. Empty on the CLEAR path (no worker round-trip, no base hash).
    base_hash_prefix: String,
    /// Number of compiled ops (0 on the CLEAR path).
    step_count: usize,
    /// Collects the MESH1 blobs the worker inlined into the `ExecutePlan` terminal.
    /// Drained into the runtime's [`MeshCache`] by
    /// [`finish_regen`](DocumentRuntime::finish_regen) — and ONLY inside the branch
    /// that commits, so a superseded regen's geometry is dropped with the sink.
    /// Always empty on the CLEAR path (no worker round-trip).
    mesh_sink: MeshSink,
    /// How long phase 1 spent compiling this plan (see [`RegenTimings`]).
    planner_ms: u64,
    /// Where the wrapped engine books its worker round trips during phase 2.
    clock: Arc<EngineClock>,
    /// The inclusive last timeline step this plan targets — what a WP-D1
    /// isolation pass must re-plan against (the request's own clamp plus the
    /// §7.3 repair / WP-VE.1 variable ceiling `begin_regen` applied).
    target_step: usize,
    /// What the plan covers, for the per-body anchor evidence (ONECAD-542).
    replay_scope: anchor_staleness::ReplayScope,
    /// The triggering request's `editedFrom` claim (SCHEMA §7.2), kept so an
    /// isolation pass re-plans with the SAME edit context — the geometry is
    /// still post-edit however the base is rebuilt.
    edited_from: Option<usize>,
    /// `Some` iff THIS is the WP-D1 isolation pass, carrying the halted pass's
    /// evidence for the steps this plan deliberately does not execute. Also the
    /// no-recursion flag: a pass that carries one never spawns another.
    isolation: Option<Box<IsolationCarry>>,
}

impl PreparedRegen {
    /// Runtime identity captured under the phase-one document lock.
    #[must_use]
    pub fn runtime_session(&self) -> String {
        self.instance.to_string()
    }
}

/// Evidence from a HALTED regen that the WP-D1 isolation pass cannot reproduce —
/// it excludes the halted record, so the worker returns no row for it.
///
/// Carried through phase 2 and merged into the published state by
/// [`DocumentRuntime::finish_regen`], so the user sees exactly ONE snapshot, one
/// `document-changed` and one regen-finished event: never a flash of the
/// truncated state followed by the isolated one.
#[derive(Debug)]
struct IsolationCarry {
    /// The step the halted pass stopped at.
    halted_step: usize,
    /// That step's state from the halted pass (`Error { .. }` / `NeedsRepair`).
    halted_state: StepState,
    /// The halted pass's terminal reason, republished verbatim: the document did
    /// not complete just because the isolation plan did.
    stopped_reason: StoppedReason,
    /// Steps the isolation plan SKIPS — published `Dirty`. Never
    /// `StepState::Suppressed`, which is user state and which `dto.rs`'s
    /// `feature_status` cannot tell apart from a real suppression.
    excluded_steps: Vec<usize>,
    /// The halted pass's per-step diagnostics for those skipped steps.
    diagnostics: BTreeMap<usize, Vec<onecad_core::regen::Diagnostic>>,
    /// The halted pass's NeedsRepair items for the halted step.
    repair_items: Vec<RepairItem>,
}

/// Renders an optional [`JobId`] for the regen lane: the bare uuid, or `clear` for
/// the worker-less CLEAR publish.
#[derive(Clone, Copy)]
struct JobLabel(Option<JobId>);

impl std::fmt::Display for JobLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(job) => write!(f, "{}", job.0),
            None => f.write_str("clear"),
        }
    }
}

/// Chooses which of the two WP-D1 passes phase 3 commits: the isolation pass IFF
/// it published, else the halted pass that earned the isolation attempt.
///
/// The isolation pass is an OPTIMISTIC extra. A worker that dies, times out or is
/// cancelled inside its window must cost only the isolation benefit — a regression
/// to the pre-WP-D1 truncated publish — never the halted pass's publish as well,
/// which already computed and accepted every pre-halt body. Substituting
/// unconditionally would make a mid-isolation crash strictly WORSE than having no
/// isolation at all.
///
/// A `Superseded` isolation pass falls back safely too: both passes carry the same
/// fencing tuple (`begin_isolation_regen` refuses a moved one), so `finish_regen`
/// re-fences the halted pass and reports `Superseded` itself rather than committing
/// stale geometry.
pub fn adopt_isolated(halted: DrivenRegen, isolated: DrivenRegen) -> DrivenRegen {
    if matches!(isolated.outcome, Outcome::Published(_)) {
        return isolated;
    }
    tracing::warn!(
        outcome = outcome_label(&isolated.outcome),
        "regen: isolation pass did not publish — falling back to the halted pass's own result"
    );
    halted
}

/// The step a published regen HALTED at, or `None` if it completed.
///
/// The lowest step above the snapshot's last valid one whose state is `Error` or
/// `NeedsRepair`. It cannot be confused with a SEEDED `NeedsRepair` gate: a seed
/// makes `begin_regen` compile a plan that stops strictly BELOW it, so a gated
/// step is always above a halt that happened inside the plan, and `min` picks the
/// halt. `validate_terminal` guarantees every step at or below `step_index` is
/// `Ok`, so nothing lower can match.
fn halted_step_of(snap: &ModelSnapshot) -> Option<usize> {
    if matches!(snap.stopped_reason, StoppedReason::Completed) {
        return None;
    }
    snap.step_states
        .iter()
        .filter(|(step, state)| {
            matches!(state, StepState::Error { .. } | StepState::NeedsRepair)
                && snap.step_index.is_none_or(|last| *step > last)
        })
        .map(|(step, _)| *step)
        .min()
}

/// Folds a halted pass's verdict into the isolation pass's result (WP-D1 design
/// point 4), returning the ONE snapshot that gets published.
///
/// The isolation plan excluded the halted record and its unprovable successors,
/// so it produced nothing for them; this is the only place that truth survives.
/// After it: the halted step reads with its halted-pass state, diagnostics and
/// repair items; every excluded step reads `Dirty`; every independent step keeps
/// the isolation pass's own `Valid` and its bodies.
///
/// `id` and `generation` are the isolation pass's and are left alone — the mesh
/// sink about to be seeded is keyed by that generation.
fn merge_isolation(
    carry: &IsolationCarry,
    scratch: &mut RegenSession,
    snap: &Arc<ModelSnapshot>,
) -> Arc<ModelSnapshot> {
    let _ = scratch
        .timeline
        .mark_state(carry.halted_step, carry.halted_state.clone());
    for &step in &carry.excluded_steps {
        // `Dirty`, never `Suppressed`: `dto::feature_status` collapses the two into
        // one frontend status, so a `Suppressed` here would read to the user as a
        // feature THEY turned off.
        if step != carry.halted_step && scratch.timeline.state(step) != Some(&StepState::Suppressed)
        {
            let _ = scratch.timeline.mark_state(step, StepState::Dirty);
        }
    }
    // Unconditionally, empty vector included: the isolation executor already ran
    // `repair.clear_from(0)`, so the halted step's §9 items exist nowhere else. An
    // empty set is a real answer — a `NeedsRepair` halt with no items would
    // otherwise merge to an amber row with no repair panel behind it.
    scratch
        .repair
        .set_step(carry.halted_step, carry.repair_items.clone());

    let mut diagnostics_by_step = snap.diagnostics_by_step.clone();
    for (step, ds) in &carry.diagnostics {
        diagnostics_by_step.insert(*step, ds.clone());
    }
    let diagnostics: Vec<onecad_core::regen::Diagnostic> = diagnostics_by_step
        .values()
        .flatten()
        .take(64)
        .cloned()
        .collect();

    let mut step_states: BTreeMap<usize, StepState> = snap.step_states.iter().cloned().collect();
    for &step in &carry.excluded_steps {
        if let Some(state) = scratch.timeline.state(step) {
            step_states.insert(step, state.clone());
        }
    }

    let mut repair_steps: Vec<usize> = scratch
        .repair
        .items()
        .iter()
        .map(|item| item.step_index)
        .collect();
    repair_steps.sort_unstable();
    repair_steps.dedup();

    Arc::new(ModelSnapshot {
        // The valid LINEAR prefix still ends below the halt, whatever the isolation
        // pass ran above it. This is also the checkpoint guard: `prepare_checkpoint`
        // mints only at `step_index == head_step`, so an isolated head can never
        // overwrite a good acceleration base with one whose stored prefix hash
        // describes ops the geometry does not contain.
        step_index: carry.halted_step.checked_sub(1),
        // The FIRST stop is the document's reason, always — the isolation pass is an
        // addition on top of the halted plan, never a re-diagnosis of it. A second
        // halt inside the isolation pass must not rewrite `needsRepair` into
        // `opFailed`: SCHEMA §8 describes the first op whose input could not be
        // bound, and that op is still this one. The second halt stays fully visible
        // through its own `Error` step state, `failed_steps` and diagnostics.
        stopped_reason: carry.stopped_reason,
        step_states: step_states.into_iter().collect(),
        diagnostics,
        diagnostics_by_step,
        repair_summary: RepairSummary {
            needs_repair_count: scratch.repair.len(),
            steps: repair_steps,
        },
        ..(**snap).clone()
    })
}

/// The first 12 chars of a hash — enough to correlate `begin_regen` ↔ `regen.drive`
/// ↔ the postmortem line without pasting 64 hex chars onto every event.
fn hash_prefix(hash: &str) -> String {
    hash.chars().take(12).collect()
}

/// The `regen:` postmortem contract — emitted on EVERY finish path (published,
/// window-race supersede, failed/cancelled/noop), plus one `warn` per failed step.
/// `finish_regen` is the single funnel for that, so the inline `run_regen` (tests,
/// headless CLI) and the scheduler-driven app path log identically.
fn log_regen_outcome(job: JobLabel, base: &str, steps: usize, report: &RegenReport) {
    tracing::info!(
        job = %job,
        rev = report.revision,
        srcRev = report.source_revision,
        snapshot = report.snapshot_id,
        base = %base,
        steps,
        changed = report.changed.len(),
        removed = report.removed.len(),
        failedSteps = report.failed_steps.len(),
        needsRepair = report.needs_repair.len(),
        "regen: {}",
        report.outcome_str()
    );
    for step in &report.failed_steps {
        tracing::warn!(
            job = %job,
            record = %step.record_id,
            reason = %step.message,
            "regen: FAILED step"
        );
    }
    for diagnostic in report.diagnostics.iter().take(64) {
        tracing::warn!(
            job = %job,
            code = %diagnostic.code,
            stage = diagnostic.stage.as_deref().unwrap_or(""),
            evidence = ?diagnostic.evidence,
            message = %diagnostic.message,
            "regen: diagnostic"
        );
    }
}

/// What a [`PreparedRegen`] actually does in phase 2.
enum PreparedWork {
    /// Drive a compiled plan over the worker (the normal path).
    Plan {
        plan_req: Box<PlanRequest>,
        engine: Box<AdoptingEngine>,
    },
    /// Reset the worker session and publish an empty result with an advanced epoch.
    /// `target` counts the leading steps covered by the clear.
    Clear {
        target: usize,
        document_id: DocumentId,
        engine: Arc<dyn GeometryEngine>,
    },
}

impl PreparedRegen {
    /// Drives the plan to its terminal with the runtime lock **released**. The
    /// executor's [`RevisionGate`](onecad_core::regen::RevisionGate) reads the live
    /// [`FencingCell`], so an edit that lands during worker IO is observed at accept
    /// time (fencing live). Returns the driven result for
    /// [`DocumentRuntime::finish_regen`].
    pub fn drive(self, cancel: CancelToken) -> impl std::future::Future<Output = DrivenRegen> {
        self.drive_with_checkpoint_policy(cancel, false)
    }

    async fn drive_with_checkpoint_policy(
        self,
        cancel: CancelToken,
        require_checkpoint: bool,
    ) -> DrivenRegen {
        let PreparedRegen {
            work,
            mut scratch,
            fencing,
            publisher,
            checkpoints_in_use: _in_use,
            instance,
            mut expected,
            lod,
            prior,
            executed,
            job,
            base_hash_prefix,
            step_count,
            mesh_sink,
            planner_ms,
            clock,
            target_step,
            replay_scope,
            edited_from,
            isolation,
        } = self;
        let base_elements: BTreeSet<ElementId> =
            scratch.elements.iter().map(|(id, _)| id.clone()).collect();
        // The phase-2 span. Everything the executor awaits nests inside it — INCLUDING
        // the `onecad_protocol::frames` tx/rx events, which is the join from a regen to
        // its OCW1 `reqId`s. The forwarded worker-stderr lane does NOT nest (it is a
        // detached per-spawn task); join that one through the frame trace's `reqId`.
        let span = tracing::info_span!(
            "regen.drive",
            job = %JobLabel(job),
            rev = expected.0 .0,
            epoch = expected.1 .0,
            base = %base_hash_prefix,
            steps = step_count,
        );
        let started = std::time::Instant::now();
        let outcome = match work {
            PreparedWork::Plan { plan_req, engine } => {
                let gate = move || fencing.get();
                let base = plan_req
                    .base_checkpoint_artifacts
                    .as_ref()
                    .and_then(|artifacts| artifacts.context.as_ref())
                    .map(|context| context.diagnostics_by_step.clone());
                // The executor deposits the terminal prepare's inline meshes here on a
                // PUBLISH; phase 3 decides whether that publish actually commits.
                let executor = RegenExecutor::new(*engine).with_mesh_sink(mesh_sink.clone());
                let executor = if require_checkpoint {
                    executor.require_checkpoint()
                } else {
                    executor
                };
                let outcome = executor
                    .run(*plan_req, &mut scratch, &gate, &cancel, &publisher)
                    .instrument(span.clone())
                    .await;
                checkpoint_base::with_base_diagnostics(outcome, base)
            }
            PreparedWork::Clear {
                target,
                document_id,
                engine,
            } => {
                match deletion::clear_worker_head(
                    engine.as_ref(),
                    document_id,
                    &fencing,
                    &cancel,
                    &mut expected,
                )
                .await
                {
                    Ok(()) => {
                        span.in_scope(|| drive_clear(&mut scratch, &publisher, &cancel, target))
                    }
                    Err(outcome) => outcome,
                }
            }
        };
        // The phase split (measurement only — see `RegenTimings`). Read AFTER the
        // executor returned, so every worker call this regen made is already booked.
        let timings = RegenTimings {
            planner_ms,
            worker_ms: clock.exec_ns() / 1_000_000,
            mesh_ms: clock.mesh_ns() / 1_000_000,
        };
        span.in_scope(|| {
            tracing::info!(
                outcome = outcome_label(&outcome),
                // Machine timing: the span-close `time.busy` is a unit-suffixed STRING.
                elapsed_ms = started.elapsed().as_millis() as u64,
                planner_ms = timings.planner_ms,
                worker_ms = timings.worker_ms,
                mesh_ms = timings.mesh_ms,
                "regen.drive: done"
            );
        });
        DrivenRegen {
            outcome,
            scratch,
            base_elements,
            prior,
            instance,
            expected,
            lod,
            executed,
            job,
            base_hash_prefix,
            step_count,
            mesh_sink,
            timings,
            target_step,
            replay_scope,
            edited_from,
            isolation,
        }
    }
}

/// The terminal label of a driven [`Outcome`] (the same vocabulary
/// [`RegenReport::outcome_str`] publishes, before a report exists).
fn outcome_label(outcome: &Outcome) -> &'static str {
    match outcome {
        Outcome::Published(_) => "published",
        Outcome::Superseded => "superseded",
        Outcome::EngineFailed(_) => "failed",
        Outcome::Cancelled => "cancelled",
        Outcome::NoOp => "noop",
    }
}

/// Phase 2 for [`PreparedWork::Clear`]: empties the scratch geometry state and
/// publishes a body-less [`ModelSnapshot`] (TRUST F2). No worker call, so a cancel
/// requested before it starts still wins deterministically.
///
/// `step_index` is `None` — the snapshot represents "base only", which also keeps
/// [`DocumentRuntime::take_checkpoint_at_head`] from minting a checkpoint over it. The
/// per-step states are the mirror's own (already `Suppressed` for every suppressed
/// record — [`Timeline::from_records`] derives them from the record flag).
fn drive_clear(
    scratch: &mut RegenSession,
    publisher: &SnapshotPublisher,
    cancel: &CancelToken,
    target: usize,
) -> Outcome {
    if cancel.is_cancelled() {
        return Outcome::Cancelled;
    }
    scratch.bodies = BodyRegistry::new();
    // Rollback hides geometry; it does not delete the user's attached intent.
    scratch.elements.retain_durable();
    scratch.repair.clear();
    let step_states: Vec<(usize, StepState)> = (0..target)
        .filter_map(|s| scratch.timeline.state(s).map(|st| (s, st.clone())))
        .collect();
    let snapshot = publisher.publish(|generation| ModelSnapshot {
        // ResetSession/OpenSession established an empty head in a fresh epoch.
        id: SnapshotId(0),
        generation,
        step_index: None,
        bodies: Vec::new(),
        stopped_reason: onecad_core::regen::StoppedReason::Completed,
        step_states,
        signatures: None,
        diagnostics: Vec::new(),
        diagnostics_by_step: BTreeMap::new(),
        repair_summary: onecad_core::regen::RepairSummary::default(),
        // Nothing executed, so no sketch re-seated. `sync_sketch_placements` is
        // scoped to the plan's own records, so an empty map leaves every sketch's
        // derived frame exactly where the last real regen left it.
        sketch_placement_by_step: BTreeMap::new(),
    });
    Outcome::Published(snapshot)
}

/// The result of driving a [`PreparedRegen`] lock-free (phase 2 → 3 handoff).
pub struct DrivenRegen {
    outcome: Outcome,
    scratch: RegenSession,
    /// The element ids the scratch was seeded with. A live id outside this set
    /// was promoted while the job was out, so the job never saw it.
    base_elements: BTreeSet<ElementId>,
    prior: Vec<BodyId>,
    /// Carried verbatim from [`PreparedRegen::instance`] — the cross-document fence.
    instance: Uuid,
    expected: (
        onecad_core::ids::DocumentRevision,
        onecad_core::ids::WorkerEpoch,
    ),
    lod: Lod,
    executed: BTreeSet<RecordId>,
    /// Correlation fields threaded from [`PreparedRegen`] so phase 3's postmortem
    /// line carries the SAME keys phase 1/2 logged (see [`PreparedRegen`]).
    job: Option<JobId>,
    base_hash_prefix: String,
    step_count: usize,
    /// The inline meshes phase 2 collected — see [`PreparedRegen::mesh_sink`].
    mesh_sink: MeshSink,
    /// The phase-1 + phase-2 wall-clock split, measured by [`PreparedRegen::drive`].
    timings: RegenTimings,
    /// Carried verbatim from [`PreparedRegen`] — see the fields there.
    target_step: usize,
    replay_scope: anchor_staleness::ReplayScope,
    edited_from: Option<usize>,
    isolation: Option<Box<IsolationCarry>>,
}

/// Logs once when an opened container still carries the pre-V2 `checkpoints/` cache.
/// The entries are ignored (checkpoints are in-session acceleration only, SCHEMA §7.7)
/// and the next save drops them, so the container shrinks on its own.
fn log_legacy_checkpoint_cache(loaded: &LoadedContainer) {
    let stale = loaded
        .cache_entries()
        .iter()
        .filter(|e| e.path.starts_with(CHECKPOINTS_DIR))
        .count();
    if stale > 0 {
        tracing::info!(
            "open: {stale} legacy container checkpoint cache entries ignored \
             (in-session-only policy) — shrinks on next save"
        );
    }
}

/// Repopulates the wire split-id interner from a registry's persisted `split_of`
/// entries (the cross-process fix — see [`DocumentRuntime::from_document`]). A body
/// with no split origin is skipped. Idempotent + deterministic (the derived uuid is a
/// pure function of `(opId, k)`).
fn reintern_split_children(bodies: &[onecad_core::document::body::BodyMeta]) {
    for b in bodies {
        if let Some(split) = &b.split_of {
            let derived = crate::worker::wire::intern_split_child(split.op.as_uuid(), split.k);
            debug_assert_eq!(
                derived, b.id,
                "persisted split_of must re-derive the stored BodyId (deterministic)"
            );
        }
    }
}

/// The projection diagnostic `code` for a sketch whose projected geometry no
/// longer matches the model it was projected from (WP-P B4). Rust-minted and
/// projection-only — it never crosses the OCW1 wire, so it adds nothing to the
/// SCHEMA §8 taxonomy the worker speaks.
pub const PROJECTION_STALE_CODE: &str = "PROJECTION_STALE";

/// The diagnostic `code` for the one-time adoption of a component mate's SCHEMA
/// §7.2 `mateResolved` evidence (kernel-hardening WP-I). Rust-minted and
/// projection-only — it never crosses the OCW1 wire, so it adds nothing to the
/// SCHEMA §8 taxonomy the worker speaks.
pub const MATE_AXIS_ADOPTED_CODE: &str = "MATE_AXIS_ADOPTED";

/// A `finish_sketch` failure that may have happened AFTER the sketch's timeline
/// record was committed (the regions call is the one refusable step and it runs
/// last). `committed` is the record outcome the api layer must still forward to
/// the scheduler / projection / autosave even though the call failed; `None` when
/// the failure preceded the commit. `?` from an [`EngineError`] yields `None`.
/// Boxed: `CommandOutcome` is large and clippy's `result_large_err` (1.98) fires
/// on an unboxed `Err` this size.
#[derive(Debug)]
pub struct FinishSketchError {
    pub error: EngineError,
    pub committed: Option<Box<CommandOutcome>>,
}

impl From<EngineError> for FinishSketchError {
    fn from(error: EngineError) -> Self {
        Self {
            error,
            committed: None,
        }
    }
}

impl std::fmt::Display for FinishSketchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

/// One sketch's stale-projection verdict (WP-P B4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionStale {
    /// The sketch the projected entities live in.
    pub sketch: SketchId,
    /// The projected entities whose geometry stopped matching their source.
    pub entities: Vec<EntityId>,
    /// The user-facing reason, merged into the sketch step's diagnostics.
    pub message: String,
}

/// One sketch's §7.5 source re-bind, captured under the runtime lock and driven
/// with it RELEASED (WP-P F7): the engine handle, the head to resolve against,
/// and the persisted entries to put through the ladder. See
/// [`DocumentRuntime::projection_rebind_ticket`].
pub type ProjectionRebind = (
    Arc<dyn GeometryEngine>,
    SnapshotId,
    Vec<(ElementId, ElementEntry)>,
);

/// Persisted element rebind captured under the runtime lock, then driven without it.
pub(crate) struct PersistedRebind {
    engine: Arc<dyn GeometryEngine>,
    instance: Uuid,
    snapshot: SnapshotId,
    epoch: WorkerEpoch,
    pending: Vec<(ElementId, ElementEntry)>,
}

impl PersistedRebind {
    /// Runs the resolution/binding worker round trips without a document guard.
    pub(crate) async fn drive(self) -> PersistedRebindResult {
        let pending = self.pending.len();
        let report =
            DocumentRuntime::rebind_entries_report(&self.engine, self.snapshot, &self.pending)
                .await;
        let counts = report.as_ref().map(RebindReport::counts).map_err(|_| ());
        let (unresolved, refused) = report
            .map(|report| (report.unresolved, report.refused))
            .unwrap_or_default();
        PersistedRebindResult {
            instance: self.instance,
            snapshot: self.snapshot,
            epoch: self.epoch,
            pending,
            counts,
            unresolved,
            refused,
        }
    }
}

/// Result of an unlocked persisted element rebind, fenced on adoption.
pub(crate) struct PersistedRebindResult {
    instance: Uuid,
    snapshot: SnapshotId,
    epoch: WorkerEpoch,
    pending: usize,
    counts: Result<(usize, usize), ()>,
    unresolved: Vec<RefResolution>,
    refused: refused_anchors::RefusedAnchors,
}

struct RebindReport {
    bound: usize,
    unresolved: Vec<RefResolution>,
    /// Stale anchors refused under the §7.5 edit context. The `unsupported` ones
    /// are unresolved without an answer, and never a transport failure
    /// (ONECAD-537); the `vetoed` ones are in `unresolved` as well.
    refused: refused_anchors::RefusedAnchors,
}

impl RebindReport {
    /// `(bound, unresolved)`.
    fn counts(&self) -> (usize, usize) {
        (
            self.bound,
            self.unresolved.len() + self.refused.unsupported.len(),
        )
    }
}

/// One sketch's projection re-check request (WP-P B4).
///
/// Captured under the runtime lock, driven with it RELEASED, then handed back to
/// [`DocumentRuntime::adopt_projection_staleness`], which re-checks the head
/// before writing anything.
#[derive(Debug, Clone)]
pub struct ProjectionProbe {
    /// The sketch being re-checked.
    pub sketch: SketchId,
    /// The head this probe was captured against. The verdict is DROPPED if the
    /// head has moved by the time it comes back.
    pub snapshot: SnapshotId,
    /// The sketch's frozen plane — authoritative for the re-projection, exactly as
    /// it was for the original one.
    pub plane: onecad_core::sketch::SketchPlane,
    /// `(entity, its committed source + hash)` in map order.
    pub sources: Vec<(EntityId, onecad_core::sketch::ProjectedSource)>,
    /// The source-body geometry signatures this probe answers against.
    pub signatures: BTreeMap<BodyId, Signature>,
}

/// The projection diagnostic `code` for a step whose `Scalar` expression cannot
/// be evaluated against the current variable table. Rust-minted and
/// projection-only — it never crosses the OCW1 wire, so it adds nothing to the
/// SCHEMA §8 taxonomy the worker speaks.
pub const EXPR_UNRESOLVED_CODE: &str = "EXPR_UNRESOLVED";

/// The machine-routable refusal reason beside [`EXPR_UNRESOLVED_CODE`], so a UI
/// can distinguish "you typed nonsense" from "that variable is gone" from "those
/// units cannot combine" without parsing English.
#[must_use]
pub fn expr_reason_code(kind: onecad_core::expr::ExprErrorKind) -> &'static str {
    use onecad_core::expr::ExprErrorKind as K;
    match kind {
        K::Parse => "EXPR_PARSE",
        K::UnknownFunction => "EXPR_UNKNOWN_FUNCTION",
        K::Arity => "EXPR_ARITY",
        K::UndefinedVariable => "EXPR_UNDEFINED_VARIABLE",
        K::DimensionMismatch => "EXPR_DIMENSION_MISMATCH",
        K::DivideByZero => "EXPR_DIVIDE_BY_ZERO",
        K::NonFinite => "EXPR_NON_FINITE",
        K::TooLong => "EXPR_TOO_LONG",
        // Also the variable-graph over-long-chain refusal, which is unbounded
        // reference depth by another name.
        K::TooDeep => "EXPR_TOO_DEEP",
        K::Cycle => "EXPR_CYCLE",
    }
}

/// WP-VE.1: reports every step whose `Scalar` expression failed to resolve. A
/// broken variable binding silently reverting to a stale number is exactly the
/// failure mode this pass removes, so it is a WARN on the regen lane, not a
/// debug line.
fn log_unresolved_variables(unresolved: &BTreeMap<usize, UnresolvedVariable>, lane: &str) {
    for item in unresolved.values() {
        tracing::warn!(
            lane,
            step = item.step_index,
            record = %item.record_id,
            expr = %item.expr,
            "regen: variable binding UNRESOLVED — {} (the step will not execute)",
            item.message
        );
    }
}

fn lower_feature_patterns(
    timeline: &mut Timeline,
) -> BTreeMap<usize, onecad_core::regen::feature_pattern::FeaturePatternError> {
    use onecad_core::regen::feature_pattern::FeaturePatternFailureDisposition;

    let applied = timeline.cursor();
    let errors =
        onecad_core::regen::lower_feature_patterns(timeline.effective_records_mut(), applied);
    for (step, error) in &errors {
        let state = match error.disposition {
            FeaturePatternFailureDisposition::InvalidCommand => StepState::Error {
                reason: error.message.clone(),
            },
            FeaturePatternFailureDisposition::NeedsRepair => StepState::NeedsRepair,
        };
        let _ = timeline.mark_state(*step, state);
    }
    errors
}

/// The timeline records left in `StepState::Error` after a regen, as
/// `(recordId, reason)` [`FailedStep`]s — the frontend `failedSteps` correlation
/// source (MODEL-HARDEN finding 1). A published from-0 regen can leave the newly
/// committed op in Error while republishing OTHER bodies; without this the awaiter
/// would read that as a blanket commit success.
fn failed_steps_of(
    timeline: &Timeline,
    diagnostics_by_step: &BTreeMap<usize, Vec<onecad_core::regen::Diagnostic>>,
) -> Vec<FailedStep> {
    timeline
        .records()
        .iter()
        .enumerate()
        .filter_map(|(i, rec)| match timeline.state(i) {
            Some(StepState::Error { reason }) => Some(FailedStep {
                record_id: rec.record_id.to_string(),
                message: reason.clone(),
                diagnostics: diagnostics_by_step
                    .get(&i)
                    .map(|items| items.iter().take(64).cloned().collect())
                    .unwrap_or_default(),
            }),
            _ => None,
        })
        .collect()
}

/// The tree label for an `ImportStep` record: the source basename with its
/// extension dropped, so `bracket.step` reads as `Import bracket` rather than as a
/// path. Falls back to a bare `"Import"` for a nameless source.
fn import_record_name(source_name: &str) -> String {
    let stem = Path::new(source_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if stem.is_empty() {
        "Import".to_string()
    } else {
        format!("Import {stem}")
    }
}

/// The regen mirror's registry **wholesale** with the document's user-authored
/// `name`/`visible` overlaid per id.
///
/// Membership, creation order, the lifecycle `log` and the retired→survivor `aliases`
/// are the regen's — geometry decides which bodies exist, and `resolve`/`merge_winner`
/// read the log and aliases, so they MUST survive the merge (this is why the regen
/// registry is cloned rather than rebuilt from the document rows). Only `name` and
/// `visible` are user intent, and only for a body the regen still carries: the two
/// setters no-op for an unknown id.
fn merge_body_metadata(regen: &BodyRegistry, doc: &BodyRegistry) -> BodyRegistry {
    let mut merged = regen.clone();
    for meta in doc.bodies() {
        merged.set_name(meta.id, meta.name.clone());
        merged.set_visible(meta.id, meta.visible);
        merged.set_color(meta.id, meta.color);
        // Face colors are user intent; overlay them onto the regen mirror so the
        // projection and the saved registry both carry them.
        merged.set_face_colors(meta.id, meta.face_colors.clone());
    }
    merged
}

/// [`merge_body_metadata`] **plus** every document-only row (an id the regen mirror no
/// longer carries), appended verbatim — the registry a SAVE writes (TRUST F4).
///
/// The projection deliberately does NOT use this: membership there is the regen
/// mirror's alone, so a row with no live body never renders as a phantom, mesh-less
/// tree entry. But durability is a different question. Suppress a feature and its body
/// leaves the mirror while the user's `RenameBody` / `SetVisibility` survive only in
/// `document.bodies`; a save that took membership wholesale from the mirror dropped that
/// row on the floor, so re-opening and un-suppressing brought the body back with the
/// re-derived `"Body N"` default and the rename was silently lost. Persisting the row
/// costs one JSON object and is exactly what
/// [`adopt_regen_bodies`](onecad_core::edit::DocumentSession::adopt_regen_bodies) — which
/// is insert-only — needs on reopen to re-overlay the returning body.
fn merge_body_metadata_for_save(regen: &BodyRegistry, doc: &BodyRegistry) -> BodyRegistry {
    let mut merged = merge_body_metadata(regen, doc);
    for meta in doc.bodies() {
        if !merged.contains(meta.id) {
            merged.register(meta.clone());
        }
    }
    merged
}

/// The rows of a loaded `document.bodies` that seed the regen mirror at open: every row
/// EXCEPT those produced by a currently-suppressed record or a removed V2 pattern tail.
///
/// The mirror is seeded from the persisted registry so a reopen renders saved geometry
/// before the first regen. Since a save now also persists the metadata rows of bodies
/// whose feature is suppressed, seeding wholesale would put those back into the mirror —
/// and therefore into the projection — as phantom, mesh-less tree entries until the first
/// regen dropped them again. A suppressed producer means the next regen will not produce
/// the body, so excluding it keeps "no live body ⇒ no tree row" true across save/reopen
/// while the row itself stays in `document.bodies` for its name/visibility.
fn seed_regen_bodies(doc: &Document) -> BodyRegistry {
    let suppressed: HashSet<RecordId> = doc
        .timeline
        .records()
        .iter()
        .filter(|r| r.suppressed)
        .map(|r| r.record_id)
        .collect();
    let active_v2_pattern_children: HashSet<BodyId> = doc
        .timeline
        .records()
        .iter()
        .filter_map(|record| match &record.op {
            Operation::Known(KnownOperation::LinearPattern(params))
                if params.result_policy_version == Some(2)
                    && !params.fuse_result
                    && !record.suppressed =>
            {
                Some(record.outputs.iter().copied())
            }
            Operation::Known(KnownOperation::CircularPattern(params))
                if params.result_policy_version == Some(2)
                    && !params.fuse_result
                    && !record.suppressed =>
            {
                Some(record.outputs.iter().copied())
            }
            _ => None,
        })
        .flatten()
        .collect();
    if suppressed.is_empty() && active_v2_pattern_children.is_empty() {
        return doc.bodies.clone();
    }
    let mut seeded = doc.bodies.clone();
    for meta in doc.bodies.bodies().to_vec() {
        let is_v2_pattern_child = doc.timeline.records().iter().any(|record| {
            if record.record_id != meta.created_by {
                return false;
            }
            match &record.op {
                Operation::Known(KnownOperation::LinearPattern(params)) => {
                    params.result_policy_version == Some(2) && !params.fuse_result
                }
                Operation::Known(KnownOperation::CircularPattern(params)) => {
                    params.result_policy_version == Some(2) && !params.fuse_result
                }
                _ => false,
            }
        });
        if suppressed.contains(&meta.created_by)
            || (is_v2_pattern_child && !active_v2_pattern_children.contains(&meta.id))
        {
            seeded.remove(meta.id);
        }
    }
    seeded
}

/// Per-record-id, the bodies an op CREATED or MODIFIED in the committed regen —
/// derived from the body lifecycle log folded during THIS regen (finding 1). Created
/// (incl. split children `body_<opId>:<k>`, mapped to their derived uuids), Modified
/// (Add/Cut in-place target), Split children and a Merge winner all count; a Deleted
/// parent contributes nothing. Body ids render in the SAME wire form as
/// `document-changed`'s `changedBodies` (`BodyId` Display) so the frontend can match a
/// commit's recordId to a real published body. An op that only deleted a body yields
/// no entry (empty vecs are never inserted).
fn affected_bodies_of(timeline: &Timeline, bodies: &BodyRegistry) -> BTreeMap<String, Vec<String>> {
    produced_bodies_of(timeline, bodies)
        .into_iter()
        .map(|(rec, bs)| (rec.to_string(), bs.iter().map(BodyId::to_string).collect()))
        .collect()
}

/// The typed form of [`affected_bodies_of`]: per [`RecordId`], the bodies that op
/// created or modified in the committed regen, in lifecycle-log order and deduped.
/// Also the `OperationRecord::outputs` source (see
/// [`DocumentRuntime::sync_record_outputs`]).
fn produced_bodies_of(
    timeline: &Timeline,
    bodies: &BodyRegistry,
) -> BTreeMap<RecordId, Vec<BodyId>> {
    let records = timeline.records();
    let mut map: BTreeMap<RecordId, Vec<BodyId>> = BTreeMap::new();
    for entry in bodies.log() {
        let Some(rec) = records.get(entry.step_index) else {
            continue;
        };
        let touched: Vec<BodyId> = match &entry.event {
            BodyLifecycleEvent::Created { body } | BodyLifecycleEvent::Modified { body } => {
                vec![*body]
            }
            BodyLifecycleEvent::Split { children, .. } => children.clone(),
            BodyLifecycleEvent::Merged { winner, .. } => vec![*winner],
            BodyLifecycleEvent::Deleted { .. } => Vec::new(),
        };
        if touched.is_empty() {
            continue;
        }
        let slot = map.entry(rec.record_id).or_default();
        for b in touched {
            if !slot.contains(&b) {
                slot.push(b);
            }
        }
    }
    map
}

/// Stable geometry identity for one sketch projection. Deliberately excludes
/// name, visibility, solver status, and the non-authoritative region cache:
/// changing those must not force a profile refetch. Authoritative ordered
/// geometry and constraints are serde-stable and finite by domain invariant.
fn sketch_geometry_token(sketch: &Sketch) -> String {
    constrained_geometry_token(sketch, sketch.constraints())
}

/// What a cached solve is valid for: the geometry token without expression texts.
/// The solver only ever saw the numbers, so renaming a variable keeps the solve.
fn sketch_solve_token(sketch: &Sketch) -> String {
    let mut constraints = sketch.constraints().to_vec();
    for value in constraints.iter_mut().filter_map(Constraint::value_mut) {
        value.expr = None;
    }
    constrained_geometry_token(sketch, &constraints)
}

fn constrained_geometry_token(sketch: &Sketch, constraints: &[Constraint]) -> String {
    let geometry = (
        "onecad-sketch-geometry-v1",
        &sketch.plane,
        &sketch.attachment,
        sketch.entities(),
        constraints,
    );
    let bytes = serde_json::to_vec(&geometry)
        .expect("validated sketch geometry must serialize deterministically");
    format!("{:x}", Sha256::digest(bytes))
}

/// The host-face identity of a face-attached sketch, for the projection.
///
/// Only the `primary` binding is projected. It was built as the pair the frontend
/// compared a promoted face pick against (SKETCH-ON-FACE W3: double-clicking a face
/// re-entered a sketch already hosted there); that consumer was removed in
/// `1fe0cef`, and today the projection is read for presence and for its `body_id`
/// only — see [`crate::dto::SketchHostFaceDto`] for the seam a new comparing
/// consumer would have to close first. A `HostFace` attachment with no `primary` is
/// a face bound by evidence alone; it has no id to project, so it projects as
/// `None` rather than as a fabricated one.
fn sketch_host_face(sketch: &Sketch) -> Option<SketchHostFaceDto> {
    match &sketch.attachment {
        SketchAttachment::HostFace { face, .. } => {
            face.primary.as_ref().map(|p| SketchHostFaceDto {
                body_id: p.body.to_string(),
                element_id: p.element.to_string(),
            })
        }
        SketchAttachment::World { .. } | SketchAttachment::Datum { .. } => None,
    }
}

/// Renders a [`MeshKey`] as the `"<bodyId>:<lod>:<generation>"` string the
/// frontend `document-changed` payload carries (matches the mock's `mockMeshKey`).
#[must_use]
/// Builds the `Sketch` operation mirroring a sketch's current authoritative
/// content — shared by the finish-time upsert and the open-time backfill so a
/// record minted on either path is identical for the same sketch.
fn sketch_record_op(sketch: &Sketch) -> Operation {
    let (_, entities, constraints) = crate::worker::wire::sketch_wire(sketch);
    Operation::Known(KnownOperation::Sketch(SketchOpParams {
        sketch: sketch.id,
        plane: plane_ref_of(sketch),
        entities: entities.as_array().cloned().unwrap_or_default(),
        constraints: constraints.as_array().cloned().unwrap_or_default(),
        // VF-B5a: stamp the host-face dependency at MINT/REFRESH time — the only
        // moment the record is authored from the live sketch. It is deliberately
        // never derived from the attachment on load (`inputs` sits inside the golden
        // prefix hash and is re-derived on every deserialize, so a backfill would
        // move every legacy document's hash AND bytes); legacy records stay `None`
        // and are gated through the edit layer's attachment bridge instead.
        host_face: sketch.host_face().cloned(),
        extra: Default::default(),
    }))
}

/// Legacy-container backfill. Documents saved before `finish_sketch` minted the
/// sketch's timeline record carry sketches with NO matching `Sketch` record, so
/// the regen planner cannot resolve any modeling op's profile ("profile sketch
/// not found in plan") and EVERY extrude off such a sketch fails at commit
/// (observed: a user document with 20 Extrude records and zero Sketch records).
/// Insert the missing records at the FRONT of the timeline — sketches have no
/// dependencies — preserving the persisted rollback cursor (every pre-existing
/// record shifts by `k`). In-memory only; the next save persists them. Record
/// ids are fresh (never referenced by any other op), and the insertion is
/// fixed-point: a re-saved container already carries the records, so reopening
/// backfills nothing.
fn backfill_missing_sketch_records(doc: &mut Document) {
    let missing: Vec<SketchId> = doc
        .sketches
        .keys()
        .filter(|sid| {
            !doc.timeline.records().iter().any(|r| {
                matches!(&r.op, Operation::Known(KnownOperation::Sketch(p)) if &p.sketch == *sid)
            })
        })
        .copied()
        .collect();
    if missing.is_empty() {
        return;
    }
    tracing::warn!(
        "backfill: minting {} missing Sketch timeline record(s) at open (legacy container)",
        missing.len()
    );
    let shift = missing.len();
    let old_cursor = doc.timeline.cursor();
    let mut records: Vec<OperationRecord> = missing
        .into_iter()
        .map(|sid| {
            let mut op = sketch_record_op(&doc.sketches[&sid]);
            // VF-B5a: these records go in at the FRONT, ahead of every existing op —
            // including whatever produces a host-face sketch's host body. Stamping
            // `host_face` here would author an input edge pointing at a LATER
            // producer (anti-time-travel), so the backfill deliberately drops it.
            // The gate's attachment bridge (`transform_gate_items`) still covers
            // these sketches, and the next `finish_sketch` re-stamps if the record's
            // position allows it.
            if let Operation::Known(KnownOperation::Sketch(p)) = &mut op {
                p.host_face = None;
            }
            OperationRecord::new(RecordId(Uuid::new_v4()), 0, "Sketch", op)
        })
        .collect();
    records.extend_from_slice(doc.timeline.records());
    // `from_records` marks every step Dirty — already the just-loaded state —
    // and places the cursor at the end; restore the persisted applied prefix
    // (shifted past the inserted records).
    let mut timeline = Timeline::from_records(records);
    timeline.set_cursor(old_cursor + shift);
    doc.timeline = timeline;
}

/// The timeline-record plane ref for a sketch's frozen frame. World attachments
/// keep their named kind; host-face / datum frames serialize the resolved
/// custom basis (the frame is frozen with the sketch — MODEL-OPS W2 policy).
fn plane_ref_of(sketch: &Sketch) -> SketchPlaneRef {
    let kind = match &sketch.attachment {
        SketchAttachment::World { plane } => match plane {
            WorldPlane::XY => PlaneKind::Xy,
            WorldPlane::XZ => PlaneKind::Xz,
            WorldPlane::YZ => PlaneKind::Yz,
        },
        _ => PlaneKind::Custom,
    };
    SketchPlaneRef {
        kind,
        origin: sketch.plane.origin,
        x_axis: sketch.plane.x_axis,
        y_axis: sketch.plane.y_axis,
        normal: sketch.plane.normal,
        extra: Default::default(),
    }
}

pub fn mesh_key_string(key: MeshKey) -> String {
    format!("{}:{}:{}", key.body, lod_str(key.lod), key.generation)
}

/// A sketch-flow domain issue as a recoverable [`EngineError`] (the session stays
/// editable) — surfaced to the command as [`ApiError::OpFailed`](crate::error::ApiError).
/// Prefixes an [`EngineError`]'s message with a lane name **without flattening the
/// error**.
///
/// The obvious `op_failed(format!("{lane}: {e}"))` loses everything but the
/// sentence: `op_failed` mints an empty `diagnostics` vector and `Display` skips the
/// field, so every `reasonCode` and every `evidence.entityIds` the worker sent is
/// destroyed one frame after `wire::parse_diagnostics` correctly parsed it. That is
/// exactly what happened on the finish-sketch lane, which is the lane WP-S1's
/// diagnostics exist to serve — a refused profile reached the user as an opaque
/// sentence naming no geometry.
fn prefixed_engine_error(
    lane: &str,
    error: onecad_core::regen::EngineError,
) -> onecad_core::regen::EngineError {
    use onecad_core::regen::EngineError as E;
    match error {
        E::OpFailed {
            code,
            recoverable,
            message,
            diagnostics,
        } => E::OpFailed {
            code,
            recoverable,
            message: format!("{lane}: {message}"),
            diagnostics,
        },
        // The fatal variants carry no structured evidence, so prefixing the
        // sentence is lossless for them.
        E::Crashed { message } => E::Crashed {
            message: format!("{lane}: {message}"),
        },
        E::NotConnected { message } => E::NotConnected {
            message: format!("{lane}: {message}"),
        },
        E::Protocol { message } => E::Protocol {
            message: format!("{lane}: {message}"),
        },
        E::Timeout { message } => E::Timeout {
            message: format!("{lane}: {message}"),
        },
        E::Cancelled => E::Cancelled,
    }
}

fn op_failed(message: impl Into<String>) -> onecad_core::regen::EngineError {
    onecad_core::regen::EngineError::OpFailed {
        code: onecad_core::regen::OpFailureCode::OpFailed,
        recoverable: true,
        message: message.into(),
        diagnostics: Vec::new(),
    }
}

/// Converts a solver `positions` map (point-entity-id string → `[x, y]`) into the
/// typed `(EntityId, Vec2)` pairs [`Sketch::apply_solved_positions`] consumes.
/// Non-uuid keys / non-finite coords are skipped.
fn typed_positions(positions: &BTreeMap<String, [f64; 2]>) -> Vec<(EntityId, Vec2)> {
    positions
        .iter()
        .filter_map(|(k, xy)| {
            let id = EntityId::from_str(k).ok()?;
            let v = Vec2::new(xy[0], xy[1])?; // rejects non-finite
            Some((id, v))
        })
        .collect()
}

/// Typed view of a solver `curves` map — the companion to [`typed_positions`].
/// An unparseable key (not an `EntityId`) is dropped; non-finite MEMBERS are
/// dropped downstream by [`Sketch::apply_solved_curves`], which also clamps the
/// radius.
fn typed_curves(
    curves: &BTreeMap<String, crate::dto::CurveParamsDto>,
) -> Vec<(EntityId, CurveParams)> {
    curves
        .iter()
        .filter_map(|(k, c)| {
            let id = EntityId::from_str(k).ok()?;
            Some((
                id,
                CurveParams {
                    radius: c.radius,
                    start_angle: c.start_angle,
                    end_angle: c.end_angle,
                },
            ))
        })
        .collect()
}

/// The wire kind string for an element (SCHEMA §7.5).
fn kind_str(kind: onecad_core::document::refs::ElementKind) -> &'static str {
    use onecad_core::document::refs::ElementKind;
    match kind {
        ElementKind::Face => "face",
        ElementKind::Edge => "edge",
        ElementKind::Vertex => "vertex",
    }
}

/// Parses a repair `refId` `<recordId>.input<k>` into `(RecordId, index)`. The opId
/// segment is the op's record uuid — the worker's `PlanExecutor` mints
/// `<opId>.input<i>` where `opId` is the `opId` Rust sent (`record_id.to_string()`;
/// `wire::wire_op`). `None` on a shape/parse mismatch (fails soft).
fn parse_input_ref_id(ref_id: &str) -> Option<(RecordId, usize)> {
    let (op, k) = ref_id.rsplit_once(".input")?;
    let record = RecordId::from_str(op).ok()?;
    let index: usize = k.parse().ok()?;
    Some((record, index))
}

/// True iff an [`ElementRef`] carries no evidence — the lean refId-only request shape
/// (an empty ref flattened from a `{refId}`-only body).
fn element_ref_is_empty(r: &ElementRef) -> bool {
    r.primary.is_none() && r.intent.is_none() && r.anchor.is_none()
}

/// The `index`-th topological input [`ElementRef`] of an op, in the SAME order the
/// wire `inputs[]` array carries (mirrors `wire::wire_op_inputs`): fillet/chamfer
/// `edges`, a typed Revolve body-edge axis, Shell open faces, extrude ToFace target faces, and a Hole's host face
/// at slot **1** (slot 0 is the host BODY, which is not an element ref). Ops whose
/// inputs are whole bodies (Boolean / pattern / mirror) expose no typed element ref.
///
/// H9: the Hole arm closes the H5 divergence — `wire_op_inputs` and
/// `element_refs_mut` both cover `HoleParams::face`, so a refId-only
/// `resolve_refs` for a hole face used to come back with NO evidence while the
/// planner lowered the full ref. Pinned by `hole_face_input_hydrates_at_slot_1`.
fn element_ref_input(op: &Operation, index: usize) -> Option<&ElementRef> {
    let Operation::Known(k) = op else {
        return None;
    };
    match k {
        KnownOperation::Revolve(p) => match p.axis.as_ref() {
            Some(onecad_core::document::refs::AxisRef::Element {
                edge_ref: Some(edge_ref),
                ..
            }) if index == 0 => Some(edge_ref),
            _ => None,
        },
        KnownOperation::Fillet(p) => p.edges.get(index),
        // `inputs[0..N)` are the edge refs, then one FACE ref per `referenceFaces`
        // pair — the SCHEMA §7.3 slot table (WP-F). `N` must be the SAME quantity
        // `wire::edge_input_refs` emits, which is `edges.len()` once the typed refs
        // exist and `edge_ids.len()` on a legacy bare-id record; using `edge_ids`
        // unconditionally would misplace every face slot if the two ever diverged.
        KnownOperation::Chamfer(p) => {
            let edge_slots = if p.edges.is_empty() {
                p.edge_ids.len()
            } else {
                p.edges.len()
            };
            match p.edges.get(index) {
                Some(edge) => Some(edge),
                None => index
                    .checked_sub(edge_slots)
                    .and_then(|i| p.reference_face_refs.get(i)),
            }
        }
        KnownOperation::Shell(p) => p.faces.get(index),
        // `inputs[0]` is the host body ref (no element), `inputs[1]` the host face.
        KnownOperation::Hole(p) => (index == 1).then_some(&p.face),
        // Operative faces in stored order, then the `Total` opposite face LAST —
        // the SCHEMA §7.3 normative slot table `wire_op_inputs` lowers.
        KnownOperation::OffsetFace(p) => match p.faces.get(index) {
            Some(f) => Some(f),
            None => (index == p.faces.len())
                .then_some(p.opposite_face.as_ref())
                .flatten(),
        },
        KnownOperation::Extrude(p) => {
            let mut faces: Vec<&ElementRef> = Vec::new();
            if p.mode == ExtrudeMode::ToFace {
                if let Some(f) = &p.target_face {
                    faces.push(f);
                }
            }
            if p.two_directions && p.mode2 == ExtrudeMode::ToFace {
                if let Some(f) = &p.target_face2 {
                    faces.push(f);
                }
            }
            faces.get(index).copied()
        }
        // The (optional) mate target is slot 0, and the only slot — mirrors
        // `wire::wire_op_inputs`'s PlaceComponent arm.
        KnownOperation::PlaceComponent(p) => (index == 0)
            .then(|| p.mate.as_ref().map(|m| &m.target))
            .flatten(),
        _ => None,
    }
}

mod accepted_inputs;
mod anchor_staleness;
mod assembly_budget;
mod automatic_checkpoint;
mod checkpoint_base;
pub mod component_execution;
pub mod deletion;
mod edit_operands;
pub mod edit_preview;
mod face_entry;
mod gestures;
mod import_identity;
pub mod joint_execution;
mod owed_geometry;
mod parameter_repair;
mod quarantined_elements;
mod refused_anchors;
mod staged_elements;
mod timeline_states;
pub use face_entry::FaceEntryTicket;
pub use projection_visit::ProjectionVisit;
pub use staged_elements::StageTicket;
pub(crate) mod native_gestures;
mod ordinal_tripwire;
mod projection_visit;
mod sketch_adoption;
mod sketch_constraints;
mod sketch_history;
mod unsaved;
pub use sketch_constraints::{DrivenSketchConstraints, PreparedSketchConstraints};
pub use unsaved::UnsavedChanges;
pub mod solver_lane;

#[cfg(test)]
pub(crate) mod tests;
