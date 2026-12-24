//! Regeneration: the geometry-engine abstraction, plan compilation, execution,
//! scheduling, snapshots and checkpoints — the heart of the system.
//!
//! Data flow (SCHEMA §7.2 ExecutePlan model):
//!
//! ```text
//!   Timeline ─┐                         ┌─ ModelSnapshot (published via watch)
//!             ├─ RegenPlanner::plan ──▶ RegenPlan ──▶ PlanRequest
//! checkpoints ┘                                           │
//!                                          RegenExecutor::run
//!                                            │  drives GeometryEngine::execute_plan
//!                                            │  folds PlanStepEvents into scratch
//!                                            │  fences (RevisionGate) → accept/discard
//!                                            ▼
//!                                          Outcome { Published | Superseded |
//!                                                    EngineFailed | Cancelled }
//! ```
//!
//! * [`engine`] — the [`GeometryEngine`] async trait + all core-level plan/event
//!   types (transport-agnostic; the app layer maps them to the OCW1 wire).
//! * [`planner`] — the pure [`RegenPlanner`] + the history-prefix hash.
//! * [`executor`] — the [`RegenExecutor`] drive loop (scratch fold, fencing,
//!   cancellation).
//! * [`isolation`] — WP-D1: which records may execute past a halted step, so one
//!   broken feature cannot wipe bodies outside its dependency closure.
//! * [`body_lineage`] — ONECAD-542: per-body evidence that two heads built the
//!   same body, which decides whether a stored anchor is still current.
//! * [`snapshot`] — the immutable [`ModelSnapshot`] + [`SnapshotPublisher`].
//! * [`checkpoint`] — the [`CheckpointStore`] + versioned envelope validation.
//! * [`scheduler`] — the single-in-flight, latest-wins debounce/coalesce/cancel
//!   funnel (R-WP8); engine-agnostic, driving an app-supplied [`RegenDriver`].
//! * [`variables`] — the document-variable substitution pass that turns a
//!   `Scalar`'s `expr` (an arithmetic expression over the variable table, see
//!   [`crate::expr`]) into the number the planner hashes and the worker builds,
//!   on effective copies of the records.
//!
//! ## Test double
//!
//! The scripted `FakeEngine` that backs the golden fixtures lives in the
//! integration-test support module `tests/support/mod.rs` (not in the library),
//! matching this crate's existing `tests/common` pattern: it keeps the test
//! double out of production builds while remaining shared across the
//! `regen_executor` / `regen_planner` integration tests, and it runs under a
//! plain `cargo test` with no feature flag.

pub mod body_lineage;
pub mod checkpoint;
pub mod engine;
pub mod executor;
pub mod feature_pattern;
pub mod isolation;
pub mod planner;
pub mod scheduler;
pub mod snapshot;
pub mod variables;

pub use body_lineage::{body_evidence, BodyEvidence, LineageStep};
pub use checkpoint::{
    CheckpointArtifact, CheckpointArtifacts, CheckpointBudget, CheckpointContext,
    CheckpointEnvelope, CheckpointId, CheckpointMeta, CheckpointRef, CheckpointStore, DriftDetail,
    DriftSignature, InMemoryCheckpointStore, RestoreResult, StoredCheckpoint,
    ARTIFACT_SCHEMA_VERSION,
};
pub use engine::{
    is_resolve_edit_context_refusal, mint_element_ids, resolve_edit_context_unsupported,
    AcceptResult, AcquireRequest, BindElementIdsRequest, BodySelector, Diagnostic, ElementBinding,
    ElementMapDelta, ElementMapEntry, EngineError, Fencing, GeometryEngine, InflightJob,
    MeshHandle, OpFailureCode, OpenSessionRequest, Pick, PlanArtifacts, PlanEvent, PlanPrepared,
    PlanRequest, PlanStepEvent, PlannedOp, PolicyVersions, PreparedMeshRef, RefResolution,
    ResolveOutcome, ResolveRef, ResolveRequest, RestoreRequest, SessionMode, Severity, Signature,
    SketchPlacement, StepResult, StepSignatures, StepStatus, StoppedReason, TessellateRequest,
    TessellateResult, TessellateSpec, WorkerElementEvidence, WorkerHead,
};
pub use executor::{CancelToken, MeshSink, Outcome, RegenExecutor, RegenSession, RevisionGate};
pub use feature_pattern::{
    lower_feature_patterns, FeaturePatternError, FEATURE_PATTERN_MAX_COUNT,
    FEATURE_PATTERN_MIN_COUNT, FEATURE_PATTERN_SEMANTICS_VERSION,
};
pub use isolation::{isolation_scope, IsolationScope};
pub use planner::{
    history_prefix_hash, record_content_hash, HistoryPrefixHash, PlanContext, RegenPlan,
    RegenPlanner, RegenRequest,
};
pub use scheduler::{
    JobKind, RegenDirective, RegenDriver, RegenScheduler, SchedulerConfig, SchedulerHandle,
    SchedulerStatus, CANCEL_GRACE_SECS, PREVIEW_DEBOUNCE_MS,
};
pub use snapshot::{BodySnapshot, Lod, MeshKey, ModelSnapshot, RepairSummary, SnapshotPublisher};
pub use variables::{
    evaluate_expression, is_bare_name, rename_reference, resolve_variable_table,
    substitute_variables, substituted_timeline, validate_op_expressions,
    write_back_resolved_values, UnresolvedVariable, VariableError, MAX_VARIABLE_CHAIN,
};
