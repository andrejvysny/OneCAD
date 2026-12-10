//! Wire translation between the core [`GeometryEngine`] domain types and the
//! OCW1 SCHEMA JSON — the seam the [`WorkerManager`](super::manager::WorkerManager)
//! speaks over [`ProtocolClient`](onecad_protocol::client::ProtocolClient).
//!
//! Pure functions (no async, no IO). They map:
//!
//! * a [`PlanRequest`] → `ExecutePlan.args` (SCHEMA §7.2), each op serialized to
//!   the `{opType, opId, inputs, params, determinism}` wire shape (§7.3);
//! * a streamed `planStep` `event` payload → [`PlanStepEvent`] — the key boundary
//!   is `bodyEvents`/`elementMapDelta` `bodyId` strings **`body_<opId>` →
//!   `BodyId(opId uuid)`** (R-WP10 inherited flag; adoption re-checks
//!   `body.as_uuid() ∈ known_ops` in [`validate_created`](super::validate_created));
//! * a terminal `PlanPrepared` result → [`PlanPrepared`];
//! * lifecycle/accept/head/tessellate args + results.
//!
//! `NeedsRepair` payloads are parsed as **state** (SCHEMA §8/§9) into the step's
//! `needs_repair`, never mapped to an [`EngineError`]. `scoringVersion` rides
//! through verbatim (the `RepairItem` already carries the optional field).

use std::collections::BTreeMap;

use serde_json::{json, Value};
use uuid::Uuid;

use onecad_core::document::body::{BodyHealth, BodyLifecycleEvent};
use onecad_core::document::record::{
    ExtrudeMode, FrozenPlacement, KnownOperation, MateResolved, OffsetDistanceType, Operation,
};
use onecad_core::document::refs::{AnchorIntent, AxisRef, ElementKind, ElementRef};
use onecad_core::document::repair::RepairItem;
use onecad_core::ids::{
    BodyId, DocumentRevision, ElementId, EntityId, JobId, SketchId, SnapshotId, TopoKey,
    WorkerEpoch,
};
use onecad_core::math::{Vec2, Vec3};
use onecad_core::regen::{
    AcceptResult, AcquireRequest, BindElementIdsRequest, BodySelector, CheckpointArtifact,
    CheckpointArtifacts, Diagnostic, ElementMapDelta, ElementMapEntry, EngineError,
    HistoryPrefixHash, Lod, OpFailureCode, OpenSessionRequest, PlanPrepared, PlanRequest,
    PlanStepEvent, PlannedOp, PreparedMeshRef, RefResolution, ResolveOutcome, ResolveRequest,
    RestoreRequest, SessionMode, Severity, Signature, SketchPlacement, StepResult, StepSignatures,
    StepStatus, StoppedReason, TessellateRequest, WorkerElementEvidence, WorkerHead,
};
use onecad_core::sketch::WorldPlane;
use onecad_core::sketch::{
    Constraint, CurvePosition, FaceFrame, ProjectedEntity, ProjectionPayload, Sketch,
    SketchAttachment, SketchEntity, SketchPlane,
};

use onecad_protocol::messages::{BinSection, ErrorCode, ErrorObject};

use crate::dto::{
    BeginGestureDto, CurveParamsDto, DragSolveDto, EntityConstrainedState, EntityStates,
    PreviewTrianglesDto, SketchRegionDto, SketchSolveStatus, SketchUpsertDto,
};

use super::{lod_from_str, lod_str, StepInspection};

#[cfg(test)]
#[path = "wire_import_identity_tests.rs"]
mod import_identity_tests;

#[cfg(test)]
#[path = "wire_loft_tests.rs"]
mod loft_tests;

// ─────────────────────────────────────────────────────────────────────────────
// BodyId ↔ wire (`body_<opId>`)
// ─────────────────────────────────────────────────────────────────────────────

// ── Split-child BodyId representation (M5a, SCHEMA §2 / §14) ──────────────────
//
// A NewBody id is `body_<opId>` and maps 1:1 to `BodyId(opId uuid)`. A boolean SPLIT
// mints `body_<opId>:<k>` (deterministic `k`-ordering; see the worker `ordered_solids`).
// `BodyId` is a `Uuid` newtype, so a `:<k>` child cannot reuse the opId uuid — it maps
// to a **deterministic derived uuid** `uuid5(SPLIT_NS, "<opId>:<k>")` (pure function ⇒
// replay-stable + persistence-stable: the doc stores the derived uuid, a from-0 replay
// re-mints the SAME id). Because that uuid5 is one-way, `body_id_wire` cannot rebuild
// the `body_<opId>:<k>` string from the uuid alone; the [`split_interner`] records
// `derived → "body_<opId>:<k>"` at [`parse_body_id`] time (the worker ALWAYS mints a
// child, so Rust parses it, BEFORE Rust ever renders it back over the wire — tessellate,
// export, a downstream op input). The interner is a bounded, append-only, deterministic
// map (identical strings ⇒ identical uuids ⇒ identical strings), so it is self-healing
// across reopen and cannot be cross-contaminated between documents/tests.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};

use onecad_core::document::body::split_child_uuid;

/// `derived split-child BodyId uuid → its "body_<opId>:<k>" wire string`. See the
/// section header for why the reverse map is needed + why it is sound. Repopulated
/// on document open / checkpoint restore from the persisted `BodyMeta.split_of`
/// ([`intern_split_child`]) so a downstream reference to a child renders correctly in
/// a **fresh process** — before the plan compiles, when nothing has been parsed yet.
fn split_interner() -> &'static RwLock<HashMap<Uuid, String>> {
    static INTERNER: OnceLock<RwLock<HashMap<Uuid, String>>> = OnceLock::new();
    INTERNER.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Interns split child `k` of op `op`: computes the deterministic derived uuid
/// (core [`split_child_uuid`]) and records `derived → "body_<op>:<k>"` so
/// [`body_id_wire`] renders the exact form the worker keys its BodyStore by. Returns
/// the child [`BodyId`]. Called at document open / checkpoint restore from the
/// persisted `split_of` so the interner is warm before any plan compiles (the
/// cross-process fix).
pub fn intern_split_child(op: Uuid, k: usize) -> BodyId {
    let derived = split_child_uuid(op, k);
    if let Ok(mut map) = split_interner().write() {
        map.insert(derived, format!("body_{op}:{k}"));
    }
    BodyId(derived)
}

/// Clears the split-id interner — TEST SUPPORT ONLY (simulates a fresh process so a
/// test can prove the persisted-`split_of` re-intern path, not a warm interner).
#[doc(hidden)]
pub fn clear_split_interner_for_test() {
    if let Ok(mut map) = split_interner().write() {
        map.clear();
    }
}

/// The interned `body_<opId>:<k>` wire string for a split-child [`BodyId`], if it is
/// one (i.e. it was produced by [`parse_body_id`]). `None` for a plain `body_<opId>`.
#[must_use]
pub fn split_wire(body: BodyId) -> Option<String> {
    split_interner().read().ok()?.get(&body.0).cloned()
}

/// The `(opId, ordinal)` a split-child [`BodyId`] was derived from, if it is one.
/// Used by adoption ([`validate_created`](super::validate_created)) to re-check the
/// opId against the plan + the `k`-contiguity.
#[must_use]
pub fn split_parts(body: BodyId) -> Option<(Uuid, usize)> {
    let s = split_wire(body)?;
    let rest = s.strip_prefix("body_")?;
    let (op, k) = rest.split_once(':')?;
    Some((Uuid::parse_str(op).ok()?, k.parse().ok()?))
}

/// The wire form of a [`BodyId`]: `body_<opId>:<k>` for a split child (from the
/// interner), else `body_<uuid>` (SCHEMA §2 — a NewBody id is `body_<opId>`, the
/// `opId` being the Rust-minted record-id uuid).
#[must_use]
pub fn body_id_wire(body: BodyId) -> String {
    if let Some(s) = split_wire(body) {
        return s;
    }
    format!("body_{}", body.0)
}

/// Parses a worker `body_<opId>` (or split `body_<opId>:<k>`) string back to a core
/// [`BodyId`] (SCHEMA §2, D1). A plain id maps to `BodyId(opId uuid)`; a split child
/// maps to the deterministic derived uuid [`split_child_uuid`] and INTERNS the reverse
/// mapping so [`body_id_wire`] can rebuild the exact `body_<opId>:<k>` string.
///
/// # Errors
/// A human reason on a missing prefix, a non-uuid opId, or a non-integer ordinal.
pub fn parse_body_id(s: &str) -> Result<BodyId, String> {
    let op = s
        .strip_prefix("body_")
        .ok_or_else(|| format!("bodyId {s:?} missing 'body_' prefix (D1)"))?;
    if let Some((op_str, k_str)) = op.split_once(':') {
        let op_uuid = Uuid::parse_str(op_str)
            .map_err(|e| format!("split-child bodyId {s:?} opId is not a uuid: {e}"))?;
        let k: usize = k_str
            .parse()
            .map_err(|e| format!("split-child bodyId {s:?} ordinal is not an integer: {e}"))?;
        // Interns the CANONICAL reconstruction so `body_id_wire` always emits the exact
        // form the worker keys its BodyStore by (lowercase uuid + ordinal).
        return Ok(intern_split_child(op_uuid, k));
    }
    Uuid::parse_str(op)
        .map(BodyId)
        .map_err(|e| format!("bodyId {s:?} opId is not a uuid: {e}"))
}

/// The wire `jobId` (SCHEMA §2 `u64`) for a core [`JobId`].
///
/// **Collision-safety invariant:** a `JobId` is minted from a strictly-monotonic
/// per-document `u64` counter via `Uuid::from_u128(u128::from(counter))` (see
/// `DocumentRuntime::next_job_id`), so the uuid's full 128-bit value equals the
/// counter and always fits in the low 64 bits. Truncating to `u64` here is
/// therefore lossless and collision-free per connection — two distinct jobs never
/// map to the same wire id. The `debug_assert` pins that invariant at the
/// truncation site: a `JobId` with any high bits set would be a mis-minted id.
#[must_use]
pub fn job_id_wire(job: JobId) -> u64 {
    debug_assert_eq!(
        job.0.as_u128() >> 64,
        0,
        "JobId must be minted from a monotonic u64 counter (no high bits) so the wire \
         truncation is collision-free"
    );
    job.0.as_u128() as u64
}

// ─────────────────────────────────────────────────────────────────────────────
// ExecutePlan args (SCHEMA §7.2 / §7.3)
// ─────────────────────────────────────────────────────────────────────────────

/// Builds the `ExecutePlan.args` for a fenced [`PlanRequest`] (SCHEMA §7.2).
#[must_use]
pub fn execute_plan_args(req: &PlanRequest) -> Value {
    let ops: Vec<Value> = req.ops.iter().map(wire_op).collect();
    let prefix: Vec<Value> = req
        .prefix_hashes
        .iter()
        .map(|h| Value::String(h.as_str().to_string()))
        .collect();
    let mut args = json!({
        "jobId": job_id_wire(req.job_id),
        "documentRevision": req.document_revision.0,
        "workerEpoch": req.worker_epoch.0,
        "expectedBaseHash": req.expected_base_hash.as_str(),
        "prefixHashes": prefix,
        "policyVersions": {
            "quantizationVersion": req.policy_versions.quantization,
            "solverPolicyVersion": req.policy_versions.solver_policy,
            "descriptorVersion": req.policy_versions.descriptor,
            "resolverVersion": req.policy_versions.resolver,
            "signatureVersion": req.policy_versions.signature,
        },
        "targetStep": req.target_step,
        "ops": ops,
    });
    if let Some(cp) = &req.base_checkpoint {
        args["baseCheckpoint"] =
            json!({ "stepIndex": cp.step_index, "checkpointId": cp.checkpoint_id.as_str() });
    }
    // OPTIONAL `editedFrom` (SCHEMA §7.2). OMITTED when there is no edit context —
    // absence is "no claim", and a `null` would be a claim of a different kind.
    if let Some(edited_from) = req.edited_from {
        args["editedFrom"] = json!(edited_from);
    }
    // OPTIONAL `checkpointFallbackReplay` (SCHEMA §7.2), same omission rule: the
    // key appears ONLY when true, so an ordinary plan is byte-identical to what it
    // was before this field existed and `false` never has to be spelled out.
    if req.checkpoint_fallback_replay {
        args["checkpointFallbackReplay"] = json!(true);
    }
    if let Some(t) = &req.artifacts.tessellate {
        args["artifacts"] =
            json!({ "tessellate": { "lod": lod_str(t.lod), "includeEdges": t.include_edges } });
    }
    args
}

/// One op in `ExecutePlan.ops` (SCHEMA §7.3): `{opType, opId, inputs, params,
/// determinism}`. `opType`/`params` come from the typed [`Operation`] (same split
/// the planner hashes over); `inputs`/`determinism` serialize their core structs.
///
/// `params` is rendered through [`to_wire_body_form`] so every body-bearing field
/// (`targetBodyId`/`toolBodyId`/`axis.bodyId`/…) crosses the wire in the worker's
/// `body_<uuid>` form: the core serde emits a [`BodyId`] transparently as a bare
/// uuid, but the worker keys its `BodyStore` by `body_<opId>`, so a bare uuid would
/// never resolve (REF_UNRESOLVED / "target body not found").
fn wire_op(op: &PlannedOp) -> Value {
    let mut wire = lower_operation(&op.operation, &op.inputs, &op.record_id.to_string());
    wire["stepIndex"] = json!(op.step_index);
    wire["determinism"] = serde_json::to_value(&op.determinism).unwrap_or(Value::Null);
    wire
}

/// Canonical worker operation for drag preview.
///
/// Preview and ExecutePlan MUST lower the typed core [`Operation`] through this
/// same path. In particular, this lifts `profile` to flat `sketchId`/`regionId`,
/// rewrites every body-bearing UUID to `body_<uuid>`, and derives the same
/// semantic `inputs[]` a committed operation carries.
#[must_use]
pub fn preview_wire_op(operation: &Operation, op_id: &str) -> Value {
    lower_operation(operation, &operation.derive_inputs(), op_id)
}

/// Shared typed-operation lowering used by both ExecutePlan and PreviewOp.
fn lower_operation(
    operation: &Operation,
    inputs: &onecad_core::document::record::OperationInputs,
    op_id: &str,
) -> Value {
    let (op_type, mut params) = split_operation(operation, wire_form(operation));
    stamp_sketch_frame_transport_version(operation, &mut params);
    strip_chamfer_reference_face_refs(operation, &mut params);
    lower_feature_pattern_sources(operation, &mut params);
    to_wire_body_form(&mut params);
    lift_profile_to_params(&mut params);
    inject_import_path(operation, &mut params);
    json!({
        "opType": op_type,
        "opId": op_id,
        "inputs": wire_op_inputs(operation, inputs),
        "params": params,
    })
}

/// Convert the core-only effective `sourceOps` templates into the exact same
/// worker form as top-level operations. The persisted FeaturePattern never owns
/// this field; `regen::lower_feature_patterns` overwrites any untrusted extra
/// value before a plan reaches this layer.
fn lower_feature_pattern_sources(operation: &Operation, params: &mut Value) {
    if !matches!(
        operation,
        Operation::Known(KnownOperation::FeaturePattern(_))
    ) {
        return;
    }
    let Some(params_map) = params.as_object_mut() else {
        return;
    };
    let Some(mut source_ops) = params_map
        .remove("sourceOps")
        .and_then(|value| value.as_array().cloned())
    else {
        return;
    };
    let mut valid = true;
    for source in &mut source_ops {
        let Some(map) = source.as_object() else {
            valid = false;
            break;
        };
        let source_id = map
            .get("sourceRecordId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let op_type = map.get("opType").cloned().unwrap_or(Value::Null);
        let source_params = map.get("params").cloned().unwrap_or_else(|| json!({}));
        let determinism = map.get("determinism").cloned().unwrap_or_else(|| json!({}));
        let Ok(source_operation) = serde_json::from_value::<Operation>(json!({
            "opType": op_type,
            "params": source_params,
        })) else {
            valid = false;
            break;
        };
        if matches!(
            source_operation,
            Operation::Known(KnownOperation::FeaturePattern(_))
        ) {
            valid = false;
            break;
        }
        let mut inputs = source_operation.derive_inputs();
        let Some(stored_inputs) = map.get("inputs").cloned().and_then(|value| {
            serde_json::from_value::<onecad_core::document::record::OperationInputs>(value).ok()
        }) else {
            valid = false;
            break;
        };
        for id in stored_inputs.records {
            if !inputs.records.contains(&id) {
                inputs.records.push(id);
            }
        }
        for id in stored_inputs.bodies {
            if !inputs.bodies.contains(&id) {
                inputs.bodies.push(id);
            }
        }
        for id in stored_inputs.sketches {
            if !inputs.sketches.contains(&id) {
                inputs.sketches.push(id);
            }
        }
        for id in stored_inputs.elements {
            if !inputs.elements.contains(&id) {
                inputs.elements.push(id);
            }
        }
        let lowered = lower_operation(&source_operation, &inputs, &source_id);
        *source = json!({
            "sourceRecordId": source_id,
            "opType": lowered.get("opType").cloned().unwrap_or(Value::Null),
            "inputs": lowered.get("inputs").cloned().unwrap_or_else(|| json!([])),
            "params": lowered.get("params").cloned().unwrap_or_else(|| json!({})),
            "determinism": determinism,
        });
    }
    if valid {
        params_map.insert("sourceOps".into(), Value::Array(source_ops));
    }
}

#[cfg(test)]
mod feature_pattern_wire_tests {
    use super::*;

    #[test]
    fn preserves_template_only_legacy_body_for_edge_ref_lowering() {
        let source = "00000000-0000-0000-0000-000000000001";
        let body = "00000000-0000-0000-0000-000000000002";
        let operation: Operation = serde_json::from_value(json!({
            "opType":"FeaturePattern", "params": {
                "sourceRecordIds":[source],
                "layout":{"kind":"Linear","direction":[1.0,0.0,0.0],"spacing":{"value":2.0}},
                "count":2,"semanticsVersion":1,
                "sourceOps":[{"sourceRecordId":source,"opType":"Fillet",
                    "params":{"radius":{"value":1.0},"edgeIds":["legacy-edge"]},
                    "inputs":{"bodies":[body],"sketches":[],"elements":["legacy-edge"]},"determinism":{}}]
            }
        }))
        .unwrap();
        let wire = preview_wire_op(&operation, "00000000-0000-0000-0000-000000000003");
        assert_eq!(
            wire["params"]["sourceOps"][0]["inputs"][0]["primary"]["bodyId"],
            format!("body_{body}")
        );
        assert_eq!(
            wire["params"]["sourceOps"][0]["inputs"][0]["primary"]["elementId"],
            "legacy-edge"
        );
    }
}

fn split_operation(operation: &Operation, op_val: Value) -> (Value, Value) {
    match operation {
        Operation::Known(_) => (
            op_val.get("opType").cloned().unwrap_or(Value::Null),
            op_val.get("params").cloned().unwrap_or(Value::Null),
        ),
        Operation::Opaque(_) => {
            let mut obj = op_val.as_object().cloned().unwrap_or_default();
            let op_type = obj.remove("opType").unwrap_or(Value::Null);
            (op_type, Value::Object(obj))
        }
    }
}

/// The operation as it is SERIALIZED for the wire: a Known op with every
/// registered `Scalar`'s `expr` cleared, an Opaque frozen node verbatim.
///
/// The worker has no expression engine and no variable table — an `expr` string
/// is Rust-side authoring, and the number beside it is the whole of the geometry
/// contract. The records reaching here are the substitution pass's EFFECTIVE
/// COPIES, so `value` is already what the expression evaluates to.
///
/// This is the SAME strip the planner's canonical form applies
/// (`onecad_core::regen::planner::op_type_and_params`), and applying it in both
/// places is what keeps the hash a description of the bytes the worker actually
/// receives. (Rust remains the sole hash authority — the planner hashes the CORE
/// params under this same rule, so the omission cannot move a hash.)
fn wire_form(operation: &Operation) -> Value {
    match operation {
        Operation::Known(known) => {
            let mut stripped = known.clone();
            stripped.clear_scalar_exprs();
            serde_json::to_value(Operation::Known(stripped)).unwrap_or(Value::Null)
        }
        Operation::Opaque(_) => serde_json::to_value(operation).unwrap_or(Value::Null),
    }
}

/// Stamps SCHEMA §7.3 `frameTransportVersion` onto a `Sketch` op that carries a
/// `hostFace` (UX-2026-09-14 WP-1).
///
/// **`hostFace` now CROSSES the wire.** Until WP-1 this function was
/// `strip_sketch_host_face`: `SketchOpParams::host_face` was a core-only
/// dependency field (it let `derive_inputs` declare the edge and the §7.3
/// `TransformBody` edit-safety gate see it) and the SCHEMA said the attachment
/// never reached the worker, so the lowering dropped it. The worker now RESOLVES
/// it at the `Sketch` step and re-seats the sketch onto the face it names, so
/// dropping it would restore exactly the B1 defect — a sketch left behind at a
/// stale plane, cutting at the wrong depth with no diagnostic. The 2026-09-15 §14
/// entry records the reversal; `hostFace` stays OUT of the wire `inputs[]` array
/// (the `mate.target` rule), which is what `wire_op_inputs` already does.
///
/// The version names the transport policy the producer authored against so an
/// older worker refuses by name rather than re-seating under a different rule
/// (§13). Absent for world/datum sketches and every legacy record, so their plan
/// frames stay byte-identical. Rust remains the sole hash authority: the planner
/// hashes the CORE params, so a wire-only key cannot move a hash.
fn stamp_sketch_frame_transport_version(operation: &Operation, params: &mut Value) {
    let Operation::Known(KnownOperation::Sketch(sketch)) = operation else {
        return;
    };
    if sketch.host_face.is_none() {
        return;
    }
    if let Some(map) = params.as_object_mut() {
        // DEFAULT, never overwrite. A record authored against a LATER policy carries
        // its own `frameTransportVersion` through `SketchOpParams::extra` (unknown
        // keys round-trip verbatim), and stamping ours over it would hand the worker
        // a version the producer never authored — the §13 refusal this field exists
        // for could then never fire, and the sketch would be re-seated under a rule
        // nobody asked for.
        map.entry("frameTransportVersion")
            .or_insert_with(|| Value::from(SKETCH_FRAME_TRANSPORT_VERSION));
    }
}

/// SCHEMA §7.3 `Sketch.frameTransportVersion` — the plane re-seating policy this
/// build authors against (`docs/design/astra/sketch-host-face-transport.md`).
const SKETCH_FRAME_TRANSPORT_VERSION: u64 = 1;

/// Drops the document-only `referenceFaceRefs` key from `Chamfer` op params
/// (SCHEMA §7.3, kernel-hardening WP-F).
///
/// Same shape as [`strip_sketch_host_face`]: the RECORD keeps the typed
/// [`ElementRef`]s beside the bare `{edgeId, faceId}` pairs (the dual-field
/// discipline every other typed slot uses), but §7.3 gives the wire exactly ONE
/// channel for that evidence — `inputs[N + i]`, lowered by
/// [`wire_op_inputs`] — and `params.referenceFaces` carries only the bare ids.
/// Emitting the typed refs inside `params` too would put a second, unread copy of
/// the same evidence in every plan frame. Rust remains the sole hash authority:
/// the planner hashes the CORE params, so this omission cannot move a hash.
fn strip_chamfer_reference_face_refs(operation: &Operation, params: &mut Value) {
    if !matches!(operation, Operation::Known(KnownOperation::Chamfer(_))) {
        return;
    }
    if let Some(map) = params.as_object_mut() {
        map.remove("referenceFaceRefs");
    }
}

/// Lifts the Rust-core `profile` (`{sketchId, regionId, regionIdentityVersion?}`)
/// to **top-level** `params.sketchId` + `params.regionId` + optional version and drops the `profile`
/// wrapper (SCHEMA §7.3 carries no `profile`).
///
/// The worker reads the profile source there: `ExtrudeOp`/`RevolveOp` `find_sketch`
/// selects the sketch by `params.sketchId` (else `last_sketch_id`), and
/// `build_profile_face` selects the region by matching `params.regionId` against each
/// detected region's normative FNV id (SCHEMA §7.4). This is what closes the
/// multi-region / multi-sketch profile-binding gap (M2 flag `last_sketch_id` +
/// first-region fallback): a non-empty `regionId` now picks a specific region; an
/// empty/absent one keeps the first-region fallback. Ops without a `profile` object
/// are untouched.
///
/// **Sweep note:** this also fires on a `Sweep` op's `profile` (it has the same
/// `SketchRegionRef` shape). Its bounded worker handler reads the lifted
/// `params.sketchId`/`params.regionId`, requires identity version 2 or 3, and
/// refuses legacy first-region lookup. It never consumes nested `params.profile`.
fn lift_profile_to_params(params: &mut Value) {
    let Some(map) = params.as_object_mut() else {
        return;
    };
    let Some(profile) = map.remove("profile") else {
        return;
    };
    let Some(pobj) = profile.as_object() else {
        return;
    };
    if let Some(sid) = pobj.get("sketchId") {
        map.insert("sketchId".into(), sid.clone());
    }
    // Only forward a non-empty regionId — an empty one keeps the worker's
    // first-region fallback (backward compat with placeholder/legacy region ids).
    if let Some(rid) = pobj
        .get("regionId")
        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        map.insert("regionId".into(), rid.clone());
    }
    if let Some(version) = pobj.get("regionIdentityVersion") {
        map.insert("regionIdentityVersion".into(), version.clone());
    }
    // SCHEMA §7.3 "Region anchor": forwarded VERBATIM as the `[u, v]` array the
    // core stores. The worker consults it only after the exact `regionId` misses;
    // absent here means the worker keeps the plain stale-id refusal.
    if let Some(anchor) = pobj.get("regionAnchor") {
        map.insert("regionAnchor".into(), anchor.clone());
    }
}

/// Injects the **wire-only, NON-hashed** `params.path` an `ImportStep` op needs
/// (SCHEMA §7.3 / §7.8): the core params are a content-address POINTER
/// (`sourceSha256`), and Rust materializes the blob to a temp file the worker reads.
///
/// The path is resolved from the process-wide
/// [`import path registry`](crate::imports) that
/// [`DocumentRuntime`](crate::document_runtime::DocumentRuntime) populates when it
/// materializes a document's import blobs. It is deliberately absent from
/// [`ImportStepParams`](onecad_core::document::record::ImportStepParams) — the
/// planner hashes the CORE params, so two lowerings of the same record under
/// different temp roots produce the same
/// [`history_prefix_hash`](onecad_core::regen::planner::history_prefix_hash) and
/// different wire JSON. An absolute path in the hash would make every document
/// machine-specific.
///
/// **A missing blob lowers an EMPTY path on purpose.** The worker then fails that
/// one step with `OP_FAILED` ("no source path supplied"), which is a recoverable,
/// named, per-record failure — exactly the blast radius `io::imports` designs for.
/// Refusing to lower (or panicking) would take down the whole plan, i.e. every
/// unrelated feature in the document, over one un-materialized blob.
/// (WP-3.2) The same treatment reaches a placed component whose source is one of
/// the blob-backed kinds (`embedded` / `document`): the record carries the content
/// address, the worker needs the bytes, and the path is injected at
/// `params.source.path` — nested, because that is where the rest of the source
/// pointer already lives. `generator` sources are untouched: they carry no blob.
fn inject_import_path(operation: &Operation, params: &mut Value) {
    match operation {
        Operation::Known(KnownOperation::ImportStep(p)) => {
            let Some(map) = params.as_object_mut() else {
                return;
            };
            let path = crate::imports::resolve_blob_path(&p.source_sha256);
            if path.is_empty() {
                tracing::warn!(
                    sha = %p.source_sha256,
                    source = %p.source_name,
                    "importStep: no materialized blob for this source — lowering an empty path \
                     (the worker will fail THIS step with OP_FAILED, not the plan)"
                );
            }
            map.insert("path".into(), Value::String(path));
        }
        Operation::Known(KnownOperation::PlaceComponent(p)) => {
            inject_component_source_path(&p.source, params, "placeComponent");
        }
        Operation::Known(KnownOperation::DetachComponent(p)) => {
            inject_component_source_path(&p.source, params, "detachComponent");
        }
        _ => {}
    }
}

/// Injects `params.source.path` for a blob-backed component source. Same three
/// rules as the `ImportStep` lane: wire-only, never hashed, and an unmaterialized
/// blob lowers an EMPTY path so exactly that one step fails.
fn inject_component_source_path(
    source: &onecad_core::document::record::ComponentSourceRef,
    params: &mut Value,
    op_label: &str,
) {
    let Some(blob) = source.blob_ref() else {
        return; // generator source — no bytes to point at
    };
    let Some(source_map) = params
        .as_object_mut()
        .and_then(|m| m.get_mut("source"))
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let path = crate::imports::resolve_blob_path(blob.sha256);
    if path.is_empty() {
        tracing::warn!(
            sha = %blob.sha256,
            op = op_label,
            "component source: no materialized blob — lowering an empty path (the worker will \
             fail THIS step with OP_FAILED, not the plan)"
        );
    }
    source_map.insert("path".into(), Value::String(path));
}

/// Rewrites every body-bearing field of `value` — a key exactly `"bodyId"` or ending
/// in `"BodyId"` (`targetBodyId`, `toolBodyId`, `sourceBodyId`, …) — whose value is a
/// bare [`Uuid`] string into the worker's `body_<uuid>` wire form (SCHEMA §2),
/// recursing through nested objects and arrays.
///
/// The core serde emits a [`BodyId`] transparently as a **bare uuid** (the frozen
/// v2 file schema); this wire layer owns rendering it as `body_<uuid>`, the id form
/// the worker's `BodyStore` is keyed by (a NewBody body is `body_<opId>`).
/// **Idempotent** — an already-prefixed value (`body_…`) fails the uuid parse and is
/// left untouched, as is the empty string (`""` = "no body", the NewBody case).
/// **Scoped to body keys only** — `sketchId`/`opId`/`elementId`/`edgeIds`/… never
/// match, so a non-body id is never rewritten. **`intent` subtrees are skipped
/// wholesale**: an [`ElementRef`]'s `intent` is worker-authored frozen evidence
/// (descriptor + metadata) that must round-trip verbatim — any body reference the
/// worker ever puts there is already in wire form, and the wire layer must not
/// rewrite worker-owned bytes (independent-review NOTE, 2026-07-19).
fn to_wire_body_form(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if key == "intent" {
                    continue;
                }
                if key == "bodyId" || key.ends_with("BodyId") {
                    if let Value::String(s) = v {
                        if let Ok(u) = Uuid::parse_str(s) {
                            *s = body_id_wire(BodyId(u));
                        }
                    }
                }
                // `TransformBody.targets` and `Boolean.toolBodyIds` are the
                // body-bearing params that are ARRAYS of ids rather than a
                // `*BodyId` scalar (SCHEMA §7.3), so they need their own arm. Same
                // idempotent, uuid-parse-gated rewrite, applied per element.
                if key == "targets" || key.ends_with("BodyIds") {
                    if let Value::Array(items) = v {
                        for item in items.iter_mut() {
                            if let Value::String(s) = item {
                                if let Ok(u) = Uuid::parse_str(s) {
                                    *s = body_id_wire(BodyId(u));
                                }
                            }
                        }
                    }
                }
                to_wire_body_form(v);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(to_wire_body_form),
        _ => {}
    }
}

/// The SCHEMA §7.3 `inputs[]` semantic-ref ARRAY for an op, built from its typed
/// params. (The derived [`OperationInputs`](onecad_core::document::record::OperationInputs)
/// `{bodies,sketches,elements}` id-view drives the Rust dependency graph; the WIRE
/// must carry per-op semantic refs `{primary:{bodyId,elementId,kind}, anchor, intent}`
/// the worker's ops resolve through the ladder — §7.3, e.g. Fillet edges / Boolean
/// bodies / Extrude ToFace targets.)
///
/// `bodyId` is rendered in the worker's `body_<uuid>` wire form (SCHEMA §2). The
/// extrude *profile* rides in `params` (`sketchId`/first region) — the worker reads
/// it there — so a Blind/NewBody extrude carries no `inputs`.
fn wire_op_inputs(
    operation: &Operation,
    inputs: &onecad_core::document::record::OperationInputs,
) -> Value {
    let refs: Vec<Value> = match operation {
        // Typed Revolve body-edge axes use the normal semantic-input route so
        // descriptor stamping, pre-op ladder resolution and repair provenance
        // all agree on `<opId>.input0`. A legacy axis remains byte-identical.
        Operation::Known(KnownOperation::Revolve(p)) => match p.axis.as_ref() {
            Some(AxisRef::Element {
                edge_ref: Some(edge_ref),
                ..
            }) => vec![element_ref_wire(edge_ref)],
            _ => Vec::new(),
        },
        Operation::Known(KnownOperation::Fillet(p)) => {
            edge_input_refs(&p.edges, &p.edge_ids, &inputs.bodies)
        }
        // Chamfer: the `N` edge refs, then one FACE ref per `referenceFaces` pair
        // in pair order — the NORMATIVE §7.3 slot table (kernel-hardening WP-F), so
        // a pair's face ref is addressable as `<opId>.input<N+i>`. Mirrored by
        // `KnownOperation::element_refs_mut` and `document_runtime::element_ref_input`.
        Operation::Known(KnownOperation::Chamfer(p)) => {
            let mut refs = edge_input_refs(&p.edges, &p.edge_ids, &inputs.bodies);
            refs.extend(p.reference_face_refs.iter().map(element_ref_wire));
            refs
        }
        // Boolean: target, then one whole-body ref per tool in authored order
        // (`<opId>.input<1+i>`).
        Operation::Known(KnownOperation::Boolean(p)) => std::iter::once(p.target_body)
            .chain(p.tools.iter().copied())
            .map(body_input_ref)
            .collect(),
        // Shell: one semantic ref per removed face. New records carry typed refs
        // with descriptor/anchor evidence; legacy bare-id records retain the safe
        // element-only fallback. The shelled body rides in `params`.
        Operation::Known(KnownOperation::Shell(p)) => {
            face_input_refs(&p.faces, &p.open_faces, &inputs.bodies)
        }
        // Linear/Circular pattern + MirrorBody: a whole-body ref to the SOURCE body
        // (the axis/plane/spacing ride in `params`; §7.3). Mirrors Boolean's body refs;
        // the source id is also in `params.sourceBodyId` (auto-covered by
        // `to_wire_body_form`), so this is the graph-visible input echo.
        Operation::Known(KnownOperation::LinearPattern(p)) => {
            p.source_body.map(body_input_ref).into_iter().collect()
        }
        Operation::Known(KnownOperation::CircularPattern(p)) => {
            p.source_body.map(body_input_ref).into_iter().collect()
        }
        Operation::Known(KnownOperation::MirrorBody(p)) => {
            p.source_body.map(body_input_ref).into_iter().collect()
        }
        // TransformBody: one whole-body ref per target, in `targets` order —
        // `inputs[]` MIRRORS `params.targets` (SCHEMA §7.3). The order is
        // load-bearing for `copy: true`: the ordinal `k` in `body_<opId>:<k>` is
        // the target's index in `targets`.
        Operation::Known(KnownOperation::TransformBody(p)) => {
            p.targets.iter().copied().map(body_input_ref).collect()
        }
        // Hole: `[semanticRef(host body), semanticRef(host face)]` in that order
        // (SCHEMA §7.3). The face ref is the TYPED one from `params.face` — it
        // carries descriptor + anchor evidence, so `HoleOp` resolves it through the
        // ladder exactly like a Fillet edge (and `NeedsRepair`s rather than guessing
        // when the face is gone). `params.targetBodyId` also carries the host id
        // (auto-covered by `to_wire_body_form`); this is the graph-visible echo.
        Operation::Known(KnownOperation::Hole(p)) => {
            vec![body_input_ref(p.target_body), element_ref_wire(&p.face)]
        }
        // Gear: the placement FACE only. Unlike every other op here a gear has
        // NO host body — it MINTS one (D1) — so there is no body slot to echo,
        // and a FRAME placement contributes no ref at all. The face resolves
        // through the ladder exactly like a Hole seat (SCHEMA §7.3).
        Operation::Known(KnownOperation::Gear(p)) => {
            p.placement.face.iter().map(element_ref_wire).collect()
        }
        // OffsetFace: the operative faces in stored order, then the `Total`
        // opposite face LAST when present (SCHEMA §7.3 — the slot order is
        // NORMATIVE and is mirrored verbatim by `KnownOperation::element_refs_mut`,
        // `document_runtime::element_ref_input` and `InputPath::OffsetFaceFace` /
        // `OffsetFaceOpposite`).
        //
        // Typed refs ONLY — deliberately no bare-`faceIds` fallback like
        // `edge_input_refs`'. OffsetFace is new in v2 and its session validation
        // requires the `faces`/`faceIds` lockstep, so a bare-id-only record cannot
        // be authored; synthesizing element-only refs for one would add slots the
        // three mirroring tables do not have, which is the H9 silent-mis-repair
        // hazard. `params.targetBodyId` carries the operated body.
        Operation::Known(KnownOperation::OffsetFace(p)) => p
            .faces
            .iter()
            .chain(p.opposite_face.iter())
            .map(element_ref_wire)
            .collect(),
        Operation::Known(KnownOperation::Extrude(p)) => {
            let mut v = Vec::new();
            if p.mode == ExtrudeMode::ToFace {
                if let Some(f) = &p.target_face {
                    v.push(element_ref_wire(f));
                }
            }
            if p.two_directions && p.mode2 == ExtrudeMode::ToFace {
                if let Some(f) = &p.target_face2 {
                    v.push(element_ref_wire(f));
                }
            }
            v
        }
        // PlaceComponent: NO wire input, even when `mate` is present (P3
        // WP-3.1, spec §5.5 — deliberate change from the pre-WP-3.1 shape,
        // which put `mate.target` here). The worker's generic
        // `resolve_input_refs` pre-flight treats ANY unresolved `inputs[]`
        // entry as blocking — a genuinely correct rule for a face/edge an op
        // structurally NEEDS (Hole can't drill nowhere), but wrong for a
        // mate: an unresolvable target must still let the component publish
        // at its frozen `placement` (spec: "never drop it, never silently
        // move it"), not skip the op entirely. `ComponentOp.cpp`'s
        // `resolve_mate_reseat` now owns mate resolution completely,
        // in-process, with exactly that non-blocking contract — putting the
        // ref here too would silently reintroduce the drop-on-NeedsRepair
        // bug this WP exists to prevent. `element_refs_mut`'s manual-repair
        // rebind surface is unaffected — it is a separate mechanism.
        Operation::Known(KnownOperation::PlaceComponent(_)) => Vec::new(),
        // DetachComponent: no mate, no identity — the record re-describes
        // geometry directly, so it has no topological input at all.
        Operation::Known(KnownOperation::DetachComponent(_)) => Vec::new(),
        _ => Vec::new(),
    };
    Value::Array(refs)
}

/// Fillet/Chamfer edge refs: prefer the typed per-edge [`ElementRef`]s (they carry
/// the operated body + anchor/descriptor evidence). Fall back to bare `edge_ids`
/// (element-only), attaching the operated body — the op's graph-view `bodies[0]`
/// (`FilletParams` derives the operated body from its edge refs; SCHEMA §7.3) — as
/// `primary.bodyId` in the worker's `body_<uuid>` form so `FilletChamferOp`'s
/// `target_body_of()` can bind the body. With no body input the ref stays
/// element-only (a clear worker-side "requires body input" error, not a silent miss).
fn edge_input_refs(edges: &[ElementRef], edge_ids: &[ElementId], bodies: &[BodyId]) -> Vec<Value> {
    if !edges.is_empty() {
        return edges.iter().map(element_ref_wire).collect();
    }
    edge_ids
        .iter()
        .map(|id| {
            let mut primary = serde_json::Map::new();
            if let Some(b) = bodies.first() {
                primary.insert("bodyId".into(), json!(body_id_wire(*b)));
            }
            primary.insert("elementId".into(), json!(id.as_str()));
            primary.insert("kind".into(), json!("edge"));
            json!({ "primary": Value::Object(primary) })
        })
        .collect()
}

/// Shell open-face refs: prefer typed evidence. Legacy bare-id records retain an
/// element-only fallback, attaching the operated body when known.
fn face_input_refs(faces: &[ElementRef], face_ids: &[ElementId], bodies: &[BodyId]) -> Vec<Value> {
    if !faces.is_empty() {
        return faces.iter().map(element_ref_wire).collect();
    }
    face_ids
        .iter()
        .map(|id| {
            let mut primary = serde_json::Map::new();
            if let Some(b) = bodies.first() {
                primary.insert("bodyId".into(), json!(body_id_wire(*b)));
            }
            primary.insert("elementId".into(), json!(id.as_str()));
            primary.insert("kind".into(), json!("face"));
            json!({ "primary": Value::Object(primary) })
        })
        .collect()
}

/// A whole-body semantic ref (boolean target/tool). `elementId` == the body id, as
/// the worker keys its body records by the `body_<uuid>` id (D1).
fn body_input_ref(b: BodyId) -> Value {
    json!({ "primary": { "bodyId": body_id_wire(b), "elementId": body_id_wire(b), "kind": "body" } })
}

/// Render an [`ElementRef`] to the SCHEMA §7.3 semantic-ref JSON (`{primary, intent,
/// anchor}`), with body-bearing fields in the worker's `body_<uuid>` wire form.
///
/// Serializes the typed ref directly (rather than hand-rolling the object), so the
/// `#[serde(flatten)] extra` forward-compat maps that a hand-rolled builder would
/// drop survive; `primary.kind` serializes lowercase (`face`/`edge`/`vertex`) via
/// [`ElementKind`]'s serde derive. [`to_wire_body_form`] then rewrites `primary.bodyId`
/// (a bare uuid from core serde) into `body_<uuid>` — the form the worker reads in
/// `OpCommon`/`FilletChamferOp`/`ExtrudeOp::resolve_to_face`.
fn element_ref_wire(r: &ElementRef) -> Value {
    let mut v = serde_json::to_value(r).unwrap_or_else(|_| json!({}));
    to_wire_body_form(&mut v);
    v
}

// ─────────────────────────────────────────────────────────────────────────────
// planStep event → PlanStepEvent (SCHEMA §7.2)
// ─────────────────────────────────────────────────────────────────────────────

/// Parses one `planStep` event payload into a core [`PlanStepEvent`].
///
/// # Errors
/// A human reason on a malformed `bodyId` / `elementMapDelta` / `needsRepair`
/// payload (surfaced by the caller as `PROTOCOL_ERROR`).
pub fn parse_plan_step(payload: &Value, envelope_step: usize) -> Result<PlanStepEvent, String> {
    let step_index = payload
        .get("stepIndex")
        .and_then(Value::as_u64)
        .and_then(|s| usize::try_from(s).ok())
        .ok_or("planStep missing or invalid stepIndex")?;
    if step_index != envelope_step {
        return Err(format!(
            "planStep payload stepIndex {step_index} != envelope stepIndex {envelope_step}"
        ));
    }
    Ok(PlanStepEvent {
        step_index,
        body_events: parse_body_events(payload.get("bodyEvents"))?,
        body_rank_keys: parse_body_rank_keys(payload.get("bodyEvents")),
        body_health: parse_body_health(payload.get("bodyEvents"))?,
        element_map_delta: parse_element_delta(payload.get("elementMapDelta"))?,
        needs_repair: parse_needs_repair(payload.get("needsRepair"), step_index)?,
        signatures: parse_signatures(payload.get("signatures")),
        diagnostics: parse_diagnostics(payload.get("diagnostics")),
        mate_placement: parse_mate_placement(payload.get("matePlacement")),
        mate_resolved: parse_mate_resolved(payload.get("mateResolved")),
        sketch_placement: parse_sketch_placement(payload.get("sketchPlacement"))?,
    })
}

/// SCHEMA §7.2 `sketchPlacement` (UX-2026-09-14 WP-1) — OPTIONAL, absent on every
/// step but a `Sketch` whose host face resolved AND moved it off its authored
/// frame.
///
/// **NOT infallible, unlike `parse_mate_placement`.** A mate placement that fails
/// to parse means "the component stays where it was" — the worker's own frozen
/// placement still describes the body it published. A sketch placement does not
/// work that way: the worker has ALREADY materialised the transported frame into
/// the step it executed, so dropping a malformed one silently tells Rust "the
/// authored plane is current" while every downstream feature in that same regen
/// was cut against a different plane. The two frames then disagree with nothing
/// to reconcile them. A malformed payload is therefore a malformed `planStep`,
/// surfaced by the caller as `PROTOCOL_ERROR` and discarded whole.
///
/// The basis is validated, not merely read: finite, unit within `1e-9`, mutually
/// orthogonal within `1e-9`, and RIGHT-handed (`(x × y)·n > 0`). A left-handed or
/// skewed frame adopted as `Sketch.resolved_plane` would mirror or shear every
/// stored `(u,v)` the next time the sketch is opened.
///
/// # Errors
/// A human reason when `sketchPlacement` is present but malformed.
fn parse_sketch_placement(v: Option<&Value>) -> Result<Option<Box<SketchPlacement>>, String> {
    let value = match v {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let obj = value
        .as_object()
        .ok_or("planStep sketchPlacement is not an object")?;
    let plane_obj = obj
        .get("plane")
        .and_then(Value::as_object)
        .ok_or("planStep sketchPlacement is missing `plane`")?;
    let vec3 = |key: &str| -> Result<onecad_core::math::Vec3, String> {
        let a = plane_obj
            .get(key)
            .and_then(Value::as_array)
            .filter(|a| a.len() == 3)
            .ok_or_else(|| {
                format!("planStep sketchPlacement.plane.{key} must be a 3-number array")
            })?;
        let c: Vec<f64> = a.iter().filter_map(Value::as_f64).collect();
        if c.len() != 3 {
            return Err(format!(
                "planStep sketchPlacement.plane.{key} has a non-numeric component"
            ));
        }
        onecad_core::math::Vec3::new(c[0], c[1], c[2])
            .ok_or_else(|| format!("planStep sketchPlacement.plane.{key} is non-finite"))
    };
    let plane = onecad_core::sketch::SketchPlane {
        origin: vec3("origin")?,
        x_axis: vec3("xAxis")?,
        y_axis: vec3("yAxis")?,
        normal: vec3("normal")?,
    };
    validate_orthonormal_basis(&plane)?;
    let finite = |key: &str| -> f64 {
        obj.get(key)
            .and_then(Value::as_f64)
            .filter(|x| x.is_finite())
            .unwrap_or(0.0)
    };
    Ok(Some(Box::new(SketchPlacement {
        plane,
        translation_mm: finite("translationMm"),
        rotation_deg: finite("rotationDeg"),
    })))
}

/// Unit, mutually orthogonal and right-handed within `1e-9` — the SAME tolerances
/// the worker's `sketch_frame_valid` applies before it publishes the frame, so the
/// two ends of the wire agree on what a valid basis is.
fn validate_orthonormal_basis(plane: &onecad_core::sketch::SketchPlane) -> Result<(), String> {
    const EPS: f64 = 1e-9;
    let dot = |a: &onecad_core::math::Vec3, b: &onecad_core::math::Vec3| {
        a.x * b.x + a.y * b.y + a.z * b.z
    };
    for (name, v) in [
        ("xAxis", &plane.x_axis),
        ("yAxis", &plane.y_axis),
        ("normal", &plane.normal),
    ] {
        if (dot(v, v).sqrt() - 1.0).abs() > EPS {
            return Err(format!(
                "planStep sketchPlacement.plane.{name} is not a unit vector"
            ));
        }
    }
    if dot(&plane.x_axis, &plane.y_axis).abs() > EPS
        || dot(&plane.x_axis, &plane.normal).abs() > EPS
        || dot(&plane.y_axis, &plane.normal).abs() > EPS
    {
        return Err("planStep sketchPlacement.plane basis is not orthogonal".into());
    }
    let cross = onecad_core::math::Vec3::new_unchecked(
        plane.x_axis.y * plane.y_axis.z - plane.x_axis.z * plane.y_axis.y,
        plane.x_axis.z * plane.y_axis.x - plane.x_axis.x * plane.y_axis.z,
        plane.x_axis.x * plane.y_axis.y - plane.x_axis.y * plane.y_axis.x,
    );
    if dot(&cross, &plane.normal) <= 0.0 {
        return Err("planStep sketchPlacement.plane basis is left-handed".into());
    }
    Ok(())
}

/// SCHEMA §7.2 `matePlacement` (Component Library P3 WP-3.1, spec §5.5) —
/// OPTIONAL, absent on every step but a reseated `PlaceComponent`.
/// **Deliberately infallible, same reasoning as `parse_body_rank_keys`**:
/// this is a derived-geometry echo, not execution input — a malformed
/// payload here means "no reseat happened" (dropped), never a
/// `PROTOCOL_ERROR` that tears down an otherwise valid regen step.
pub(crate) fn parse_mate_placement(v: Option<&Value>) -> Option<Box<FrozenPlacement>> {
    serde_json::from_value(v?.clone()).ok().map(Box::new)
}

/// SCHEMA §7.2 `mateResolved` (kernel-hardening WP-I) — OPTIONAL, present on a
/// `PlaceComponent` step whose mate resolved against a CYLINDRICAL target,
/// whether or not the seat moved.
///
/// **Deliberately infallible, same reasoning as `parse_mate_placement`**: this
/// is derived identity EVIDENCE, not execution input. A malformed payload means
/// "no evidence this step" (dropped, the record keeps whatever it had), never a
/// `PROTOCOL_ERROR` that tears down an otherwise valid regen step.
fn parse_mate_resolved(v: Option<&Value>) -> Option<MateResolved> {
    serde_json::from_value(v?.clone()).ok()
}

fn parse_body_events(v: Option<&Value>) -> Result<Vec<BodyLifecycleEvent>, String> {
    let arr = v.and_then(Value::as_array).cloned().unwrap_or_default();
    arr.iter().map(parse_body_event).collect()
}

fn parse_body_event(ev: &Value) -> Result<BodyLifecycleEvent, String> {
    let kind = ev.get("kind").and_then(Value::as_str).unwrap_or("");
    let body = || body_field(ev, "bodyId");
    match kind {
        "created" => Ok(BodyLifecycleEvent::Created { body: body()? }),
        "modified" => Ok(BodyLifecycleEvent::Modified { body: body()? }),
        "deleted" => Ok(BodyLifecycleEvent::Deleted { body: body()? }),
        "split" => Ok(BodyLifecycleEvent::Split {
            parent: body_field(ev, "parent")?,
            children: body_array(ev.get("children"))?,
        }),
        "merged" => Ok(BodyLifecycleEvent::Merged {
            inputs: body_array(ev.get("inputs"))?,
            winner: body_field(ev, "winner")?,
        }),
        other => Err(format!("unknown bodyEvent kind {other:?}")),
    }
}

fn parse_body_health(v: Option<&Value>) -> Result<BTreeMap<BodyId, BodyHealth>, String> {
    let mut out = BTreeMap::new();
    let Some(events) = v.and_then(Value::as_array) else {
        return Ok(out);
    };
    for event in events {
        let Some(raw) = event.get("health") else {
            continue;
        };
        let health = match raw.as_str() {
            Some("healthy") => BodyHealth::Healthy,
            Some("quarantined") => BodyHealth::Quarantined,
            _ => return Err("bodyEvent health must be healthy or quarantined".into()),
        };
        let kind = event.get("kind").and_then(Value::as_str).unwrap_or("");
        if kind != "created" && kind != "modified" {
            return Err("bodyEvent health is valid only on created/modified events".into());
        }
        out.insert(body_field(event, "bodyId")?, health);
    }
    Ok(out)
}

/// Collects the OPTIONAL SCHEMA §7.2 `bodyEvents[].rankKey` evidence (VF-B6) into a
/// `bodyId → [i64; 5]` map.
///
/// **Deliberately infallible.** `rankKey` is diagnostic identity evidence, not
/// execution input: a malformed or missing key means "no claim" and is dropped, and
/// the tripwire simply does not fire for that body. Escalating it to a
/// `PROTOCOL_ERROR` would let a bad *diagnostic* tear down an otherwise valid regen —
/// the exact opposite of the failure bias this tripwire exists to enforce. Body ids
/// that fail to parse are also skipped here; `parse_body_events` already rejects the
/// frame for those on the authoritative path.
fn parse_body_rank_keys(v: Option<&Value>) -> BTreeMap<BodyId, [i64; 5]> {
    let mut out = BTreeMap::new();
    let Some(arr) = v.and_then(Value::as_array) else {
        return out;
    };
    for ev in arr {
        let Some(nums) = ev.get("rankKey").and_then(Value::as_array) else {
            continue;
        };
        if nums.len() != 5 {
            continue;
        }
        let mut key = [0i64; 5];
        let mut ok = true;
        for (slot, n) in key.iter_mut().zip(nums) {
            match n.as_i64() {
                Some(x) => *slot = x,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        // `rankKey` rides `created`/`modified` events, whose body is `bodyId`.
        if let (true, Ok(body)) = (ok, body_field(ev, "bodyId")) {
            out.insert(body, key);
        }
    }
    out
}

fn body_field(ev: &Value, key: &str) -> Result<BodyId, String> {
    parse_body_id(ev.get(key).and_then(Value::as_str).unwrap_or(""))
}

fn body_array(v: Option<&Value>) -> Result<Vec<BodyId>, String> {
    str_array(v).iter().map(|s| parse_body_id(s)).collect()
}

fn parse_element_delta(v: Option<&Value>) -> Result<ElementMapDelta, String> {
    let get = |k: &str| v.and_then(|d| d.get(k));
    Ok(ElementMapDelta {
        added: parse_entries(get("added"))?,
        relabeled: parse_entries(get("relabeled"))?,
        removed: str_array(get("removed"))
            .into_iter()
            .map(ElementId::new)
            .collect(),
    })
}

fn parse_entries(v: Option<&Value>) -> Result<Vec<ElementMapEntry>, String> {
    let arr = v.and_then(Value::as_array).cloned().unwrap_or_default();
    arr.iter()
        .map(|e| {
            Ok(ElementMapEntry {
                element_id: ElementId::new(
                    e.get("elementId").and_then(Value::as_str).unwrap_or(""),
                ),
                topo_key: TopoKey::new(e.get("topoKey").and_then(Value::as_str).unwrap_or("")),
                kind: parse_kind(e.get("kind").and_then(Value::as_str).unwrap_or("face")),
                body: body_field(e, "bodyId")?,
            })
        })
        .collect()
}

/// Parses `needsRepair[]` **state** (SCHEMA §9), injecting the step index each
/// item omits (it is implicit from the enclosing `planStep`). `scoringVersion`
/// rides through as the `RepairItem`'s optional field.
///
/// **An EMPTY `anchor` object is read as "no anchor" (H9).** `PlanExecutor.cpp`
/// renders `{"anchor": {}}` for a ref that was authored without one, but
/// `AnchorIntent::world_point` is a REQUIRED field, so serde rejected the item —
/// turning "this reference broke and carries no evidence", the most ordinary
/// unrepairable case there is, into a fatal `Protocol` error that tore the worker
/// down instead of surfacing a deterministic NeedsRepair the panel could act on.
/// (Found by `hole_ops::hole_host_face_rebind_moves_the_drill_to_the_repicked_face`,
/// which blinds a hole's face ref on purpose.) `anchor` is OPTIONAL evidence, so
/// a tolerant read here masks nothing: an anchor with no world point carries no
/// information the ladder could have used. Structural fields stay strict.
fn parse_needs_repair(v: Option<&Value>, step: usize) -> Result<Vec<RepairItem>, String> {
    let arr = v.and_then(Value::as_array).cloned().unwrap_or_default();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let mut obj = item;
        if let Some(map) = obj.as_object_mut() {
            map.entry("stepIndex".to_string()).or_insert(json!(step));
            let anchorless = map
                .get("anchor")
                .is_some_and(|a| a.is_null() || a.get("worldPoint").is_none());
            if anchorless {
                map.remove("anchor");
            }
            // SCHEMA §9: a reader MUST treat `elementId: ""` and an ABSENT
            // `elementId` alike. The op-built `legacyReferenceFace` item names an
            // EMPTY slot and renders `""`, which serde would otherwise hand every
            // consumer as `Some("")` — a "last-known id" that is not an id. Normalize
            // once, here, so no DTO, no test and no frontend has to know the encoding.
            if map
                .get("elementId")
                .is_some_and(|id| id.as_str().is_some_and(str::is_empty))
            {
                map.remove("elementId");
            }
        }
        out.push(serde_json::from_value(obj).map_err(|e| format!("needsRepair parse: {e}"))?);
    }
    Ok(out)
}

fn parse_signatures(v: Option<&Value>) -> StepSignatures {
    let sig = |k: &str| {
        Signature::new(
            v.and_then(|s| s.get(k))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        )
    };
    StepSignatures {
        geometry: sig("geometry"),
        body_lifecycle: sig("bodyLifecycle"),
        referenced_binding: sig("referencedBinding"),
    }
}

pub(super) fn parse_diagnostics(v: Option<&Value>) -> Vec<Diagnostic> {
    let Some(array) = v.and_then(Value::as_array) else {
        if v.is_some_and(|value| !value.is_null()) {
            tracing::warn!("worker diagnostics ignored: expected array");
        }
        return Vec::new();
    };
    array
        .iter()
        .take(64)
        .filter_map(|value| {
            let Some(object) = value.as_object() else {
                tracing::warn!("worker diagnostic ignored: expected object");
                return None;
            };
            let (Some(code), Some(message)) = (
                object.get("code").and_then(Value::as_str),
                object.get("message").and_then(Value::as_str),
            ) else {
                tracing::warn!("worker diagnostic ignored: malformed required fields");
                return None;
            };
            if code.len() > 128 || message.len() > 4096 {
                tracing::warn!("worker diagnostic ignored: text exceeds bounds");
                return None;
            }
            let severity = match object.get("severity").and_then(Value::as_str) {
                Some("error") => Severity::Error,
                Some("info") => Severity::Info,
                Some("warning") => Severity::Warning,
                _ => {
                    tracing::warn!("worker diagnostic ignored: malformed severity");
                    return None;
                }
            };
            let stage = object
                .get("stage")
                .and_then(Value::as_str)
                .filter(|stage| stage.len() <= 64)
                .map(str::to_owned);
            if object.contains_key("stage") && stage.is_none() {
                tracing::warn!("worker diagnostic stage ignored: malformed or oversized");
            }
            // SCHEMA §7.2 `diagnostics[].reasonCode` — optional, ≤64 bytes.
            let reason_code = object
                .get("reasonCode")
                .and_then(Value::as_str)
                .filter(|reason| !reason.is_empty() && reason.len() <= 64)
                .map(str::to_owned);
            if object.contains_key("reasonCode") && reason_code.is_none() {
                tracing::warn!("worker diagnostic reasonCode ignored: malformed or oversized");
            }
            let evidence = object.get("evidence").and_then(|evidence| {
                if evidence.is_object() && evidence.to_string().len() <= 65_536 {
                    Some(evidence.clone())
                } else {
                    tracing::warn!("worker diagnostic evidence ignored: malformed or oversized");
                    None
                }
            });
            Some(Diagnostic {
                severity,
                code: code.to_owned(),
                message: message.to_owned(),
                stage,
                reason_code,
                evidence,
            })
        })
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// PlanPrepared (SCHEMA §7.2)
// ─────────────────────────────────────────────────────────────────────────────

/// Parses a terminal `PlanPrepared` result, ignoring any inline mesh artifacts.
///
/// # Errors
/// A human reason on a missing `preparedSnapshotId` or a malformed `bodyIds`.
pub fn parse_plan_prepared(job: JobId, result: &Value) -> Result<PlanPrepared, String> {
    parse_plan_prepared_with_artifacts(job, result, None, &[])
}

/// Parses a terminal `PlanPrepared` result, lifting the optional inline
/// `artifacts.tessellate` meshes out of the resp's binary tail (SCHEMA §7.2).
/// `job` is the [`JobId`] Rust sent (the executor checks the prepare is for *this*
/// job), not re-parsed from the wire.
///
/// The artifacts are a **cache fill only** — a missing or malformed one degrades
/// to the `Tessellate` pull and never fails the plan (see
/// [`parse_plan_artifact_meshes`]).
///
/// # Errors
/// A human reason on a missing `preparedSnapshotId` or a malformed `bodyIds`.
/// Never on an artifact defect.
pub fn parse_plan_prepared_with_artifacts(
    job: JobId,
    result: &Value,
    sections: Option<&[BinSection]>,
    tail: &[u8],
) -> Result<PlanPrepared, String> {
    let prepared_snapshot_id = SnapshotId(
        result
            .get("preparedSnapshotId")
            .and_then(Value::as_u64)
            .ok_or("PlanPrepared missing preparedSnapshotId")?,
    );
    let last_valid_step = match result.get("lastValidStep") {
        Some(Value::Null) => None,
        Some(Value::Number(n)) => Some(
            n.as_u64()
                .and_then(|v| usize::try_from(v).ok())
                .ok_or("PlanPrepared invalid lastValidStep")?,
        ),
        Some(_) => return Err("PlanPrepared invalid lastValidStep".into()),
        None => return Err("PlanPrepared missing lastValidStep".into()),
    };
    let stopped_reason = match result.get("stoppedReason") {
        Some(Value::String(reason)) if reason == "completed" => StoppedReason::Completed,
        Some(Value::String(reason)) if reason == "opFailed" => StoppedReason::OpFailed,
        Some(Value::String(reason)) if reason == "needsRepair" => StoppedReason::NeedsRepair,
        Some(Value::String(reason)) => {
            return Err(format!("PlanPrepared unknown stoppedReason {reason:?}"));
        }
        Some(_) => return Err("PlanPrepared invalid stoppedReason".into()),
        None => return Err("PlanPrepared missing stoppedReason".into()),
    };
    Ok(PlanPrepared {
        job_id: job,
        prepared_snapshot_id,
        last_valid_step,
        stopped_reason,
        per_step: parse_per_step(result.get("perStepResults"))?,
        history_prefix_hash: HistoryPrefixHash::new(
            result
                .get("historyPrefixHash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        artifact_meshes: parse_plan_artifact_meshes(result, sections, tail)
            .into_iter()
            .map(|m| PreparedMeshRef {
                body: m.body,
                lod: m.lod,
                bytes: m.bytes,
            })
            .collect(),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Inline tessellate artifacts on the ExecutePlan terminal (SCHEMA §7.2)
// ─────────────────────────────────────────────────────────────────────────────

/// The most inline artifact geometry one `ExecutePlan` terminal may contribute
/// (256 MiB). A frame that large is already pathological; the cap keeps a
/// misbehaving worker from making Rust allocate the whole tail into the cache.
const ARTIFACT_INGEST_CAP: usize = 256 * 1024 * 1024;

/// One MESH1 blob lifted from an `ExecutePlan` terminal's inline tessellate
/// artifact — a body's mesh the worker already computed while preparing.
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedMesh {
    pub body: BodyId,
    pub lod: Lod,
    pub bytes: Arc<Vec<u8>>,
}

/// Lifts `result.artifacts.tessellate.meshes[]` (SCHEMA §7.2, §7.6-shaped handles)
/// out of the terminal resp's binary tail.
///
/// **This never fails a plan.** The artifacts are an optimization: they let Rust
/// seed its mesh cache instead of issuing one `Tessellate` round-trip per body.
/// Every absence and every defect therefore degrades to "not cached" — the pull
/// path still serves that body (Invariant 7: a cache is acceleration, never a
/// correctness input):
///
/// * no `artifacts` key at all (an idempotent cached re-return deliberately omits
///   it, and a request without `artifacts.tessellate` never gets one) ⇒ empty;
/// * a bad section table ⇒ empty (all of it, since offsets can no longer be trusted);
/// * one malformed handle (unparseable body id, wrong `snapshotId`, missing/OOB
///   `bin`, `totalBytes`/`sha256` mismatch, invalid MESH1 header) ⇒ `warn` + skip
///   **that** handle; the rest are still ingested;
/// * past [`ARTIFACT_INGEST_CAP`] total bytes ⇒ `warn` once and stop.
#[must_use]
pub fn parse_plan_artifact_meshes(
    result: &Value,
    sections: Option<&[BinSection]>,
    tail: &[u8],
) -> Vec<PreparedMesh> {
    parse_artifact_meshes_capped(result, sections, tail, ARTIFACT_INGEST_CAP)
}

/// [`parse_plan_artifact_meshes`] with an explicit ingest cap, so the truncation
/// rule is testable without allocating a quarter-gigabyte fixture.
fn parse_artifact_meshes_capped(
    result: &Value,
    sections: Option<&[BinSection]>,
    tail: &[u8],
    cap: usize,
) -> Vec<PreparedMesh> {
    let handles = result
        .get("artifacts")
        .and_then(|a| a.get("tessellate"))
        .and_then(|t| t.get("meshes"))
        .and_then(Value::as_array);
    let Some(handles) = handles else {
        // A retransmitted (idempotent cached) prepare, or a plan whose request carried
        // no tessellate rider. Logged with `handles = 0` so "why did this regen still
        // pull every mesh?" is answerable from the lane alone.
        log_artifact_parse(0, 0, tail.len());
        return Vec::new();
    };
    // The prepared scratch snapshot every handle must belong to. A handle stamped
    // with a different snapshot is evidence of a worker mixing preparations, which
    // would cache the WRONG geometry under this publish's generation.
    let prepared_snapshot = result.get("preparedSnapshotId").and_then(Value::as_u64);

    let by_name =
        match validate_bin_sections("PlanPrepared artifacts", sections.unwrap_or(&[]), tail) {
            Ok(map) => map,
            Err(msg) => {
                tracing::warn!(
                    handles = handles.len(),
                    "PlanPrepared tessellate artifacts dropped (section table invalid): {msg} \
                 — falling back to Tessellate pulls"
                );
                log_artifact_parse(0, handles.len(), tail.len());
                return Vec::new();
            }
        };

    let mut meshes = Vec::with_capacity(handles.len());
    let mut ingested = 0usize;
    for handle in handles {
        match artifact_mesh(handle, prepared_snapshot, &by_name, tail) {
            Ok(mesh) => {
                if ingested.saturating_add(mesh.bytes.len()) > cap {
                    tracing::warn!(
                        cap,
                        ingested,
                        kept = meshes.len(),
                        total = handles.len(),
                        "PlanPrepared tessellate artifacts exceeded the ingest cap — \
                         remaining bodies fall back to Tessellate pulls"
                    );
                    break;
                }
                ingested += mesh.bytes.len();
                meshes.push(mesh);
            }
            Err(msg) => tracing::warn!(
                "PlanPrepared tessellate artifact skipped ({msg}) — that body falls back \
                 to a Tessellate pull"
            ),
        }
    }
    log_artifact_parse(meshes.len(), handles.len(), tail.len());
    meshes
}

/// The one observability line for the artifact lane, emitted on EVERY terminal
/// prepare — once per regen, never on a drag-frequency path. `artifact_meshes = 0`
/// with `handles = 0` is the retransmit / no-rider shape; a large `tail_bytes` is
/// the §5.2 inline-past-`chunkSize` case worth noticing.
fn log_artifact_parse(artifact_meshes: usize, handles: usize, tail_bytes: usize) {
    tracing::info!(
        artifact_meshes,
        handles,
        tail_bytes,
        "PlanPrepared: inline tessellate artifacts parsed"
    );
}

/// Decodes and verifies ONE §7.6 mesh handle against the resp tail.
fn artifact_mesh(
    handle: &Value,
    prepared_snapshot: Option<u64>,
    by_name: &HashMap<&str, &BinSection>,
    tail: &[u8],
) -> Result<PreparedMesh, String> {
    let body_str = handle
        .get("bodyId")
        .and_then(Value::as_str)
        .ok_or("mesh handle missing bodyId")?;
    let body = parse_body_id(body_str)?;
    // `format` is informational; only MESH1 is transportable here (Invariant 5).
    match handle.get("format").and_then(Value::as_str) {
        None | Some("MESH1") => {}
        Some(other) => {
            return Err(format!(
                "mesh handle {body_str:?} format {other:?} != MESH1"
            ));
        }
    }
    if let (Some(want), Some(got)) = (
        prepared_snapshot,
        handle.get("snapshotId").and_then(Value::as_u64),
    ) {
        if want != got {
            return Err(format!(
                "mesh handle {body_str:?} snapshotId {got} != preparedSnapshotId {want}"
            ));
        }
    }
    // Inline only: an ExecutePlan artifact never streams (the worker appends the
    // blob to this very resp's tail), so a `streamId` handle has no frames to join.
    let name = handle
        .get("bin")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("mesh handle {body_str:?} has no inline `bin` section"))?;
    let section = by_name
        .get(name)
        .ok_or_else(|| format!("mesh handle {body_str:?} names absent bin section {name:?}"))?;
    let start = section.off as usize;
    let end = start
        .checked_add(section.len as usize)
        .ok_or_else(|| format!("mesh handle {body_str:?} bin section range overflow"))?;
    let blob = tail
        .get(start..end)
        .ok_or_else(|| format!("mesh handle {body_str:?} bin section {name:?} out of range"))?;

    let total = handle.get("totalBytes").and_then(Value::as_u64);
    let sha = handle.get("sha256").and_then(Value::as_str);
    verify_mesh(blob, total, sha).map_err(|e| match e {
        EngineError::Protocol { message } => format!("mesh handle {body_str:?}: {message}"),
        other => format!("mesh handle {body_str:?}: {other:?}"),
    })?;

    Ok(PreparedMesh {
        body,
        // Unknown ⇒ Coarse, matching the pull path's tolerant reading. The rider
        // Rust attaches is Coarse, so this is the identity in practice.
        lod: lod_from_str(
            handle
                .get("lod")
                .and_then(Value::as_str)
                .unwrap_or("coarse"),
        ),
        bytes: Arc::new(blob.to_vec()),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// MESH1 integrity (shared by the Tessellate pull and the inline plan artifacts)
// ─────────────────────────────────────────────────────────────────────────────

/// Reconciles a manifest-level and a resp-level copy of an integrity field: both
/// present and unequal ⇒ error; otherwise the present value (manifest preferred),
/// or `None` when neither carries it (F5).
///
/// # Errors
/// [`EngineError::Protocol`] when both copies are present and disagree.
pub(super) fn reconcile_field<T: PartialEq + std::fmt::Display>(
    manifest: Option<T>,
    resp: Option<T>,
    field: &str,
) -> Result<Option<T>, EngineError> {
    match (manifest, resp) {
        (Some(m), Some(r)) => {
            if m != r {
                return Err(EngineError::Protocol {
                    message: format!("mesh {field} mismatch: manifest {m} != resp {r}"),
                });
            }
            Ok(Some(m))
        }
        (Some(m), None) => Ok(Some(m)),
        (None, r) => Ok(r),
    }
}

/// Verifies a MESH1 blob's declared size + SHA-256 (when declared) and validates
/// its header (Invariant 5 forward-verbatim).
///
/// # Errors
/// [`EngineError::Protocol`] on a length mismatch, a digest mismatch, or an
/// invalid MESH1 header.
pub(super) fn verify_mesh(
    blob: &[u8],
    total: Option<u64>,
    sha: Option<&str>,
) -> Result<(), EngineError> {
    if let Some(t) = total {
        if blob.len() as u64 != t {
            return Err(EngineError::Protocol {
                message: "MESH1 assembled length != totalBytes".into(),
            });
        }
    }
    if let Some(want) = sha {
        if crate::imports::sha256_hex(blob) != want {
            return Err(EngineError::Protocol {
                message: "MESH1 SHA-256 mismatch (corrupt stream)".into(),
            });
        }
    }
    onecad_protocol::mesh::validate_mesh_blob(blob).map_err(|e| EngineError::Protocol {
        message: format!("MESH1 header invalid: {e}"),
    })?;
    Ok(())
}

pub(super) fn parse_per_step(v: Option<&Value>) -> Result<Vec<StepResult>, String> {
    let arr = v
        .and_then(Value::as_array)
        .ok_or("PlanPrepared missing or invalid perStepResults")?;
    arr.iter()
        .map(|r| {
            let step_index = r
                .get("stepIndex")
                .and_then(Value::as_u64)
                .and_then(|s| usize::try_from(s).ok())
                .ok_or("PlanPrepared perStepResults missing or invalid stepIndex")?;
            let status = match r.get("status") {
                Some(Value::String(status)) if status == "ok" => StepStatus::Ok,
                Some(Value::String(status)) if status == "needsRepair" => StepStatus::NeedsRepair,
                Some(Value::String(status)) if status == "opFailed" => StepStatus::OpFailed,
                Some(Value::String(status)) => {
                    return Err(format!(
                        "PlanPrepared perStepResults unknown status {status:?}"
                    ));
                }
                Some(_) => return Err("PlanPrepared perStepResults invalid status".into()),
                None => return Err("PlanPrepared perStepResults missing status".into()),
            };
            Ok(StepResult {
                step_index,
                status,
                body_ids: body_array(r.get("bodyIds"))?,
                message: r
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                diagnostics: parse_diagnostics(r.get("diagnostics")),
            })
        })
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// Lifecycle / accept / head / tessellate
// ─────────────────────────────────────────────────────────────────────────────

/// `OpenSession.args` (SCHEMA §7.1).
#[must_use]
pub fn open_session_args(req: &OpenSessionRequest) -> Value {
    json!({
        "documentId": req.document_id.to_string(),
        "documentRevision": req.document_revision.0,
        "workerEpoch": req.worker_epoch.0,
        "mode": match req.mode { SessionMode::Fast => "fast", SessionMode::Determinism => "determinism" },
    })
}

/// Parses an `OpenSession` result head (SCHEMA §7.1); `epoch` is the epoch Rust
/// opened with.
#[must_use]
pub fn parse_open_session(result: &Value, epoch: WorkerEpoch) -> WorkerHead {
    let head = result.get("workerHead");
    WorkerHead {
        document_revision: DocumentRevision(u64_at(head, "documentRevision")),
        worker_epoch: epoch,
        snapshot_id: SnapshotId(u64_at(head, "snapshotId")),
        history_prefix_hash: HistoryPrefixHash::empty(),
        has_scratch: false,
        // A freshly opened session holds neither a scratch nor a restored base, and
        // the handshake answer carries no `inflight` (§7.1 reports it on
        // `GetWorkerHead` only).
        has_restored_base: false,
        inflight: None,
    }
}

/// Parses a `GetWorkerHead` result (SCHEMA §7.1).
#[must_use]
pub fn parse_worker_head(result: &Value) -> WorkerHead {
    WorkerHead {
        document_revision: DocumentRevision(
            result
                .get("documentRevision")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        worker_epoch: WorkerEpoch(
            result
                .get("workerEpoch")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        snapshot_id: SnapshotId(
            result
                .get("snapshotId")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        history_prefix_hash: HistoryPrefixHash::new(
            result
                .get("historyPrefixHash")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
        has_scratch: result
            .get("hasScratch")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        // Both WP-H fields are ADDITIVE and a producer MAY omit them (SCHEMA §7.1):
        // an absent `hasRestoredBase` reads `false`, an absent or `null` `inflight`
        // reads `None` — which is also how an idle lane reads, and the supervisor's
        // wedge check is simply skipped either way (tolerant reader).
        has_restored_base: result
            .get("hasRestoredBase")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        inflight: parse_inflight(result.get("inflight")),
    }
}

/// Parses `GetWorkerHead.result.inflight` (SCHEMA §7.1, WP-H). A malformed entry
/// is treated as absent by §4's tolerate-malformed-optional rule: `verb` is what
/// selects the wedge deadline, so an entry without one carries no decision.
fn parse_inflight(value: Option<&Value>) -> Option<onecad_core::regen::InflightJob> {
    let obj = value?.as_object()?;
    let verb = obj.get("verb").and_then(Value::as_str)?.to_string();
    let age_ms = obj.get("ageMs").and_then(Value::as_u64).unwrap_or(0);
    Some(onecad_core::regen::InflightJob {
        verb,
        id: obj.get("id").and_then(Value::as_u64).unwrap_or(0),
        // OMITTED for a verb that carries none — never coerced to job zero.
        job_id: obj.get("jobId").and_then(Value::as_u64),
        age_ms,
        // §7.1: equals `ageMs` while the job has emitted no non-terminal frame, so
        // a producer that omits the key must not read as "just made progress".
        since_progress_ms: obj
            .get("sinceProgressMs")
            .and_then(Value::as_u64)
            .unwrap_or(age_ms),
    })
}

/// Parses an `AcceptPrepared` result (SCHEMA §7.2).
#[must_use]
pub fn parse_accept(result: &Value) -> AcceptResult {
    AcceptResult {
        snapshot_id: SnapshotId(
            result
                .get("snapshotId")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        document_revision: DocumentRevision(
            result
                .get("documentRevision")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
    }
}

/// `Tessellate.args` (SCHEMA §7.6).
///
/// `snapshotId` is the OPTIONAL WP-H reader fence and follows the same omission
/// rule as every other optional key here: absent means "the live head" and makes
/// the request byte-identical to the pre-WP-H one, so a `null` is never spelled
/// out. Present, it is the head this caller is meshing FOR — a worker whose head
/// has moved refuses `STALE_PREVIEW` rather than serving geometry from a snapshot
/// the caller never asked about.
#[must_use]
pub fn tessellate_args(req: &TessellateRequest) -> Value {
    let bodies = match &req.bodies {
        BodySelector::All => json!("all"),
        BodySelector::Ids(ids) => json!(ids.iter().map(|b| body_id_wire(*b)).collect::<Vec<_>>()),
    };
    let mut args =
        json!({ "bodyIds": bodies, "lod": lod_str(req.lod), "includeEdges": req.include_edges });
    if let Some(snapshot) = req.snapshot_id {
        args["snapshotId"] = json!(snapshot.0);
    }
    args
}

/// Adds the OPTIONAL WP-H reader fence to a §7.8 writer's args (SCHEMA §7.6
/// `Tessellate` rule, applied verbatim to `ExportGeometry` / `ExportStep` /
/// `ExportStl` / `ExportObj`). Omitted when `None`, so an unfenced export is the
/// exact request it was before the field existed.
fn with_snapshot_fence(mut args: Value, snapshot: Option<SnapshotId>) -> Value {
    if let Some(snapshot) = snapshot {
        args["snapshotId"] = json!(snapshot.0);
    }
    args
}

/// `ExportStep.args` (SCHEMA §7.8).
///
/// `bodyNames` / `bodyColors` / `faceColors` are ADDITIVE (DI-5) and each is omitted
/// when empty, so an attribute-less export is byte-identical to the pre-DI-5 request
/// the worker's older behaviour is pinned against.
#[must_use]
pub fn export_step_args(
    path: &str,
    bodies: &[BodyId],
    schema: &str,
    attributes: &crate::export::StepExportAttributes,
    snapshot: Option<SnapshotId>,
) -> Value {
    let mut args = json!({
        "path": path,
        "bodyIds": bodies.iter().map(|b| body_id_wire(*b)).collect::<Vec<_>>(),
        "schema": schema,
    });
    let obj = args.as_object_mut().expect("json! built an object");
    if !attributes.body_names.is_empty() {
        obj.insert("bodyNames".into(), json!(attributes.body_names));
    }
    if !attributes.body_colors.is_empty() {
        obj.insert("bodyColors".into(), json!(attributes.body_colors));
    }
    if !attributes.face_colors.is_empty() {
        obj.insert("faceColors".into(), json!(attributes.face_colors));
    }
    with_snapshot_fence(args, snapshot)
}

/// `ExportStl.args` (SCHEMA §7.8): `{path, bodyIds, binary, lod, snapshotId?}`.
#[must_use]
pub fn export_stl_args(
    path: &str,
    bodies: &[BodyId],
    binary: bool,
    lod: &str,
    snapshot: Option<SnapshotId>,
) -> Value {
    with_snapshot_fence(
        json!({
            "path": path,
            "bodyIds": bodies.iter().map(|b| body_id_wire(*b)).collect::<Vec<_>>(),
            "binary": binary,
            "lod": lod,
        }),
        snapshot,
    )
}

/// `ExportObj.args` (SCHEMA §7.8): `{path, bodyIds, lod, snapshotId?}`.
#[must_use]
pub fn export_obj_args(
    path: &str,
    bodies: &[BodyId],
    lod: &str,
    snapshot: Option<SnapshotId>,
) -> Value {
    with_snapshot_fence(
        json!({
            "path": path,
            "bodyIds": bodies.iter().map(|b| body_id_wire(*b)).collect::<Vec<_>>(),
            "lod": lod,
        }),
        snapshot,
    )
}

/// `ExportGeometry.args` (SCHEMA §7.8): `{path, bodyIds, codec, union}`.
///
/// `codec` is one of the §7.3 REPLAY codecs (`"brep"` / `"xbf"`) — this verb bakes
/// a live body into the same byte form `ImportStep` reads back, which is what a
/// Component Library `embedded` / `document` source is made of (spec §2.1).
///
/// `union_solids` is the opt-in multi-solid fuse (WP-F1.2): the worker fuses a
/// body that flattens to more than one solid BEFORE writing, and refuses when the
/// fused result is still not one solid. Always sent explicitly so the wire never
/// depends on the worker's default.
#[must_use]
pub fn export_geometry_args(
    path: &str,
    bodies: &[BodyId],
    codec: &str,
    union_solids: bool,
    snapshot: Option<SnapshotId>,
) -> Value {
    with_snapshot_fence(
        json!({
            "path": path,
            "bodyIds": bodies.iter().map(|b| body_id_wire(*b)).collect::<Vec<_>>(),
            "codec": codec,
            "union": union_solids,
        }),
        snapshot,
    )
}

/// `ExtractPrismProfile.args` (SCHEMA §7.8): `{snapshotId, bodyId, path?,
/// axisHint?}`.
///
/// `snapshotId` is REQUIRED and FENCED, not advisory: the answer is about to be
/// frozen into a library package, so a head that has moved is `STALE_PREVIEW`
/// rather than a silently stale reading (the `PrepareOffsetFace` rule).
///
/// `path` absent ⇒ ANALYSE only: the prism measurements come back and nothing is
/// written. `axis_hint` absent ⇒ the worker picks the longest bounding-box
/// dimension.
#[must_use]
pub fn extract_prism_profile_args(
    snapshot: SnapshotId,
    body: BodyId,
    path: Option<&str>,
    axis_hint: Option<[f64; 3]>,
) -> Value {
    let mut args = json!({
        "snapshotId": snapshot.0,
        "bodyId": body_id_wire(body),
    });
    let map = args.as_object_mut().expect("json! object");
    if let Some(path) = path {
        map.insert("path".into(), Value::String(path.to_string()));
    }
    if let Some(axis) = axis_hint {
        map.insert("axisHint".into(), json!(axis));
    }
    args
}

/// Parses an `ExtractPrismProfile` result (SCHEMA §7.8).
///
/// **Strict, and never defaulted.** This response is what an ingest FREEZES into
/// a package: a fabricated `sha256`, a silently-zero `lengthMm` or a guessed
/// `areaMm2` would author a component whose geometry no one can reproduce. So a
/// malformed result is a PROTOCOL break, exactly as `PrepareOffsetFace` treats
/// its closure.
///
/// `prism` and `refusal` are mutually exclusive and exactly one must be non-null
/// — "both" and "neither" are refused here rather than represented.
pub fn parse_extract_prism_profile(
    result: &Value,
) -> Result<crate::dto::PrismProfileAnswerDto, String> {
    let prism = result.get("prism").filter(|v| !v.is_null());
    let refusal = result.get("refusal").filter(|v| !v.is_null());
    match (prism, refusal) {
        (Some(_), Some(_)) => Err(
            "ExtractPrismProfile: `prism` and `refusal` are mutually exclusive but both are \
             present"
                .into(),
        ),
        (None, None) => Err(
            "ExtractPrismProfile: exactly one of `prism` / `refusal` must be non-null, got \
             neither"
                .into(),
        ),
        (None, Some(r)) => Ok(crate::dto::PrismProfileAnswerDto::Refused(
            crate::dto::PrismRefusalDto {
                code: prism_str(r, "code", "refusal.code")?,
                message: prism_str(r, "message", "refusal.message")?,
                volume_ratio: r.get("volumeRatio").and_then(Value::as_f64),
            },
        )),
        (Some(p), None) => {
            let axis = match p.get("axis").and_then(Value::as_array) {
                Some(a) if a.len() == 3 => {
                    let mut out = [0.0; 3];
                    for (slot, v) in out.iter_mut().zip(a) {
                        *slot = v.as_f64().filter(|f| f.is_finite()).ok_or_else(|| {
                            "ExtractPrismProfile: `prism.axis` has a non-finite component"
                                .to_string()
                        })?;
                    }
                    out
                }
                _ => return Err("ExtractPrismProfile: `prism.axis` must be 3 numbers".into()),
            };
            // A bake is present only when the caller asked for one AND the worker
            // wrote it. `written:false` with a `path` means nothing landed, so
            // there is no digest to record.
            let bake = if result.get("written").and_then(Value::as_bool) == Some(true) {
                Some(crate::dto::PrismBakeDto {
                    bytes: result.get("bytes").and_then(Value::as_u64).ok_or_else(|| {
                        "ExtractPrismProfile: `written` is true but `bytes` is missing".to_string()
                    })?,
                    codec: prism_str(result, "codec", "codec")?,
                    format: u32::try_from(
                        result
                            .get("format")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| {
                                "ExtractPrismProfile: `written` is true but `format` is missing"
                                    .to_string()
                            })?,
                    )
                    .map_err(|_| "ExtractPrismProfile: `format` is out of range".to_string())?,
                    sha256: prism_str(result, "sha256", "sha256")?,
                })
            } else {
                None
            };
            Ok(crate::dto::PrismProfileAnswerDto::Prism(
                crate::dto::PrismProfileDto {
                    axis,
                    end_cap_topo_key: p
                        .get("endCap")
                        .and_then(|c| c.get("topoKey"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            "ExtractPrismProfile: `prism.endCap.topoKey` is missing".to_string()
                        })?
                        .to_string(),
                    length_mm: prism_finite(p, "lengthMm", "prism.lengthMm")?,
                    area_mm2: prism_finite(p, "areaMm2", "prism.areaMm2")?,
                    volume_ratio: prism_finite(p, "volumeRatio", "prism.volumeRatio")?,
                    outer_edge_count: prism_count(p, "outerEdgeCount")?,
                    inner_wire_count: prism_count(p, "innerWireCount")?,
                    bake,
                },
            ))
        }
    }
}

fn prism_str(v: &Value, key: &str, label: &str) -> Result<String, String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("ExtractPrismProfile: `{label}` is missing or empty"))
}

fn prism_finite(v: &Value, key: &str, label: &str) -> Result<f64, String> {
    v.get(key)
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
        .ok_or_else(|| format!("ExtractPrismProfile: `{label}` is missing or not finite"))
}

fn prism_count(v: &Value, key: &str) -> Result<u32, String> {
    v.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| format!("ExtractPrismProfile: `prism.{key}` is missing or out of range"))
}

/// `InspectStep.args` (SCHEMA §7.8): `{path, includeGeometry}`.
#[must_use]
pub fn inspect_step_args(path: &str, include_geometry: bool) -> Value {
    json!({ "path": path, "includeGeometry": include_geometry })
}

/// Parses an `InspectStep` result (SCHEMA §7.8) into a [`StepInspection`], WITHOUT
/// the `geometry` bin payload (the caller attaches it from the response tail).
///
/// Missing/mistyped scalars fall back to their neutral values (`0` / `""` / an
/// all-zero bbox) rather than failing: the probe already SUCCEEDED at the worker,
/// and the fields this parser tolerates losing are advisory display evidence. The
/// load-bearing ones are `solidCount`, `geometryCodec` and `geometryFormat`, and
/// all three are validated by the caller against what it actually does with them (a
/// zero `solidCount` means no bodies; an unknown codec or a format the worker
/// cannot read fails loudly at authoring / replay).
#[must_use]
pub fn parse_inspect_step(result: &Value) -> StepInspection {
    let vec3 = |v: Option<&Value>| -> [f64; 3] {
        let a = v.and_then(Value::as_array);
        let get = |i: usize| {
            a.and_then(|a| a.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        };
        [get(0), get(1), get(2)]
    };
    let bbox = result.get("bbox");
    StepInspection {
        solid_count: result
            .get("solidCount")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .min(usize::MAX as u64) as usize,
        source_unit: result
            .get("sourceUnit")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        bbox: (
            vec3(bbox.and_then(|b| b.get("min"))),
            vec3(bbox.and_then(|b| b.get("max"))),
        ),
        product_names: result
            .get("productNames")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|v| v.as_str().unwrap_or_default().to_string())
                    .collect()
            })
            .unwrap_or_default(),
        geometry_codec: result
            .get("geometryCodec")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        geometry_format: result
            .get("geometryFormat")
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32,
        diagnostics: result
            .get("diagnostics")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|d| {
                        (
                            d.get("code")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .into(),
                            d.get("message")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .into(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        geometry_bytes: None,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Checkpoints (SCHEMA §7.7)
// ─────────────────────────────────────────────────────────────────────────────

/// `SaveCheckpoint.args` (SCHEMA §7.7): `{stepIndex}`.
#[must_use]
pub fn save_checkpoint_args(step_index: usize) -> Value {
    json!({ "stepIndex": step_index })
}

/// `RestoreCheckpoint.args` (SCHEMA §7.7 + `workerEpoch` for D4 fencing +
/// `stepIndex` so the worker keys its in-session retained checkpoint).
///
/// The epoch comes from the request (i.e. from the plan), not from the manager: a
/// restore and the plan it seeds must fence against ONE epoch (VF-B4).
#[must_use]
pub fn restore_checkpoint_args(req: &RestoreRequest) -> Value {
    json!({
        "checkpointId": req.checkpoint.checkpoint_id.as_str(),
        "stepIndex": req.checkpoint.step_index,
        "expectedHistoryPrefixHash": req.expected_history_prefix_hash.as_str(),
        "workerEpoch": req.worker_epoch.0,
    })
}

/// Extracts the bytes of a named `bin` section from a resp's binary tail.
fn extract_bin_section(
    name: Option<&Value>,
    sections: &[BinSection],
    tail: &[u8],
) -> Result<Vec<u8>, String> {
    let name = name
        .and_then(Value::as_str)
        .ok_or("checkpoint artifact missing 'bin' name")?;
    let sec = sections
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| format!("checkpoint bin section {name:?} missing"))?;
    let (start, end) = (sec.off as usize, (sec.off + sec.len) as usize);
    tail.get(start..end)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| format!("checkpoint bin section {name:?} out of range"))
}

/// Parses a `SaveCheckpoint` resp + its binary tail into core
/// [`CheckpointArtifacts`] (SCHEMA §7.7). Envelope version axes come from the
/// emitted artifact envelope, including solver policy. The handshake fingerprint
/// validates provenance; it never stamps the current policy onto old bytes.
pub fn parse_save_checkpoint(
    result: &Value,
    sections: &[BinSection],
    tail: &[u8],
    occt_fingerprint: &str,
) -> Result<CheckpointArtifacts, String> {
    let step = result.get("stepIndex").and_then(Value::as_u64).unwrap_or(0) as usize;
    let history_prefix_hash = HistoryPrefixHash::new(
        result
            .get("historyPrefixHash")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    );
    let signatures = parse_signatures(result.get("signatures"));
    let mut artifacts = Vec::new();
    if let Some(arr) = result.get("artifacts").and_then(Value::as_array) {
        for a in arr {
            let body = parse_body_id(a.get("bodyId").and_then(Value::as_str).unwrap_or(""))?;
            let bytes = extract_bin_section(a.get("bin"), sections, tail)?;
            let envelope = super::checkpoint_result::parse_envelope(
                a,
                body,
                step,
                &history_prefix_hash,
                bytes.len(),
                occt_fingerprint,
            )?;
            artifacts.push(CheckpointArtifact { envelope, bytes });
        }
    }
    let element_map_partition = result
        .get("elementMapPartition")
        .and_then(|p| extract_bin_section(p.get("bin"), sections, tail).ok())
        .unwrap_or_default();
    Ok(CheckpointArtifacts {
        step,
        artifacts,
        element_map_partition,
        signatures,
        history_prefix_hash,
    })
}

/// The `(restored, drift_detected, snapshot_id)` a `RestoreCheckpoint` resp reports.
#[must_use]
pub fn parse_restore_checkpoint(result: &Value) -> (bool, bool, u64) {
    (
        result
            .get("restored")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        result
            .get("driftDetected")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        result
            .get("snapshotId")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// Error mapping (SCHEMA §8) — NeedsRepair is NEVER here.
// ─────────────────────────────────────────────────────────────────────────────

/// Maps a wire [`ErrorObject`] to the core [`EngineError`] taxonomy (SCHEMA §8).
#[must_use]
pub fn map_error(err: &ErrorObject) -> EngineError {
    // The RAW wire terminal, before the engine taxonomy folds `retriable` away
    // (SCHEMA §8) — the only place a worker error's own code/retriable is visible.
    tracing::debug!(
        code = ?err.code,
        retriable = err.retriable,
        message = %err.message,
        "worker error frame"
    );
    let diagnostic_value = match err.detail.as_ref() {
        Some(detail) if detail.is_object() => detail.get("diagnostics"),
        Some(_) => {
            tracing::warn!("worker error detail ignored: expected object");
            None
        }
        None => None,
    };
    let diagnostics = parse_diagnostics(diagnostic_value);
    let op = |code| EngineError::OpFailed {
        code,
        recoverable: true,
        message: err.message.clone(),
        diagnostics: diagnostics.clone(),
    };
    match err.code {
        ErrorCode::OpFailed => op(OpFailureCode::OpFailed),
        ErrorCode::RefUnresolved => op(OpFailureCode::RefUnresolved),
        ErrorCode::GeometryInvalid => op(OpFailureCode::GeometryInvalid),
        ErrorCode::Unsupported => op(OpFailureCode::Unsupported),
        ErrorCode::StalePreview => op(OpFailureCode::StalePreview),
        ErrorCode::Cancelled => EngineError::Cancelled,
        ErrorCode::ProtocolError => EngineError::Protocol {
            message: err.message.clone(),
        },
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Solver lane — Sketch → SCHEMA §7.4 wire (the Rust `WireSketch` translator)
// ─────────────────────────────────────────────────────────────────────────────

/// Translates a core [`Sketch`] into the `(plane, entities, constraints)` wire
/// JSON the worker's `WireSketch::translate` consumes (SCHEMA §7.3 entity /
/// constraint shapes, §7.4 solver lane).
///
/// The core model references points **by id** (a [`Line`](SketchEntity::Line)
/// stores its two endpoint ids, an [`Arc`](SketchEntity::Arc)/[`Circle`](SketchEntity::Circle)/
/// [`Ellipse`](SketchEntity::Ellipse) its center id); this maps 1:1 onto the
/// worker's `p0Ref`/`p1Ref` line form and (for arc/circle/ellipse) an inlined
/// center coordinate resolved from the center point.
///
/// An ellipse is **not** registered with PlaneGCS by the worker (deliberate
/// legacy parity), so an ellipse-bearing sketch reports naively-counted DOF —
/// see SCHEMA §7.4. It still forms regions and extrudes with a true
/// `Geom_Ellipse` boundary.
#[must_use]
pub fn sketch_wire(sketch: &Sketch) -> (Value, Value, Value) {
    // The EFFECTIVE frame (UX-2026-09-14 WP-1): a sketch whose host face moved is
    // edited and solved where it is DISPLAYED, not where it was authored. This is
    // the solver/projection lane only — the timeline record's plane comes from
    // `document_runtime::plane_ref_of`, which reads the AUTHORED
    // `Sketch::plane` and must keep doing so (it is inside the planner hash).
    // `Sketch::effective_plane` is the authored frame whenever no host has moved
    // the sketch, so every world/datum sketch is byte-identical to before.
    let effective = sketch.effective_plane();
    let plane = json!({
        "kind": plane_kind_str(sketch),
        "origin": [effective.origin.x, effective.origin.y, effective.origin.z],
        "xAxis": [effective.x_axis.x, effective.x_axis.y, effective.x_axis.z],
        "yAxis": [effective.y_axis.x, effective.y_axis.y, effective.y_axis.z],
        "normal": [effective.normal.x, effective.normal.y, effective.normal.z],
    });
    let entities: Vec<Value> = sketch
        .entities()
        .iter()
        .filter_map(|e| wire_entity(sketch, e))
        .collect();
    let constraints: Vec<Value> = sketch.constraints().iter().map(wire_constraint).collect();
    (plane, Value::Array(entities), Value::Array(constraints))
}

/// `SketchUpsert.args` (SCHEMA §7.4) for a core [`Sketch`].
#[must_use]
pub fn sketch_upsert_args(sketch: &Sketch) -> Value {
    let (plane, entities, constraints) = sketch_wire(sketch);
    json!({
        "sketchId": sketch.id.to_string(),
        "plane": plane,
        "entities": entities,
        "constraints": constraints,
    })
}

/// What the pointer grabbed (SCHEMA §7.4 `BeginGesture.drag.kind`). The tokens are
/// camelCase and matched EXACTLY by the worker's `parse_drag_kind` — an unknown one
/// is `OP_FAILED` there, never degraded to `point` (degrading would move a handle
/// the user never grabbed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragKind {
    /// One point handle — the pre-SP-2 gesture, wire-identical to it.
    Point,
    /// An arc endpoint: reshapes radius + the swept angle, center held.
    ArcEnd,
    /// A curve's radius parameter (moves no point).
    Radius,
    /// Every point an entity owns (translates the whole entity).
    EntityBody,
}

impl DragKind {
    /// The exact wire token.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Point => "point",
            Self::ArcEnd => "arcEnd",
            Self::Radius => "radius",
            Self::EntityBody => "entityBody",
        }
    }

    /// Parses a wire token STRICTLY — an unknown token is `None`, and the caller
    /// MUST reject it rather than fall back to [`Point`](Self::Point) (§7.4).
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "point" => Some(Self::Point),
            "arcEnd" => Some(Self::ArcEnd),
            "radius" => Some(Self::Radius),
            "entityBody" => Some(Self::EntityBody),
            _ => None,
        }
    }
}

/// The resolved `BeginGesture.drag` target (SCHEMA §7.4).
///
/// `role` is a `&'static str` on purpose: the only legal values are the five §7.4
/// tokens, so the api layer must MAP a client string onto one (rejecting anything
/// else) instead of forwarding it — an unresolvable role is `REF_UNRESOLVED` at the
/// worker, and a typo must fail at the boundary, not silently ride the wire.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GestureTarget {
    /// What the pointer grabbed.
    pub kind: DragKind,
    /// The grabbed entity (the point itself for [`DragKind::Point`]).
    pub entity: EntityId,
    /// `start`|`end`|`center`|`p0`|`p1`; REQUIRED for [`DragKind::ArcEnd`].
    pub role: Option<&'static str>,
    /// Pointer-down position in sketch-plane coordinates. The worker derives the
    /// per-kind offset from it ONCE, at `BeginGesture`, so a gesture cannot drift.
    pub grab: Option<[f64; 2]>,
}

impl GestureTarget {
    /// The plain point drag — the default when a client sends no `target`, and the
    /// one kind that keeps the pre-SP-2 wire form byte for byte.
    #[must_use]
    pub const fn point(entity: EntityId) -> Self {
        Self {
            kind: DragKind::Point,
            entity,
            role: None,
            grab: None,
        }
    }
}

/// `BeginGesture.args` (SCHEMA §7.4). `drag_point` is the point entity being
/// dragged — its wire handle is its uuid (points register under their id).
///
/// `target` names WHAT the pointer grabbed. [`DragKind::Point`] emits the
/// pre-SP-2 form **verbatim** (`drag.pointId` + the bare top-level `pointId`, no
/// `kind` key): §7.4 resolves those first and lets `pointId` win on the point
/// path, so the legacy request stays byte-identical and `target.entity` is not
/// consulted there. Every other kind emits `drag.{kind, entity[, role][, grab]}`
/// and drops both legacy keys — a `pointId` riding along with `kind: "radius"`
/// would be ignored by the worker anyway, and emitting it would only invite a
/// reader to degrade the gesture to a point drag.
///
/// `solver_policy_hash` is RESERVED wire plumbing: always `""` today (the sole
/// caller, `DocumentRuntime::begin_gesture`, hard-codes it) and never read by the
/// worker's `SolverLane::on_begin`. Kept for future solver-policy pinning
/// (client/worker solver-version mismatch guard) — do not remove; the wire slot
/// is part of the §7.4 args shape. Tracked backlog item, no consumer yet.
#[must_use]
pub fn begin_gesture_args(
    sketch_id: &str,
    sketch_revision: u64,
    gesture_id: u64,
    drag_point: EntityId,
    target: &GestureTarget,
    solver_policy_hash: &str,
) -> Value {
    if target.kind == DragKind::Point {
        let mut args = json!({
            "sketchId": sketch_id,
            "sketchRevision": sketch_revision,
            "gestureId": gesture_id,
            "solverPolicyHash": solver_policy_hash,
            "drag": { "pointId": drag_point.to_string() },
            "pointId": drag_point.to_string(),
        });
        if let Some(grab) = target.grab {
            args["drag"]["grab"] = json!(grab);
        }
        return args;
    }
    let mut drag = json!({
        "kind": target.kind.wire(),
        "entity": target.entity.to_string(),
    });
    if let Some(role) = target.role {
        drag["role"] = json!(role);
    }
    if let Some([x, y]) = target.grab {
        drag["grab"] = json!([x, y]);
    }
    json!({
        "sketchId": sketch_id,
        "sketchRevision": sketch_revision,
        "gestureId": gesture_id,
        "solverPolicyHash": solver_policy_hash,
        "drag": drag,
    })
}

/// `SolveDrag.args` (SCHEMA §7.4) — latest-wins incremental solve.
#[must_use]
pub fn solve_drag_args(gesture_id: u64, seq: u64, drag_point: EntityId, target: [f64; 2]) -> Value {
    json!({
        "gestureId": gesture_id,
        "seq": seq,
        "pointId": drag_point.to_string(),
        "target": [target[0], target[1]],
    })
}

/// `EndGesture.args` (SCHEMA §7.4) — pointer-up final exact solve.
#[must_use]
pub fn end_gesture_args(gesture_id: u64, final_target: Option<[f64; 2]>) -> Value {
    let mut args = json!({ "gestureId": gesture_id });
    if let Some(t) = final_target {
        args["commit"] = json!({ "finalTarget": [t[0], t[1]] });
    }
    args
}

/// `SketchRegions.args` (SCHEMA §7.4).
#[must_use]
pub fn sketch_regions_args(sketch_id: &str) -> Value {
    json!({ "sketchId": sketch_id })
}

/// Parses a `SketchUpsert`/`EndGesture` solve result into a [`SketchUpsertDto`].
/// `EndGesture` also carries a `positions` map (changed points since the gesture
/// began); `SketchUpsert` carries exact corrections relative to the request.
///
/// `SketchUpsert` reports the solve `state` (the four PascalCase tokens) directly;
/// `EndGesture` reports a drag `status` (`success`|`partial`|`conflicting`) + `dof`
/// instead, so the solve status is **derived** (`conflicting` ⇒ `Conflicting`, else
/// `dof == 0` ⇒ `FullyConstrained` else `UnderConstrained`).
#[must_use]
pub fn parse_sketch_upsert(sketch_id: &str, result: &Value) -> SketchUpsertDto {
    let dof = parse_dof(result);
    let status = if let Some(state) = result.get("state").and_then(Value::as_str) {
        SketchSolveStatus::parse(state)
    } else {
        match result.get("status").and_then(Value::as_str) {
            Some("conflicting") => SketchSolveStatus::Conflicting,
            _ if dof == 0 => SketchSolveStatus::FullyConstrained,
            _ => SketchSolveStatus::UnderConstrained,
        }
    };
    SketchUpsertDto {
        sketch_id: sketch_id.to_string(),
        sketch_revision: result
            .get("sketchRevision")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        dof,
        status,
        // SketchUpsert + EndGesture both carry `conflicting` (SCHEMA §7.4); absent
        truth: super::sketch_truth::parse(result).unwrap_or_default(),
        // (legacy worker) ⇒ empty, strict back/forward compat.
        conflicting: str_array(result.get("conflicting")),
        solved_positions: parse_positions(result.get("positions")),
        // Additive since SP-2 (§7.4): a pre-SP-2 worker omits it ⇒ empty.
        solved_curves: parse_curves(result.get("curves")),
        entity_states: parse_entity_states(result.get("entityStates")),
    }
}

/// Strict authoritative upsert boundary; legacy omitted corrections remain legal.
pub fn parse_sketch_upsert_checked(
    sketch: &Sketch,
    result: &Value,
) -> Result<SketchUpsertDto, String> {
    super::sketch_result::validate_wire(sketch, result)?;
    super::sketch_truth::parse(result)?;
    let mut solved = parse_sketch_upsert(&sketch.id.to_string(), result);
    solved.solved_curves.retain(|_, curve| {
        curve.radius.is_some() || curve.start_angle.is_some() || curve.end_angle.is_some()
    });
    super::sketch_result::adopted(sketch, &solved)?;
    Ok(solved)
}

/// End preserves the existing geometry channels, but exact truth cannot silently
/// degrade to a legacy empty result when the worker sends malformed metadata.
pub fn parse_sketch_upsert_truth_checked(
    sketch_id: &str,
    result: &Value,
) -> Result<SketchUpsertDto, String> {
    let truth = super::sketch_truth::parse(result)?;
    let mut solved = parse_sketch_upsert(sketch_id, result);
    solved.truth = truth;
    Ok(solved)
}

/// Parses a `BeginGesture` result into a [`BeginGestureDto`]. `requested_gesture_id`
/// is the id this client asked for, used only when the worker echoes none.
#[must_use]
pub fn parse_begin_gesture(requested_gesture_id: u64, result: &Value) -> BeginGestureDto {
    BeginGestureDto {
        point_offset: result
            .get("pointOffset")
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        positions: parse_positions(result.get("positions")),
        curves: parse_curves(result.get("curves")),
        gesture_id: result
            .get("gestureId")
            .and_then(Value::as_u64)
            .unwrap_or(requested_gesture_id),
        ready: result
            .get("ready")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        entity_states: parse_entity_states(result.get("entityStates")),
    }
}

/// Parses a `SolveDrag` result into a [`DragSolveDto`]. A stale `seq` may come
/// back `status:"superseded"` (latest-wins) — the caller tolerates it and drops
/// the (empty) positions.
#[must_use]
pub fn parse_solve_drag(result: &Value) -> DragSolveDto {
    let status = result
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("success")
        .to_string();
    DragSolveDto {
        gesture_id: result.get("gestureId").and_then(Value::as_u64).unwrap_or(0),
        seq: result.get("seq").and_then(Value::as_u64).unwrap_or(0),
        superseded: status == "superseded",
        diagnostics: result
            .get("diagnostics")
            .map(|value| parse_diagnostics(Some(value))),
        status,
        dof: parse_dof(result),
        conflicting: str_array(result.get("conflicting")),
        positions: parse_positions(result.get("positions")),
        curves: parse_curves(result.get("curves")),
        solve_micros: result
            .get("solveMicros")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

/// Parses a `SketchRegions` result + its response binary tail into region DTOs.
/// Malformed metadata or geometry is a protocol failure, never an empty/partial
/// successful result.
///
/// # Errors
/// A protocol-contract reason for missing fields, invalid bins, or invalid
/// triangulation.
pub fn parse_sketch_regions(
    expected_sketch_id: &str,
    result: &Value,
    bin_sections: &[BinSection],
    tail: &[u8],
) -> Result<crate::dto::FinishSketchDto, String> {
    let region_identity_version = validate_sketch_region_header(expected_sketch_id, result)?;
    let regions = result
        .get("regions")
        .and_then(Value::as_array)
        .ok_or("SketchRegions: missing/invalid regions array")?;
    if regions.is_empty() {
        if bin_sections.is_empty() && tail.is_empty() {
            return Ok(crate::dto::FinishSketchDto {
                diagnostics: parse_diagnostics(result.get("diagnostics")),
                region_identity_version,
                regions: Vec::new(),
            });
        }
        return Err("SketchRegions: empty regions must have empty binary data".into());
    }

    let sections = validate_bin_sections("SketchRegions", bin_sections, tail)?;
    let mut region_ids = HashSet::with_capacity(regions.len());
    let mut referenced_bins = HashSet::with_capacity(regions.len());
    let mut parsed = Vec::with_capacity(regions.len());
    for (index, region) in regions.iter().enumerate() {
        let (dto, bin) = parse_sketch_region(index, region, &sections, tail)?;
        if !region_ids.insert(dto.region_id.clone()) {
            return Err(format!(
                "SketchRegions: duplicate regionId {:?}",
                dto.region_id
            ));
        }
        if !referenced_bins.insert(bin.clone()) {
            return Err(format!("SketchRegions: binary section {bin:?} reused"));
        }
        parsed.push(dto);
    }
    reject_unreferenced_sections("SketchRegions", &sections, &referenced_bins)?;
    Ok(crate::dto::FinishSketchDto {
        diagnostics: parse_diagnostics(result.get("diagnostics")),
        region_identity_version,
        regions: parsed,
    })
}

fn validate_sketch_region_header(expected_sketch_id: &str, result: &Value) -> Result<u32, String> {
    let sketch_id = result
        .get("sketchId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("SketchRegions: missing/invalid sketchId")?;
    if sketch_id != expected_sketch_id {
        return Err(format!(
            "SketchRegions: sketchId mismatch; expected {expected_sketch_id:?}, got {sketch_id:?}"
        ));
    }
    result
        .get("sketchRevision")
        .and_then(Value::as_u64)
        .ok_or("SketchRegions: missing/invalid sketchRevision")?;
    let version = result
        .get("regionIdentityVersion")
        .and_then(Value::as_u64)
        .ok_or("SketchRegions: missing/invalid regionIdentityVersion")?;
    if !matches!(version, 2 | 3) {
        return Err(format!(
            "SketchRegions: unsupported regionIdentityVersion {version}; expected 2 or 3"
        ));
    }
    Ok(version as u32)
}

fn parse_sketch_region(
    index: usize,
    region: &Value,
    sections: &HashMap<&str, &BinSection>,
    tail: &[u8],
) -> Result<(SketchRegionDto, String), String> {
    let context = format!("SketchRegions: region[{index}]");
    let region_id = required_nonempty_string(region.get("regionId"), &context, "regionId")?;
    let outer_loop =
        required_nonempty_string_array(region.get("outerLoop"), &context, "outerLoop")?;
    let holes = parse_region_holes(region.get("holes"), &context)?;
    let (triangles, bin) = parse_preview_triangles(
        region.get("previewTriangles"),
        holes.len(),
        sections,
        tail,
        &context,
    )?;
    Ok((
        SketchRegionDto {
            region_id,
            outer_loop,
            holes,
            preview_triangles: Some(triangles),
        },
        bin,
    ))
}

fn parse_region_holes(value: Option<&Value>, context: &str) -> Result<Vec<Vec<String>>, String> {
    let holes = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{context}: missing/invalid holes array"))?;
    holes
        .iter()
        .enumerate()
        .map(|(index, hole)| {
            required_nonempty_string_array(Some(hole), context, &format!("holes[{index}]"))
        })
        .collect()
}

fn required_nonempty_string_array(
    value: Option<&Value>,
    context: &str,
    field: &str,
) -> Result<Vec<String>, String> {
    let values = value
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{context}: missing/invalid {field} array"))?;
    if values.is_empty() {
        return Err(format!("{context}: {field} must not be empty"));
    }
    values
        .iter()
        .map(|value| required_nonempty_string(Some(value), context, field))
        .collect()
}

fn required_nonempty_string(
    value: Option<&Value>,
    context: &str,
    field: &str,
) -> Result<String, String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{context}: missing/invalid {field} string"))
}

// ─────────────────────────────────────────────────────────────────────────────
// Element identity (SCHEMA §7.5) — Acquire / Bind / Resolve
// ─────────────────────────────────────────────────────────────────────────────

/// `AcquireElementIds.args` (SCHEMA §7.5) — promote TopoKeys to persistent ids.
#[must_use]
pub fn acquire_element_ids_args(req: &AcquireRequest) -> Value {
    let picks: Vec<Value> = req
        .picks
        .iter()
        .map(|p| {
            let mut o = json!({ "topoKey": p.topo_key.as_str() });
            if let Some(anchor) = &p.anchor {
                o["anchor"] = anchor_to_wire(anchor);
            }
            o
        })
        .collect();
    json!({
        "snapshotId": req.snapshot_id.0,
        "bodyId": body_id_wire(req.body),
        "picks": picks,
    })
}

/// `BindElementIds.args` (SCHEMA §7.5) — snapshot-fenced, all-or-nothing
/// installation of Rust-minted ids into the authoritative worker head.
#[must_use]
pub fn bind_element_ids_args(req: &BindElementIdsRequest) -> Value {
    let bindings: Vec<Value> = req
        .bindings
        .iter()
        .map(|binding| {
            let mut value = json!({
                "bodyId": body_id_wire(binding.body),
                "topoKey": binding.topo_key.as_str(),
                "elementId": binding.element_id.as_str(),
                "kind": element_kind_str(binding.kind),
            });
            if let Some(anchor) = &binding.anchor {
                value["anchor"] = anchor_to_wire(anchor);
            }
            if let Some(identity) = &binding.import_source_identity {
                let mut encoded = serde_json::to_value(identity).expect("identity serialization");
                to_wire_body_form(&mut encoded);
                value["importSourceIdentity"] = encoded;
            }
            value
        })
        .collect();
    json!({ "snapshotId": req.snapshot_id.0, "bindings": bindings })
}

/// Validates the worker's exact, order-preserving binding echo. A successful
/// response is the promotion commit point: every id is now directly queryable.
pub fn validate_bind_element_ids_result(
    req: &BindElementIdsRequest,
    result: &Value,
) -> Result<(), String> {
    let bound = result
        .get("bound")
        .and_then(Value::as_array)
        .ok_or_else(|| "BindElementIds: missing bound array".to_string())?;
    if bound.len() != req.bindings.len() {
        return Err(format!(
            "BindElementIds: expected {} bindings, got {}",
            req.bindings.len(),
            bound.len()
        ));
    }
    for (index, (actual, expected)) in bound.iter().zip(&req.bindings).enumerate() {
        let matches = actual.get("bodyId").and_then(Value::as_str)
            == Some(body_id_wire(expected.body).as_str())
            && actual.get("topoKey").and_then(Value::as_str) == Some(expected.topo_key.as_str())
            && actual.get("elementId").and_then(Value::as_str)
                == Some(expected.element_id.as_str())
            && actual.get("kind").and_then(Value::as_str) == Some(element_kind_str(expected.kind));
        if !matches {
            return Err(format!("BindElementIds: mismatched bound[{index}]"));
        }
    }
    Ok(())
}

/// `QueryElement` args (SCHEMA §7.5) — look an element up inside a snapshot.
#[must_use]
pub fn query_element_args(snapshot: SnapshotId, body: BodyId, element: &str) -> Value {
    json!({
        "snapshotId": snapshot.0,
        // The worker's BodyStore is keyed `body_<uuid>` — the same wire-form rule
        // every other body-bearing param follows (M2-R).
        "bodyId": body_id_wire(body),
        "elementId": element,
    })
}

/// `QueryElement` args in the SCHEMA §7.5 **`{topoKey, bodyId}`** form.
///
/// `elementId` is deliberately ABSENT, not empty: the worker branches on the
/// PRESENCE of the key and returns early on that path, so including it would
/// shadow the topoKey lookup entirely.
#[must_use]
pub fn query_element_by_topo_key_args(snapshot: SnapshotId, body: BodyId, topo_key: &str) -> Value {
    json!({
        "snapshotId": snapshot.0,
        "bodyId": body_id_wire(body),
        "topoKey": topo_key,
    })
}

/// Parses a `QueryElement` result. `None` when the element is absent from the
/// snapshot (`present: false`), so a stale pick reads as "gone", not as a face at
/// the origin.
#[must_use]
pub fn parse_query_element(result: &Value) -> Option<crate::dto::ElementInfoDto> {
    if result.get("present").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let d = result.get("descriptor");
    let vec3 = |key: &str, fallback: [f64; 3]| -> [f64; 3] {
        d.and_then(|d| d.get(key))
            .and_then(Value::as_array)
            .filter(|a| a.len() >= 3)
            .map(|a| {
                let g = |i: usize| a[i].as_f64().unwrap_or(0.0);
                [g(0), g(1), g(2)]
            })
            .unwrap_or(fallback)
    };
    let str_at = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let num_at = |key: &str, fallback: f64| -> f64 {
        d.and_then(|d| d.get(key))
            .and_then(Value::as_f64)
            .unwrap_or(fallback)
    };
    Some(crate::dto::ElementInfoDto {
        element_id: str_at("elementId"),
        topo_key: str_at("topoKey"),
        body_id: str_at("bodyId"),
        kind: str_at("kind"),
        surface_type: d
            .and_then(|d| d.get("surfaceType"))
            .and_then(Value::as_i64)
            // -1, not 0: 0 IS `GeomAbs_Plane`, so a missing descriptor must never
            // read as "this is a plane".
            .unwrap_or(-1),
        // Same rule for the curve type: 0 IS `GeomAbs_Line`.
        curve_type: d
            .and_then(|d| d.get("curveType"))
            .and_then(Value::as_i64)
            .unwrap_or(-1),
        center: vec3("center", [0.0, 0.0, 0.0]),
        normal: vec3("normal", [0.0, 0.0, 1.0]),
        has_normal: d
            .and_then(|d| d.get("hasNormal"))
            .and_then(Value::as_bool)
            .unwrap_or(false),
        // The worker has always emitted these (ElementMapPartition::descriptor_to_json);
        // MEASURE V1a is the first consumer, so they stop being dropped here.
        // 0.0 is the honest absence value for both — a measurement UI shows
        // "0 mm²" rather than a fabricated size.
        size: num_at("size", 0.0),
        magnitude: num_at("magnitude", 0.0),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Interactive surface classification (SCHEMA §7.5 `ClassifyElement`; Component
// Library WP-0.1)
// ─────────────────────────────────────────────────────────────────────────────

/// `ClassifyElement` args, addressed by ElementId (SCHEMA §7.5).
///
/// No `snapshotId` — unlike `QueryElement`'s pick-time addressing (Invariant
/// 4), this verb serves a continuously re-issued LIVE hover query and always
/// reads the current head, same as `QueryMassProperties`.
#[must_use]
pub fn classify_element_args(body: BodyId, element: &str) -> Value {
    json!({
        "bodyId": body_id_wire(body),
        "elementId": element,
    })
}

/// `ClassifyElement` args, addressed by `{bodyId, topoKey}` — the form a live
/// raycast pick naturally has BEFORE any ElementId promotion.
#[must_use]
pub fn classify_element_by_topo_key_args(body: BodyId, topo_key: &str) -> Value {
    json!({
        "bodyId": body_id_wire(body),
        "topoKey": topo_key,
    })
}

/// Parses a `ClassifyElement` result. `None` when the reference does not
/// resolve against the current head (`present: false`) — an ANSWER, not an
/// error, matching `ProjectFaceBoundary`'s convention.
#[must_use]
pub fn parse_classify_element(result: &Value) -> Option<crate::dto::ClassifyElementDto> {
    if result.get("present").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let str_at = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let vec3 = |o: &Value, key: &str| -> Option<[f64; 3]> {
        o.get(key)
            .and_then(Value::as_array)
            .filter(|a| a.len() == 3)
            .and_then(|a| {
                let value = [a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?];
                value.iter().all(|v| v.is_finite()).then_some(value)
            })
    };
    let frame = result.get("frame").and_then(|f| {
        Some(crate::dto::ClassifyElementFrameDto {
            origin: vec3(f, "origin")?,
            normal: vec3(f, "normal"),
            axis: vec3(f, "axis"),
            radius: f.get("radius").and_then(Value::as_f64),
            // WP-I (SCHEMA §7.5). OPTIONAL and closed: an absent key and a token
            // this build does not know are the SAME answer — "not measured" —
            // and both drop to `None`. Echoing an unknown token would put a
            // value the UI has no branch for in front of the user.
            sidedness: f
                .get("sidedness")
                .and_then(Value::as_str)
                .filter(|s| *s == "pin" || *s == "hole")
                .map(str::to_string),
        })
    });
    Some(crate::dto::ClassifyElementDto {
        kind: str_at("kind"),
        surface_type: str_at("surfaceType"),
        curve_type: str_at("curveType"),
        frame,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Mass properties (SCHEMA §7.5 `QueryMassProperties`; WP-C1)
// ─────────────────────────────────────────────────────────────────────────────

/// `QueryMassProperties` args (SCHEMA §7.5).
///
/// `snapshotId` is deliberately ABSENT: the verb reads the worker's current head
/// copy and a body id is durable across snapshots, so there is nothing for a
/// snapshot stamp to disambiguate. Sending one would imply a per-snapshot lookup
/// the worker does not perform.
#[must_use]
pub fn query_mass_properties_args(body: BodyId) -> Value {
    json!({ "bodyId": body_id_wire(body) })
}

/// Parses a `QueryMassProperties` result into a [`crate::dto::MassPropertiesDto`].
///
/// `body_id` is the CALLER's own string rather than anything off the wire: the
/// worker keys its store by `body_<uuid>` and the frontend speaks its own form,
/// and echoing the caller's is what keeps the DTO addressable by the id that was
/// asked about.
///
/// # Errors
/// Returns the offending field name when a required number/array is missing or
/// malformed. A mass reading has no honest default — a fabricated `0` would
/// render as a real "0 mm³" measurement — so this never falls back.
pub fn parse_mass_properties(
    body_id: String,
    result: &Value,
) -> Result<crate::dto::MassPropertiesDto, String> {
    let num = |key: &str| -> Result<f64, String> {
        result
            .get(key)
            .and_then(Value::as_f64)
            .ok_or_else(|| format!("QueryMassProperties: missing/invalid {key:?}"))
    };
    let vec3 = |value: Option<&Value>, what: &str| -> Result<[f64; 3], String> {
        let a = value
            .and_then(Value::as_array)
            .filter(|a| a.len() == 3)
            .ok_or_else(|| format!("QueryMassProperties: {what} is not a 3-array"))?;
        let mut out = [0.0f64; 3];
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = a[i]
                .as_f64()
                .ok_or_else(|| format!("QueryMassProperties: {what}[{i}] is not a number"))?;
        }
        Ok(out)
    };

    let axes_raw = result
        .get("principalAxes")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 3)
        .ok_or_else(|| "QueryMassProperties: principalAxes is not a 3-array".to_string())?;
    let mut principal_axes = [[0.0f64; 3]; 3];
    for (i, row) in principal_axes.iter_mut().enumerate() {
        *row = vec3(Some(&axes_raw[i]), &format!("principalAxes[{i}]"))?;
    }

    Ok(crate::dto::MassPropertiesDto {
        body_id,
        volume: num("volume")?,
        surface_area: num("surfaceArea")?,
        centroid: vec3(result.get("centroid"), "centroid")?,
        principal_moments: vec3(result.get("principalMoments"), "principalMoments")?,
        principal_axes,
    })
}

/// `QueryBodyTopology` args (SCHEMA §7.5).
#[must_use]
pub fn query_body_topology_args(body: BodyId) -> Value {
    json!({ "bodyId": body_id_wire(body) })
}

/// Parses exact BRep topology counts. No default is honest here: a malformed
/// result must not masquerade as an empty body.
pub fn parse_body_topology(
    body_id: String,
    result: &Value,
) -> Result<crate::dto::BodyTopologyDto, String> {
    let count = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .ok_or_else(|| format!("QueryBodyTopology: missing/invalid {key:?}"))
    };
    Ok(crate::dto::BodyTopologyDto {
        body_id,
        solid_count: count("solidCount")?,
        face_count: count("faceCount")?,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Host-face boundary projection (SCHEMA §7.6 `ProjectFaceBoundary`)
// ─────────────────────────────────────────────────────────────────────────────

/// The addressing rung this request uses (SCHEMA §7.6): `elementId`, **else**
/// `{bodyId, topoKey}`.
///
/// The two are mutually exclusive on the wire, not merely preferred: the worker
/// branches on the PRESENCE of `elementId` (`FaceProjection.cpp resolve_seed`) and
/// answers `present:false` when that branch misses, so shipping both would let a
/// stale elementId shadow a perfectly good topoKey.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceAddress<'a> {
    /// The `elementId` branch — partition entry → `(bodyId, topoKey)` → sub-shape.
    ElementId(&'a str),
    /// The `{bodyId, topoKey}` branch — resolves against the body shape directly.
    TopoKey(&'a str),
}

impl FaceAddress<'_> {
    /// Renders this rung into `args`, writing exactly ONE of the two keys.
    fn write_into(self, args: &mut Value) {
        match self {
            Self::ElementId(id) => args["elementId"] = Value::String(id.to_string()),
            Self::TopoKey(key) => args["topoKey"] = Value::String(key.to_string()),
        }
    }
}

/// Which faces the projection covers (SCHEMA §7.6 `scope`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectionScope {
    /// The seed face alone.
    FaceOnly,
    /// The seed face plus every other face of the same body coplanar with the
    /// supplied plane (the wire default).
    #[default]
    CoplanarBody,
}

impl ProjectionScope {
    /// The wire token.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::FaceOnly => "faceOnly",
            Self::CoplanarBody => "coplanarBody",
        }
    }
}

/// `ProjectFaceBoundary` args for the **first** handshake round-trip (SCHEMA §7.6
/// `frameOnly`): the caller has no basis yet, so it asks only for the kernel-exact
/// frame. `plane`/`scope` are IGNORED in this mode and are deliberately not sent.
#[must_use]
pub fn project_face_boundary_frame_args(
    snapshot: SnapshotId,
    body: BodyId,
    address: FaceAddress<'_>,
) -> Value {
    let mut args = json!({
        "snapshotId": snapshot.0,
        // The worker's BodyStore is keyed `body_<uuid>` — the same wire-form rule
        // every other body-bearing param follows (M2-R). Required by BOTH rungs:
        // the elementId branch overwrites it from the partition entry, the topoKey
        // branch resolves against it.
        "bodyId": body_id_wire(body),
        "frameOnly": true,
    });
    address.write_into(&mut args);
    args
}

/// `ProjectFaceBoundary` args for the **second** round-trip: the real projection,
/// expressed in the basis Rust built from the `frameOnly` frame.
///
/// `plane` is INPUT and AUTHORITATIVE (SCHEMA §7.6) — every returned `at` and every
/// arc/circle centre is in ITS UV, and `coplanarBody` membership is tested against
/// IT, not against the seed face's own frame. `options` is omitted so the worker's
/// documented defaults apply.
#[must_use]
pub fn project_face_boundary_args(
    snapshot: SnapshotId,
    body: BodyId,
    address: FaceAddress<'_>,
    plane: &SketchPlane,
    scope: ProjectionScope,
) -> Value {
    let mut args = json!({
        "snapshotId": snapshot.0,
        "bodyId": body_id_wire(body),
        "frameOnly": false,
        "plane": {
            "origin": [plane.origin.x, plane.origin.y, plane.origin.z],
            "xAxis": [plane.x_axis.x, plane.x_axis.y, plane.x_axis.z],
            "yAxis": [plane.y_axis.x, plane.y_axis.y, plane.y_axis.z],
            "normal": [plane.normal.x, plane.normal.y, plane.normal.z],
        },
        "scope": scope.wire(),
    });
    address.write_into(&mut args);
    args
}

/// Reads a `[x, y, z]` wire vector, rejecting a wrong shape or a non-finite
/// component (SCHEMA §4).
fn projection_vec3(value: Option<&Value>, what: &str) -> Result<Vec3, String> {
    let a = value
        .and_then(Value::as_array)
        .filter(|a| a.len() == 3)
        .ok_or_else(|| format!("ProjectFaceBoundary: {what} must be a 3-number array"))?;
    let g = |i: usize| -> Result<f64, String> {
        a[i].as_f64()
            .ok_or_else(|| format!("ProjectFaceBoundary: {what}[{i}] is not a number"))
    };
    Vec3::new(g(0)?, g(1)?, g(2)?)
        .ok_or_else(|| format!("ProjectFaceBoundary: {what} has a non-finite component"))
}

/// Parses the mandatory `exact` frame (SCHEMA §7.6 — always present when
/// `present`, in BOTH modes).
fn parse_exact_frame(result: &Value) -> Result<FaceFrame, String> {
    let exact = result
        .get("exact")
        .ok_or_else(|| "ProjectFaceBoundary: present:true without an `exact` frame".to_string())?;
    Ok(FaceFrame {
        origin: projection_vec3(exact.get("origin"), "exact.origin")?,
        normal: projection_vec3(exact.get("normal"), "exact.normal")?,
        // OPTIONAL and additive: absent means the worker could produce no point it
        // could classify on the face. Present-but-malformed is a protocol break, not
        // a miss — defaulting it would freeze a fabricated anchor.
        anchor: match exact.get("anchor") {
            None | Some(Value::Null) => None,
            some => Some(projection_vec3(some, "exact.anchor")?),
        },
    })
}

/// True when the result says the reference did not resolve (`present:false`).
///
/// `present` is required; a response missing it is malformed, and treating that
/// as "absent" would silently swallow a protocol break.
fn projection_present(result: &Value) -> Result<bool, String> {
    result
        .get("present")
        .and_then(Value::as_bool)
        .ok_or_else(|| "ProjectFaceBoundary: result is missing `present`".to_string())
}

/// Parses a `frameOnly` result. `Ok(None)` = `present:false` (a stale or absent
/// reference is an ANSWER, not an error — SCHEMA §7.6).
///
/// # Errors
/// A human-readable reason when the frame is missing or malformed (the caller
/// surfaces it as `PROTOCOL_ERROR`; a malformed frame must never be defaulted —
/// a fabricated `(0,0,0)/(0,0,1)` would sketch on the world XY plane and look
/// plausible).
pub fn parse_project_face_boundary_frame(result: &Value) -> Result<Option<FaceFrame>, String> {
    if !projection_present(result)? {
        return Ok(None);
    }
    parse_exact_frame(result).map(Some)
}

/// Resolves a response-local `p<N>` ref (SCHEMA §7.6) to an index into this
/// response's `points[]`. Refs are 0-based, scoped to ONE response, and are NOT
/// `ElementId`s — a ref that does not resolve is a protocol break, not a miss.
fn parse_point_ref(entity: &Value, field: &str, points: usize) -> Result<usize, String> {
    let raw = entity
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("ProjectFaceBoundary: entity is missing {field}"))?;
    let index: usize = raw
        .strip_prefix('p')
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| format!("ProjectFaceBoundary: {field} {raw:?} is not a `p<N>` ref"))?;
    if index >= points {
        return Err(format!(
            "ProjectFaceBoundary: {field} {raw:?} is out of range ({points} points in this response)"
        ));
    }
    Ok(index)
}

/// Reads a required finite number off an entity.
fn projection_number(entity: &Value, field: &str) -> Result<f64, String> {
    entity
        .get(field)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| format!("ProjectFaceBoundary: entity {field} must be a finite number"))
}

/// Parses a full `ProjectFaceBoundary` result into the pure core payload
/// [`ProjectionPayload`] the translator consumes. `Ok(None)` = `present:false`.
///
/// Every `p<N>` ref is resolved and bounds-checked HERE, so the pure translator
/// downstream never has to reason about wire shape.
///
/// # Errors
/// A human-readable reason for any malformed field. There is no lenient path: a
/// dropped boundary curve would produce an open profile that silently fails to
/// form a region later, far from the cause.
pub fn parse_project_face_boundary(result: &Value) -> Result<Option<ProjectionPayload>, String> {
    if !projection_present(result)? {
        return Ok(None);
    }
    let exact = parse_exact_frame(result)?;

    let mut points = Vec::new();
    for (i, p) in result
        .get("points")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let at = p
            .get("at")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 2)
            .ok_or_else(|| {
                format!("ProjectFaceBoundary: points[{i}].at must be a 2-number array")
            })?;
        let g = |k: usize| -> Result<f64, String> {
            at[k]
                .as_f64()
                .ok_or_else(|| format!("ProjectFaceBoundary: points[{i}].at[{k}] is not a number"))
        };
        points.push(
            Vec2::new(g(0)?, g(1)?)
                .ok_or_else(|| format!("ProjectFaceBoundary: points[{i}].at is non-finite"))?,
        );
    }

    let mut entities = Vec::new();
    for e in result
        .get("entities")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let kind = e
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "ProjectFaceBoundary: entity is missing `type`".to_string())?;
        entities.push(match kind {
            "Line" => ProjectedEntity::Line {
                p0: parse_point_ref(e, "p0Ref", points.len())?,
                p1: parse_point_ref(e, "p1Ref", points.len())?,
            },
            "Circle" => ProjectedEntity::Circle {
                center: parse_point_ref(e, "centerRef", points.len())?,
                radius: projection_number(e, "radius")?,
            },
            "Arc" => ProjectedEntity::Arc {
                center: parse_point_ref(e, "centerRef", points.len())?,
                radius: projection_number(e, "radius")?,
                // Already the CCW-ordered pair (SCHEMA §7.6) — carried verbatim.
                start_angle: projection_number(e, "startAngle")?,
                end_angle: projection_number(e, "endAngle")?,
                ccw: e.get("ccw").and_then(Value::as_bool).unwrap_or(true),
            },
            other => {
                return Err(format!(
                    "ProjectFaceBoundary: unknown entity type {other:?} (SCHEMA §7.6 emits only \
                     Line/Circle/Arc — every other curve falls back to a Line polyline)"
                ));
            }
        });
    }

    Ok(Some(ProjectionPayload {
        exact,
        has_closed_boundary: result
            .get("hasClosedBoundary")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        face_count: result
            .get("faceCount")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .try_into()
            .unwrap_or(u32::MAX),
        geometry: onecad_core::sketch::ProjectedGeometry {
            points,
            entities,
            // `ProjectFaceBoundary` has no per-entity source (SCHEMA §7.6): its
            // answer is ONE face's boundary, not a batch of picks.
            entity_sources: Vec::new(),
        },
    }))
}

// ─────────────────────────────────────────────────────────────────────────────
// Body-edge projection into a sketch (SCHEMA §7.6 `ProjectToSketchPlane`, WP-P)
// ─────────────────────────────────────────────────────────────────────────────

/// What the caller claims a source sub-shape IS (SCHEMA §7.6 `sources[].kind`).
///
/// CHECKED by the worker, not trusted: a resolved shape type that contradicts the
/// declared kind comes back as a per-source `kindMismatch` refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionSourceKind {
    /// A body edge.
    Edge,
    /// A body face.
    Face,
}

impl ProjectionSourceKind {
    /// The wire token.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Edge => "edge",
            Self::Face => "face",
        }
    }
}

/// What to project (SCHEMA §7.6 `mode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectionMode {
    /// Project each source edge.
    #[default]
    Edges,
    /// Project every boundary edge of each source FACE (outer wire, then holes).
    FaceOutline,
}

impl ProjectionMode {
    /// The wire token.
    #[must_use]
    pub const fn wire(self) -> &'static str {
        match self {
            Self::Edges => "edges",
            Self::FaceOutline => "faceOutline",
        }
    }

    /// Parses a frontend token; `None` for anything else (refused at the command
    /// boundary rather than defaulted, so a typo cannot silently project the
    /// wrong thing).
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "edges" => Some(Self::Edges),
            "faceOutline" => Some(Self::FaceOutline),
            _ => None,
        }
    }
}

/// One source to project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionSource<'a> {
    /// The body the sub-shape belongs to.
    pub body: BodyId,
    /// The addressing rung — `elementId`, else `{bodyId, topoKey}`.
    pub address: FaceAddress<'a>,
    /// The declared kind.
    pub kind: ProjectionSourceKind,
}

/// One source the worker declined to project (SCHEMA §7.6 `refusals[]`).
///
/// A refusal is an ANSWER, per source, on an `ok:true` response: one dead pick in
/// a thirty-edge selection must not void the other twenty-nine. That is the
/// deliberate deviation from single-target `ProjectFaceBoundary`, which answers
/// `present:false` / `OP_FAILED` for the whole call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionRefusal {
    /// Echo of the refused source's body, in `body_<uuid>` wire form.
    pub body_id: String,
    /// Echo of the refused source's `elementId`, when it was addressed that way.
    pub element_id: String,
    /// Echo of the refused source's `topoKey`, when it was addressed that way.
    pub topo_key: String,
    /// `absent` | `kindMismatch` | `unsupportedCurve` | `trimmedTiltedArc` |
    /// `degenerate` | `faceNotPlanar`. Carried VERBATIM — Rust does not enumerate
    /// the worker's vocabulary, it displays it.
    pub code: String,
    /// The worker's human-readable reason.
    pub message: String,
}

/// A parsed `ProjectToSketchPlane` result.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectToSketchPlaneResult {
    /// The projected points + curves + per-curve provenance.
    pub geometry: onecad_core::sketch::ProjectedGeometry,
    /// The sources that were declined, in request order.
    pub refusals: Vec<ProjectionRefusal>,
}

/// `ProjectToSketchPlane` args (SCHEMA §7.6).
///
/// `plane` is INPUT and AUTHORITATIVE and `sketchId` is an opaque ECHO: the
/// worker's solver-lane sketch store holds a copy that can lag the document, so
/// resolving the id to a basis there would express the answer in a stale frame.
/// Rust owns the frame, exactly as it does for `ProjectFaceBoundary`.
///
/// `snapshotId` FENCES this call (unlike `ProjectFaceBoundary`, which is
/// advisory): the answer is committed into a document sketch and its
/// `projectedHash` becomes the baseline every later staleness check compares
/// against, so a stale capture would write a baseline that can never afterwards
/// be detected as wrong.
#[must_use]
pub fn project_to_sketch_plane_args(
    snapshot: SnapshotId,
    sketch_id: SketchId,
    plane: &SketchPlane,
    mode: ProjectionMode,
    sources: &[ProjectionSource<'_>],
) -> Value {
    let sources: Vec<Value> = sources
        .iter()
        .map(|source| {
            let mut entry = json!({
                "bodyId": body_id_wire(source.body),
                "kind": source.kind.wire(),
            });
            source.address.write_into(&mut entry);
            entry
        })
        .collect();
    json!({
        "snapshotId": snapshot.0,
        "sketchId": sketch_id.to_string(),
        "plane": {
            "origin": [plane.origin.x, plane.origin.y, plane.origin.z],
            "xAxis": [plane.x_axis.x, plane.x_axis.y, plane.x_axis.z],
            "yAxis": [plane.y_axis.x, plane.y_axis.y, plane.y_axis.z],
            "normal": [plane.normal.x, plane.normal.y, plane.normal.z],
        },
        "mode": mode.wire(),
        "sources": sources,
    })
}

/// Reads a required non-empty string off a §7.6 entity/refusal.
fn projection_str(value: &Value, field: &str) -> Result<String, String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("ProjectToSketchPlane: {field} must be a non-empty string"))
}

/// One of the response's optional array fields. ABSENT is an empty list (a call
/// with no refusals legitimately omits `refusals`); present but not an array is a
/// protocol break, not a reason to silently read zero entities out of it and
/// commit an empty projection as if the kernel had answered (WP-P F13).
fn projection_array<'a>(result: &'a Value, field: &str) -> Result<&'a [Value], String> {
    match result.get(field) {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items.as_slice()),
        Some(other) => Err(format!(
            "ProjectToSketchPlane: {field} must be an array when present, got {}",
            match other {
                Value::Null => "null",
                Value::Bool(_) => "a bool",
                Value::Number(_) => "a number",
                Value::String(_) => "a string",
                _ => "an object",
            }
        )),
    }
}

/// The entity's `projectedHash`: EXACTLY 16 lowercase hex chars (SCHEMA §7.6).
///
/// It is the staleness baseline, compared for equality forever after, so a hash
/// in some other shape — truncated, upper-case, a placeholder — would install a
/// baseline that either never matches (a permanent false warning) or matches too
/// much. Loud here beats silent later (WP-P F14).
fn projection_hash(entity: &Value) -> Result<String, String> {
    let hash = projection_str(entity, "projectedHash")?;
    let well_formed =
        hash.len() == 16 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !well_formed {
        return Err(format!(
            "ProjectToSketchPlane: projectedHash {hash:?} must be exactly 16 lowercase hex \
             chars (SCHEMA §7.6)"
        ));
    }
    Ok(hash)
}

/// Parses a `ProjectToSketchPlane` result against the `sources` that produced it.
///
/// The request is an input because two persisted fields are Rust's to decide, not
/// the worker's: the source's `ElementKind` (which is what a later
/// `update_projection` re-requests it as) and the entity's ORDINAL within its
/// source's emission run (SCHEMA §7.6 makes that order normative). Cross-checking
/// each echoed `sourceRef` against the request is also the loud guard that the
/// answer describes the picks that were actually sent.
///
/// # Errors
/// A human-readable reason for any malformed field, which the caller surfaces as
/// `PROTOCOL_ERROR`. There is no lenient path and no default: a dropped curve
/// would leave an open profile that silently fails to form a region later, and a
/// missing `projectedHash` would install a baseline the staleness pass can never
/// match — both far from the cause.
pub fn parse_project_to_sketch_plane(
    result: &Value,
    sources: &[ProjectionSource<'_>],
) -> Result<ProjectToSketchPlaneResult, String> {
    let kind_of = |body: BodyId, element: &str| -> Option<ElementKind> {
        sources
            .iter()
            .find(|s| {
                s.body == body && matches!(s.address, FaceAddress::ElementId(id) if id == element)
            })
            .map(|s| match s.kind {
                ProjectionSourceKind::Edge => ElementKind::Edge,
                ProjectionSourceKind::Face => ElementKind::Face,
            })
    };
    let mut runs: BTreeMap<(BodyId, String), u32> = BTreeMap::new();
    let mut points = Vec::new();
    for (i, p) in projection_array(result, "points")?.iter().enumerate() {
        let at = p
            .get("at")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 2)
            .ok_or_else(|| {
                format!("ProjectToSketchPlane: points[{i}].at must be a 2-number array")
            })?;
        let g = |k: usize| -> Result<f64, String> {
            at[k]
                .as_f64()
                .ok_or_else(|| format!("ProjectToSketchPlane: points[{i}].at[{k}] is not a number"))
        };
        points.push(
            Vec2::new(g(0)?, g(1)?)
                .ok_or_else(|| format!("ProjectToSketchPlane: points[{i}].at is non-finite"))?,
        );
    }

    let mut entities = Vec::new();
    let mut entity_sources = Vec::new();
    for e in projection_array(result, "entities")? {
        let kind = e
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "ProjectToSketchPlane: entity is missing `type`".to_string())?;
        entities.push(match kind {
            "Line" => ProjectedEntity::Line {
                p0: parse_point_ref(e, "p0Ref", points.len())?,
                p1: parse_point_ref(e, "p1Ref", points.len())?,
            },
            "Circle" => ProjectedEntity::Circle {
                center: parse_point_ref(e, "centerRef", points.len())?,
                radius: projection_number(e, "radius")?,
            },
            "Arc" => ProjectedEntity::Arc {
                center: parse_point_ref(e, "centerRef", points.len())?,
                radius: projection_number(e, "radius")?,
                // Already the CCW-ordered pair (SCHEMA §7.6) — carried verbatim.
                start_angle: projection_number(e, "startAngle")?,
                end_angle: projection_number(e, "endAngle")?,
                ccw: e.get("ccw").and_then(Value::as_bool).unwrap_or(true),
            },
            "Ellipse" => ProjectedEntity::Ellipse {
                center: parse_point_ref(e, "centerRef", points.len())?,
                major_r: projection_number(e, "majorR")?,
                minor_r: projection_number(e, "minorR")?,
                rotation: projection_number(e, "rotation")?,
            },
            other => {
                return Err(format!(
                    "ProjectToSketchPlane: unknown entity type {other:?} (SCHEMA §7.6 emits only \
                     Line/Circle/Arc/Ellipse; every other curve is a per-source refusal)"
                ));
            }
        });
        // A curve without provenance is unusable: it could never be updated,
        // detached, or checked for staleness. Missing is a protocol break, not a
        // reason to commit an untracked reference-locked entity.
        let source_ref = e
            .get("sourceRef")
            .ok_or_else(|| "ProjectToSketchPlane: entity is missing `sourceRef`".to_string())?;
        let body = parse_body_id(&projection_str(source_ref, "bodyId")?)?;
        let element = projection_str(source_ref, "elementId")?;
        // An echoed source we never sent means the answer is not about our picks.
        // Defaulting the kind here would persist a source that `update_projection`
        // would then re-request in the wrong mode forever.
        let source_kind = kind_of(body, &element).ok_or_else(|| {
            format!(
                "ProjectToSketchPlane: entity sourceRef {element:?} is not one of the requested \
                 sources"
            )
        })?;
        let run = runs.entry((body, element.clone())).or_insert(0);
        let source_ordinal = *run;
        *run += 1;
        entity_sources.push(onecad_core::sketch::ProjectedSource {
            source_body: body,
            source_element_id: ElementId::new(element),
            source_kind,
            source_ordinal,
            projected_hash: projection_hash(e)?,
        });
    }

    let mut refusals = Vec::new();
    for r in projection_array(result, "refusals")? {
        let text = |field: &str| -> String {
            r.get(field)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        refusals.push(ProjectionRefusal {
            body_id: text("bodyId"),
            element_id: text("elementId"),
            topo_key: text("topoKey"),
            code: projection_str(r, "code")?,
            message: text("message"),
        });
    }

    Ok(ProjectToSketchPlaneResult {
        geometry: onecad_core::sketch::ProjectedGeometry {
            points,
            entities,
            entity_sources,
        },
        refusals,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Edge-op authoring handshake (`PrepareEdgeOp`)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeOpMode {
    Fillet,
    Chamfer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EdgeOpPick<'a> {
    pub body: Option<BodyId>,
    pub address: FaceAddress<'a>,
}

#[must_use]
pub fn prepare_edge_op_args(
    snapshot: SnapshotId,
    mode: EdgeOpMode,
    picks: &[EdgeOpPick<'_>],
    chain_tangent_edges: bool,
) -> Value {
    let picked: Vec<Value> = picks
        .iter()
        .map(|pick| {
            let mut entry = json!({});
            if let Some(body) = pick.body {
                entry["bodyId"] = Value::String(body_id_wire(body));
            }
            pick.address.write_into(&mut entry);
            entry
        })
        .collect();
    json!({
        "snapshotId": snapshot.0,
        "mode": match mode { EdgeOpMode::Fillet => "Fillet", EdgeOpMode::Chamfer => "Chamfer" },
        "pickedEdges": picked,
        "chainTangentEdges": chain_tangent_edges,
    })
}

pub fn parse_prepare_edge_op(result: &Value) -> Result<crate::dto::PrepareEdgeOpDto, String> {
    let snapshot_id = result
        .get("snapshotId")
        .and_then(Value::as_u64)
        .ok_or_else(|| "PrepareEdgeOp: result is missing `snapshotId`".to_string())?;
    let target_body_id = result
        .get("targetBodyId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let refusal = parse_edge_op_refusal(result.get("refusal"))?;
    let edges = match result.get("edges") {
        Some(Value::Array(items)) => items
            .iter()
            .map(parse_edge_op_evidence)
            .collect::<Result<Vec<_>, _>>()?,
        None | Some(Value::Null) => Vec::new(),
        Some(_) => return Err("PrepareEdgeOp: `edges` must be an array".into()),
    };
    if refusal.is_none() && (target_body_id.is_empty() || edges.is_empty()) {
        return Err("PrepareEdgeOp: accepted result has no body or closure".into());
    }
    Ok(crate::dto::PrepareEdgeOpDto {
        snapshot_id,
        target_body_id,
        edges,
        refusal,
    })
}

fn parse_edge_op_evidence(v: &Value) -> Result<crate::dto::EdgeOpEvidenceDto, String> {
    let topo_key = v
        .get("topoKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| "PrepareEdgeOp: edge is missing `topoKey`".to_string())?;
    // SCHEMA §7.6 `contour` / `adjacentFaces` (kernel-hardening WP-F): additive and
    // absent from an older worker, but STRICT when present — a malformed entry is a
    // parse failure like any other structural field, never a silently dropped one.
    // The frontend keys a Chamfer's reference-face pick off this list, so a truncated
    // read would offer the user the wrong faces.
    let contour = match v.get("contour").filter(|value| !value.is_null()) {
        None => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| {
                    "PrepareEdgeOp: `contour` must be an unsigned integer".to_string()
                })?,
        ),
    };
    let adjacent_faces = match v.get("adjacentFaces").filter(|value| !value.is_null()) {
        None => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|item| {
                    item.as_str().map(str::to_owned).ok_or_else(|| {
                        "PrepareEdgeOp: `adjacentFaces` entries must be strings".to_string()
                    })
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err("PrepareEdgeOp: `adjacentFaces` must be an array".into()),
    };
    Ok(crate::dto::EdgeOpEvidenceDto {
        topo_key: topo_key.to_string(),
        picked: v.get("picked").and_then(Value::as_bool).unwrap_or(false),
        element_id: None,
        body_id: None,
        kind: None,
        anchor: v.get("anchor").filter(|value| !value.is_null()).cloned(),
        descriptor: v
            .get("descriptor")
            .filter(|value| !value.is_null())
            .cloned(),
        contour,
        adjacent_faces,
    })
}

fn parse_edge_op_refusal(
    value: Option<&Value>,
) -> Result<Option<crate::dto::EdgeOpRefusalDto>, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let code = value
        .get("code")
        .and_then(Value::as_str)
        .filter(|code| !code.is_empty())
        .ok_or_else(|| "PrepareEdgeOp: refusal is missing `code`".to_string())?;
    Ok(Some(crate::dto::EdgeOpRefusalDto {
        code: code.to_string(),
        message: value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        edges: str_array(value.get("edges")),
    }))
}

// ─────────────────────────────────────────────────────────────────────────────
// Edge-op feasible range (SCHEMA §7.6 `AnalyzeEdgeOpRange`)
// ─────────────────────────────────────────────────────────────────────────────

/// The optional mm window and build budget a caller may put on the search.
/// Both are HINTS the worker clamps; neither is echoed back unchanged, which is
/// why the response carries its own `searchedRange`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EdgeOpRangeRequest {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub probe_budget: Option<u32>,
}

#[must_use]
pub fn analyze_edge_op_range_args(
    snapshot: SnapshotId,
    mode: EdgeOpMode,
    picks: &[EdgeOpPick<'_>],
    chain_tangent_edges: bool,
    request: EdgeOpRangeRequest,
) -> Value {
    let picked: Vec<Value> = picks
        .iter()
        .map(|pick| {
            let mut entry = json!({});
            if let Some(body) = pick.body {
                entry["bodyId"] = Value::String(body_id_wire(body));
            }
            pick.address.write_into(&mut entry);
            entry
        })
        .collect();
    let mut args = json!({
        "snapshotId": snapshot.0,
        "mode": match mode { EdgeOpMode::Fillet => "Fillet", EdgeOpMode::Chamfer => "Chamfer" },
        "pickedEdges": picked,
        "chainTangentEdges": chain_tangent_edges,
    });
    // Omitted, not defaulted: an absent `range` means "the kernel's own
    // body-derived bracket", and there is no number Rust could put here that
    // says that.
    let mut range = json!({});
    if let Some(min) = request.min {
        range["min"] = json!(min);
    }
    if let Some(max) = request.max {
        range["max"] = json!(max);
    }
    if !range.as_object().is_some_and(serde_json::Map::is_empty) {
        args["range"] = range;
    }
    if let Some(budget) = request.probe_budget {
        args["probeBudget"] = json!(budget);
    }
    args
}

/// The two vocabularies a consumer BRANCHES on. Both are validated fail-closed:
/// an unrecognised rung means the frontend cannot know what it is allowed to
/// enforce, and guessing a clamp from an unknown confidence is exactly the
/// silent-wrong-answer failure this verb exists to remove. A loud protocol error
/// is the safe direction.
const EDGE_OP_RANGE_CONFIDENCE: [&str; 5] =
    ["none", "nonMonotonic", "lowerOnly", "bracketed", "coarse"];
const EDGE_OP_RANGE_STOPPED: [&str; 3] = ["converged", "budgetExhausted", "deadline"];

pub fn parse_analyze_edge_op_range(result: &Value) -> Result<crate::dto::EdgeOpRangeDto, String> {
    let snapshot_id = result
        .get("snapshotId")
        .and_then(Value::as_u64)
        .ok_or_else(|| "AnalyzeEdgeOpRange: result is missing `snapshotId`".to_string())?;
    let mode = result
        .get("mode")
        .and_then(Value::as_str)
        .filter(|m| *m == "Fillet" || *m == "Chamfer")
        .ok_or_else(|| "AnalyzeEdgeOpRange: result is missing a known `mode`".to_string())?;
    let confidence = result
        .get("confidence")
        .and_then(Value::as_str)
        .filter(|value| EDGE_OP_RANGE_CONFIDENCE.contains(value))
        .ok_or_else(|| "AnalyzeEdgeOpRange: unknown `confidence`".to_string())?;
    let stopped_reason = result
        .get("stoppedReason")
        .and_then(Value::as_str)
        .filter(|value| EDGE_OP_RANGE_STOPPED.contains(value))
        .ok_or_else(|| "AnalyzeEdgeOpRange: unknown `stoppedReason`".to_string())?;
    let lower_bound = optional_f64(result.get("lowerBound"));
    let best_known_max = optional_f64(result.get("bestKnownMax"));
    let proven_upper_bound = optional_f64(result.get("provenUpperBound"));
    // The §7.6 normative invariant, checked at the boundary rather than trusted.
    // Every consumer downstream clamps with these three; a violation here would
    // author a ceiling below its own floor.
    if let (Some(lower), Some(best)) = (lower_bound, best_known_max) {
        if lower > best {
            return Err("AnalyzeEdgeOpRange: lowerBound exceeds bestKnownMax".into());
        }
    }
    if let (Some(best), Some(upper)) = (best_known_max, proven_upper_bound) {
        if best >= upper {
            return Err("AnalyzeEdgeOpRange: bestKnownMax is not below provenUpperBound".into());
        }
    }
    let feasible_intervals = match result.get("feasibleIntervals") {
        Some(Value::Array(items)) => items
            .iter()
            .map(parse_edge_op_range_interval)
            .collect::<Result<Vec<_>, _>>()?,
        None | Some(Value::Null) => Vec::new(),
        Some(_) => return Err("AnalyzeEdgeOpRange: `feasibleIntervals` must be an array".into()),
    };
    Ok(crate::dto::EdgeOpRangeDto {
        snapshot_id,
        mode: mode.to_string(),
        target_body_id: result
            .get("targetBodyId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        edges: str_array(result.get("edges")),
        searched_range: crate::dto::EdgeOpRangeWindowDto {
            min: optional_f64(result.get("searchedRange").and_then(|w| w.get("min")))
                .unwrap_or(0.0),
            max: optional_f64(result.get("searchedRange").and_then(|w| w.get("max")))
                .unwrap_or(0.0),
        },
        lower_bound,
        best_known_max,
        proven_upper_bound,
        feasible_intervals,
        intervals_truncated: result
            .get("intervalsTruncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        limiting_entities: result
            .get("limitingEntities")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(parse_edge_op_limiting).collect())
            .unwrap_or_default(),
        confidence: confidence.to_string(),
        monotonic_observed: result
            .get("monotonicObserved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        probes_used: result
            .get("probesUsed")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .try_into()
            .unwrap_or(u32::MAX),
        budget_exhausted: result
            .get("budgetExhausted")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        stopped_reason: stopped_reason.to_string(),
        refusal: parse_edge_op_refusal(result.get("refusal"))?,
    })
}

/// `null` and "absent" both mean UNPROVEN, and neither may become a number: 0.0
/// is a radius a caller could act on.
fn optional_f64(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64).filter(|v| v.is_finite())
}

fn parse_edge_op_range_interval(v: &Value) -> Result<crate::dto::EdgeOpRangeIntervalDto, String> {
    let lower = optional_f64(v.get("lower"))
        .ok_or_else(|| "AnalyzeEdgeOpRange: interval is missing `lower`".to_string())?;
    let upper = optional_f64(v.get("upper"))
        .ok_or_else(|| "AnalyzeEdgeOpRange: interval is missing `upper`".to_string())?;
    if lower > upper {
        return Err("AnalyzeEdgeOpRange: interval is inverted".into());
    }
    Ok(crate::dto::EdgeOpRangeIntervalDto { lower, upper })
}

fn parse_edge_op_limiting(v: &Value) -> Option<crate::dto::EdgeOpLimitingEntityDto> {
    let topo_key = v
        .get("topoKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())?;
    Some(crate::dto::EdgeOpLimitingEntityDto {
        topo_key: topo_key.to_string(),
        kind: v
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("edge")
            .to_string(),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// OffsetFace authoring handshake (SCHEMA §7.6 `PrepareOffsetFace`)
// ─────────────────────────────────────────────────────────────────────────────

/// One `pickedFaces[]` entry (SCHEMA §7.6 `PrepareOffsetFace`): the same two
/// mutually-exclusive addressing rungs [`FaceAddress`] models, plus the `bodyId`
/// the `topoKey` rung resolves against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OffsetFacePick<'a> {
    /// The picked face's body. Required by the `topoKey` rung; the `elementId`
    /// rung overwrites it from the partition entry, so it is optional there.
    pub body: Option<BodyId>,
    pub address: FaceAddress<'a>,
}

/// `PrepareOffsetFace.args` (SCHEMA §7.6) — the READ-ONLY half of the OffsetFace
/// authoring transaction.
///
/// Rust sends picks and reads back TopoKey EVIDENCE; it never asks the worker for
/// an `ElementId` and the worker never mints one (Invariant 2). `snapshotId` is a
/// real fence here, unlike the advisory §7.5 reads: the closure this returns is
/// about to be FROZEN into a document record, so a stale head must be refused
/// rather than answered.
#[must_use]
pub fn prepare_offset_face_args(
    snapshot: SnapshotId,
    picks: &[OffsetFacePick<'_>],
    chain_tangent_faces: bool,
    distance_type: OffsetDistanceType,
) -> Value {
    let picked: Vec<Value> = picks
        .iter()
        .map(|p| {
            let mut entry = json!({});
            if let Some(b) = p.body {
                entry["bodyId"] = Value::String(body_id_wire(b));
            }
            p.address.write_into(&mut entry);
            entry
        })
        .collect();
    json!({
        "snapshotId": snapshot.0,
        "pickedFaces": picked,
        "chainTangentFaces": chain_tangent_faces,
        "distanceType": offset_distance_type_wire(distance_type),
    })
}

/// The SCHEMA §7.3/§7.6 wire spelling of an [`OffsetDistanceType`].
///
/// Goes through the core serde rather than a hand-written table so the two can
/// never drift: the params `distanceType` and this verb's argument are the SAME
/// enumeration, and a divergence would refuse a perfectly good handshake.
fn offset_distance_type_wire(t: OffsetDistanceType) -> String {
    serde_json::to_value(t)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "Offset".into())
}

/// Parses a `PrepareOffsetFace` result into the frontend DTO (SCHEMA §7.6).
///
/// **A `refusal` is an ANSWER, not an error** — `crossBody`, `chainMismatch`,
/// `unsupportedSurface` and friends all arrive with `ok:true` and are handed to
/// the caller intact, so the tool can explain itself instead of failing blank.
/// A structurally malformed result IS an error: the caller is about to freeze
/// this closure into a record, and a defaulted `targetBodyId` or a silently empty
/// `faces` list would freeze the WRONG one.
///
/// `descriptor` and `anchor` ride through as opaque `serde_json::Value`s — they
/// are worker-owned evidence the core never interprets (Invariant 2), and Rust
/// re-emits them verbatim when it authors the typed refs.
///
/// # Errors
/// A human reason naming the malformed field.
pub fn parse_prepare_offset_face(
    result: &Value,
) -> Result<crate::dto::PrepareOffsetFaceDto, String> {
    let snapshot_id = result
        .get("snapshotId")
        .and_then(Value::as_u64)
        .ok_or_else(|| "PrepareOffsetFace: result is missing `snapshotId`".to_string())?;
    let target_body_id = result
        .get("targetBodyId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let refusal = parse_offset_refusal(result.get("refusal"))?;
    // A refusal answers INSTEAD of a closure, so the shape checks below are only
    // meaningful on the accepting path.
    if refusal.is_none() && target_body_id.is_empty() {
        return Err("PrepareOffsetFace: accepted result carries no `targetBodyId`".into());
    }
    let faces = match result.get("faces") {
        Some(Value::Array(items)) => items
            .iter()
            .map(parse_offset_face_evidence)
            .collect::<Result<Vec<_>, _>>()?,
        None | Some(Value::Null) => Vec::new(),
        Some(_) => return Err("PrepareOffsetFace: `faces` must be an array".into()),
    };
    if refusal.is_none() && faces.is_empty() {
        return Err("PrepareOffsetFace: accepted result carries an empty `faces` closure".into());
    }
    let opposite_face = match result.get("oppositeFace") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_offset_face_evidence(v)?),
    };
    let dims = result.get("currentDims");
    Ok(crate::dto::PrepareOffsetFaceDto {
        snapshot_id,
        target_body_id,
        faces,
        opposite_face,
        current_dims: crate::dto::OffsetCurrentDimsDto {
            radius: offset_finite(dims, "radius"),
            thickness: offset_finite(dims, "thickness"),
        },
        refusal,
    })
}

/// A `currentDims` reading, present only when the worker could measure it. A
/// non-finite number is dropped rather than surfaced — an absent seed makes the
/// tool ask for a value, a `NaN` seed would render as one.
fn offset_finite(dims: Option<&Value>, key: &str) -> Option<f64> {
    dims?
        .get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
}

fn parse_offset_face_evidence(v: &Value) -> Result<crate::dto::OffsetFaceEvidenceDto, String> {
    let topo_key = v
        .get("topoKey")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "PrepareOffsetFace: a face entry is missing `topoKey`".to_string())?;
    Ok(crate::dto::OffsetFaceEvidenceDto {
        topo_key: topo_key.to_string(),
        picked: v.get("picked").and_then(Value::as_bool).unwrap_or(false),
        anchor: v.get("anchor").filter(|a| !a.is_null()).cloned(),
        descriptor: v.get("descriptor").filter(|d| !d.is_null()).cloned(),
    })
}

fn parse_offset_refusal(
    v: Option<&Value>,
) -> Result<Option<crate::dto::OffsetFaceRefusalDto>, String> {
    let Some(v) = v.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let code = v
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "PrepareOffsetFace: `refusal` is missing `code`".to_string())?;
    Ok(Some(crate::dto::OffsetFaceRefusalDto {
        code: code.to_string(),
        message: v
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        faces: str_array(v.get("faces")),
    }))
}

/// Parses an `AcquireElementIds` result into worker evidence (Rust then mints the
/// ids via [`mint_element_ids`](onecad_core::regen::mint_element_ids)). A worker
/// `elementId` (echoed existing binding) rides through as `existing`. `fallback_body`
/// backs a malformed/absent `bodyId`.
pub fn parse_acquire_evidence(
    result: &Value,
    fallback_body: BodyId,
) -> Result<Vec<WorkerElementEvidence>, String> {
    let Some(rows) = result.get("ids").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    rows.iter()
        .map(|e| {
            let body = e
                .get("bodyId")
                .and_then(Value::as_str)
                .and_then(|s| parse_body_id(s).ok())
                .unwrap_or(fallback_body);
            let kind = parse_kind(e.get("kind").and_then(Value::as_str).unwrap_or("face"));
            let import_source_identity = if let Some(raw) = e.get("importSourceIdentity") {
                if e.get("bodyId")
                    .and_then(Value::as_str)
                    .and_then(|id| parse_body_id(id).ok())
                    != Some(body)
                    || e.get("kind").and_then(Value::as_str) != Some("face")
                {
                    return Err("certified evidence requires an explicit matching face body".into());
                }
                let mut raw = raw.clone();
                let body_wire = raw
                    .get("bodyId")
                    .and_then(Value::as_str)
                    .ok_or("certificate missing bodyId")?;
                let cert_body =
                    parse_body_id(body_wire).map_err(|_| "certificate has invalid bodyId")?;
                if cert_body != body || kind != ElementKind::Face {
                    return Err("certificate body or kind mismatch".into());
                }
                raw["bodyId"] = serde_json::to_value(cert_body).map_err(|e| e.to_string())?;
                Some(
                    serde_json::from_value(raw)
                        .map_err(|e| format!("invalid import source identity: {e}"))?,
                )
            } else {
                None
            };
            Ok(WorkerElementEvidence {
                import_source_identity,
                topo_key: TopoKey::new(e.get("topoKey").and_then(Value::as_str).unwrap_or("")),
                body,
                kind,
                anchor: e
                    .get("anchor")
                    .and_then(|a| serde_json::from_value::<AnchorIntent>(a.clone()).ok()),
                descriptor: e.get("descriptor").cloned(),
                existing: e
                    .get("elementId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ElementId::new),
            })
        })
        .collect()
}

/// Refuse malformed critical source identities before any request is sent.
pub fn validate_import_source_identities(value: &Value) -> Result<(), String> {
    let mut pending = vec![value];
    while let Some(item) = pending.pop() {
        match item {
            Value::Object(fields) => {
                if let Some(raw) = fields.get("importSourceIdentity") {
                    let mut raw = raw.clone();
                    let body_wire = raw
                        .get("bodyId")
                        .and_then(Value::as_str)
                        .ok_or("import source identity missing bodyId")?;
                    let body = parse_body_id(body_wire).map_err(|_| "invalid identity bodyId")?;
                    raw["bodyId"] = serde_json::to_value(body).map_err(|e| e.to_string())?;
                    let cert: onecad_core::document::import_source_identity::ImportSourceIdentity =
                        serde_json::from_value(raw)
                            .map_err(|e| format!("invalid import source identity: {e}"))?;
                    let primary = fields.get("primary").unwrap_or(item);
                    let expected = primary
                        .get("bodyId")
                        .and_then(Value::as_str)
                        .and_then(|id| parse_body_id(id).ok());
                    if expected != Some(cert.body_id)
                        || primary.get("kind").and_then(Value::as_str) != Some("face")
                    {
                        return Err("import source identity body or kind mismatch".into());
                    }
                }
                pending.extend(fields.values());
            }
            Value::Array(items) => pending.extend(items),
            _ => {}
        }
    }
    Ok(())
}

/// `ResolveRefs.args` (SCHEMA §7.5) — dry-run ladder for repair dialogs.
///
/// Each ref is rendered through [`element_ref_wire`] so its `primary.bodyId` crosses
/// in the worker's `body_<uuid>` form (SCHEMA §2) — the worker's `BodyStore` is keyed
/// `body_<opId>`, so a bare core-serde uuid would miss (`referenced body not found`,
/// the same body-form class as the M2 op-`params` defect; this path went un-exercised
/// against a real body until the M4a re-resolve gate).
#[must_use]
pub fn resolve_refs_args(req: &ResolveRequest) -> Value {
    let refs: Vec<Value> = req
        .refs
        .iter()
        .map(|r| {
            let mut o = element_ref_wire(&r.element);
            if let Some(map) = o.as_object_mut() {
                map.insert("refId".to_string(), json!(r.ref_id));
            }
            o
        })
        .collect();
    json!({ "snapshotId": req.snapshot_id.0, "refs": refs })
}

/// Parses a `ResolveRefs` result into core [`RefResolution`]s (SCHEMA §7.5).
///
/// `autoBind` carries the Rust-minted `elementId` in its own slot (empty when the
/// resolved element is unminted) plus the bound `topoKey` as evidence (SCHEMA §9 —
/// M4a autoBind-conformance fix; the worker no longer puts the topoKey in the
/// elementId slot). `unchanged` echoes the ref's bound `elementId`. `needsRepair`
/// carries the full [`RepairItem`] evidence.
#[must_use]
pub fn parse_resolve_refs(result: &Value) -> Vec<RefResolution> {
    result
        .get("resolutions")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_one_resolution).collect())
        .unwrap_or_default()
}

/// Validates the SCHEMA §7.5 echo before a resolution may be trusted (the
/// `BindElementIds` discipline, applied to the dry-run lane).
///
/// The load-bearing check is `snapshotId`: a client caches a candidate set by
/// `{revision, snapshotId, refId}` and promotes its TopoKeys ONLY against that
/// snapshot. Accepting a resolution computed on some OTHER snapshot and filing it
/// under the requested one is exactly the stale-candidate mis-bind the §7.5 rule
/// exists to prevent, so a mismatch is a protocol error, not a warning.
///
/// `refId` is checked in ORDER: the response preserves request order, and a
/// re-ordered response would silently attach one ref's evidence to another's dialog.
pub fn validate_resolve_refs_result(req: &ResolveRequest, result: &Value) -> Result<(), String> {
    let resolutions = result
        .get("resolutions")
        .and_then(Value::as_array)
        .ok_or_else(|| "ResolveRefs: missing resolutions array".to_string())?;
    if resolutions.len() != req.refs.len() {
        return Err(format!(
            "ResolveRefs: expected {} resolutions, got {}",
            req.refs.len(),
            resolutions.len()
        ));
    }
    let mut echoed_revision = None;
    let mut ref_ids = std::collections::HashSet::new();
    for (index, (actual, expected)) in resolutions.iter().zip(&req.refs).enumerate() {
        if !ref_ids.insert(&expected.ref_id) {
            return Err(format!(
                "ResolveRefs: duplicate refId at resolutions[{index}]"
            ));
        }
        if actual.get("refId").and_then(Value::as_str) != Some(expected.ref_id.as_str()) {
            return Err(format!(
                "ResolveRefs: mismatched refId at resolutions[{index}]"
            ));
        }
        match actual.get("snapshotId").and_then(Value::as_u64) {
            Some(echoed) if echoed == req.snapshot_id.0 => {}
            Some(echoed) => {
                return Err(format!(
                    "ResolveRefs: resolutions[{index}] echoed snapshot {echoed}, requested {}",
                    req.snapshot_id.0
                ));
            }
            None => {
                return Err(format!(
                    "ResolveRefs: resolutions[{index}] carries no snapshotId echo"
                ));
            }
        }
        let revision = actual
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| format!("ResolveRefs: resolutions[{index}] carries no revision echo"))?;
        if let Some(first) = echoed_revision {
            if revision != first {
                return Err(format!(
                    "ResolveRefs: resolutions[{index}] revision {revision} != {first}"
                ));
            }
        } else {
            echoed_revision = Some(revision);
        }
        validate_resolution_body(index, expected, actual)?;
        let parsed = parse_one_resolution(actual).ok_or_else(|| {
            format!("ResolveRefs: resolutions[{index}] has invalid outcome payload")
        })?;
        if let ResolveOutcome::NeedsRepair(item) = parsed.outcome {
            if item.ref_id != expected.ref_id {
                return Err(format!(
                    "ResolveRefs: resolutions[{index}] repair refId mismatch"
                ));
            }
        }
    }
    Ok(())
}

fn validate_resolution_body(
    index: usize,
    expected: &onecad_core::regen::ResolveRef,
    actual: &Value,
) -> Result<(), String> {
    let outcome = actual
        .get("outcome")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("ResolveRefs: resolutions[{index}] missing outcome"))?;
    if !matches!(outcome, "unchanged" | "autoBind" | "needsRepair") {
        return Err(format!(
            "ResolveRefs: resolutions[{index}] unknown outcome {outcome:?}"
        ));
    }
    let echoed = actual.get("bodyId").and_then(Value::as_str);
    if let Some(primary) = &expected.element.primary {
        let wanted = body_id_wire(primary.body);
        if let Some(body) = echoed {
            if body != wanted {
                return Err(format!(
                    "ResolveRefs: resolutions[{index}] bodyId {body:?} != primary {wanted:?}"
                ));
            }
        } else if !missing_body_refusal(actual, outcome) {
            return Err(format!(
                "ResolveRefs: resolutions[{index}] omitted bodyId outside missing-body refusal"
            ));
        }
    } else if echoed.is_none() && !missing_body_refusal(actual, outcome) {
        return Err(format!(
            "ResolveRefs: resolutions[{index}] omitted bodyId outside missing-body refusal"
        ));
    }
    Ok(())
}

fn missing_body_refusal(actual: &Value, outcome: &str) -> bool {
    let repair = actual.get("needsRepair");
    outcome == "needsRepair"
        && repair.and_then(|r| r.get("reason")).and_then(Value::as_str) == Some("no-candidates")
        && repair
            .and_then(|r| r.get("candidates"))
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
}

/// Reads a non-empty string field as an [`ElementId`] (empty/absent ⇒ `None`).
fn opt_element_id(r: &Value, key: &str) -> Option<ElementId> {
    r.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ElementId::new)
}

fn parse_one_resolution(r: &Value) -> Option<RefResolution> {
    let ref_id = r.get("refId").and_then(Value::as_str)?.to_string();
    // SCHEMA §7.5 echo. Validated in `validate_resolve_refs_result` before any of
    // this is trusted; parsed here so the caller never has to re-derive it.
    let snapshot_id = SnapshotId(r.get("snapshotId").and_then(Value::as_u64).unwrap_or(0));
    let revision = r.get("revision").and_then(Value::as_u64).unwrap_or(0);
    let body_id = r
        .get("bodyId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|s| parse_body_id(s).ok());
    let outcome = match r.get("outcome").and_then(Value::as_str)? {
        "autoBind" => {
            // SCHEMA §7.5 strict slot: `elementId` is the bound Rust-minted id (empty
            // ⇒ None here). The bound `topoKey` rides as EVIDENCE (SCHEMA §9). A
            // one-release tolerance: a legacy worker that emitted only `topoKey` (no
            // `elementId`) still parses — the topoKey lands as evidence, elementId None.
            ResolveOutcome::AutoBind {
                element_id: opt_element_id(r, "elementId").unwrap_or_else(|| ElementId::new("")),
                score: r.get("score").and_then(Value::as_f64).unwrap_or(0.0),
                margin: r.get("margin").and_then(Value::as_f64).unwrap_or(0.0),
                topo_key: r
                    .get("topoKey")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(TopoKey::new),
            }
        }
        "unchanged" => ResolveOutcome::Unchanged {
            element_id: opt_element_id(r, "elementId"),
        },
        "needsRepair" => {
            let mut obj = r.get("needsRepair").cloned().unwrap_or_else(|| json!({}));
            if let Some(map) = obj.as_object_mut() {
                map.entry("stepIndex".to_string()).or_insert(json!(0));
                map.entry("refId".to_string()).or_insert(json!(ref_id));
                // The worker emits `"anchor": {}` for a ref that carried no anchor
                // (`missing_body_resolution`, and any ladder refusal on such a ref).
                // An empty object is NOT a valid `AnchorIntent` — `worldPoint` is
                // required — so deserializing the whole `RepairItem` failed and the
                // `.ok()?` below DROPPED the resolution entirely: the response came
                // back with one refusal and the caller saw an empty vec. That is a
                // repair-panel defect as much as a re-bind one (a dialog with real
                // candidates rendering as "nothing to resolve"), and it is invisible
                // because both halves are silent. An absent anchor is `None`.
                if map.get("anchor").is_some_and(|a| {
                    a.as_object().is_some_and(serde_json::Map::is_empty) || a.is_null()
                }) {
                    map.remove("anchor");
                }
            }
            ResolveOutcome::NeedsRepair(serde_json::from_value::<RepairItem>(obj).ok()?)
        }
        _ => return None,
    };
    Some(RefResolution {
        ref_id,
        outcome,
        snapshot_id,
        revision,
        body_id,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Solver / identity helpers
// ─────────────────────────────────────────────────────────────────────────────

fn plane_kind_str(sketch: &Sketch) -> &'static str {
    match &sketch.attachment {
        SketchAttachment::World { plane } => match plane {
            WorldPlane::XY => "XY",
            WorldPlane::XZ => "XZ",
            WorldPlane::YZ => "YZ",
        },
        // Datum / host-face frames carry a resolved custom basis.
        _ => "custom",
    }
}

/// The `[x, y]` position of a point entity (for inlining arc/circle centers).
fn point_pos(sketch: &Sketch, id: EntityId) -> Option<[f64; 2]> {
    match sketch.get_entity(id)? {
        SketchEntity::Point { at, .. } => Some([at.x, at.y]),
        _ => None,
    }
}

/// Adds `"referenceLocked": true` to an already-built entity object, and NOTHING
/// when the flag is false (SCHEMA §7.3: optional, default `false`). Omitting the
/// false case keeps the wire byte-identical for every sketch authored before the
/// flag existed — which is all of them, since nothing produces locked geometry yet.
fn tag_reference_locked(mut v: Value, e: &SketchEntity) -> Value {
    if e.is_reference_locked() {
        v["referenceLocked"] = json!(true);
    }
    v
}

fn wire_entity(sketch: &Sketch, e: &SketchEntity) -> Option<Value> {
    Some(tag_reference_locked(
        match e {
            SketchEntity::Point {
                id,
                at,
                construction,
                ..
            } => json!({
                "id": id.to_string(), "type": "Point",
                "at": [at.x, at.y], "construction": construction,
            }),
            SketchEntity::Line {
                id,
                start,
                end,
                construction,
                ..
            } => json!({
                "id": id.to_string(), "type": "Line",
                "p0Ref": start.to_string(), "p1Ref": end.to_string(), "construction": construction,
            }),
            SketchEntity::Circle {
                id,
                center,
                radius,
                construction,
                ..
            } => {
                let c = point_pos(sketch, *center)?;
                // Preserve shared solver identity; inline coordinates retain legacy compatibility.
                json!({
                    "id": id.to_string(), "type": "Circle",
                    "center": c, "centerRef": center.to_string(),
                    "radius": radius, "construction": construction,
                })
            }
            SketchEntity::Arc {
                id,
                center,
                radius,
                start_angle,
                end_angle,
                construction,
                ..
            } => {
                let c = point_pos(sketch, *center)?;
                json!({
                    "id": id.to_string(), "type": "Arc",
                    "center": c, "centerRef": center.to_string(), "radius": radius,
                    "startAngle": start_angle, "endAngle": end_angle, "construction": construction,
                })
            }
            SketchEntity::Ellipse {
                id,
                center,
                major_r,
                minor_r,
                rotation,
                construction,
                ..
            } => {
                let c = point_pos(sketch, *center)?;
                // The referenced Point owns center coordinates; rotation remains radians.
                json!({
                    "id": id.to_string(), "type": "Ellipse",
                    "center": c, "centerRef": center.to_string(),
                    "majorR": major_r, "minorR": minor_r, "rotation": rotation,
                    "construction": construction,
                })
            }
        },
        e,
    ))
}

fn wire_constraint(c: &Constraint) -> Value {
    let s = |id: &EntityId| id.to_string();
    match c {
        Constraint::Coincident {
            point1,
            point2,
            point1_position,
            point2_position,
            ..
        } => {
            let mut v = json!({
                "id": cid(c), "type": "Coincident", "entities": [s(point1), s(point2)],
            });
            // `positions` is emitted ONLY when a side names an arc endpoint. A
            // plain point-to-point Coincident (every one authored before W0b)
            // keeps its exact previous wire shape — and an `Arbitrary` slot is
            // spelled `""`, not `"Arbitrary"`, because the worker's
            // `WireIndex::resolve_point` treats an EMPTY role as "the entity is
            // itself the point" (a literal "arbitrary" role would miss the
            // handle map and only survive on its fallback).
            if !point1_position.is_arbitrary() || !point2_position.is_arbitrary() {
                v["positions"] = json!([
                    curve_position_role(*point1_position),
                    curve_position_role(*point2_position),
                ]);
            }
            v
        }
        Constraint::Horizontal { line, .. } => {
            json!({ "id": cid(c), "type": "Horizontal", "entities": [s(line)] })
        }
        Constraint::Vertical { line, .. } => {
            json!({ "id": cid(c), "type": "Vertical", "entities": [s(line)] })
        }
        Constraint::Fixed {
            point,
            point_position,
            ..
        } => {
            let mut v = json!({ "id": cid(c), "type": "Fixed", "entities": [s(point)] });
            if let Some(p) = point_roles(&[*point_position]) {
                v["positions"] = p;
            }
            v
        }
        Constraint::Midpoint {
            point,
            point_position,
            line,
            ..
        } => {
            let mut v =
                json!({ "id": cid(c), "type": "Midpoint", "entities": [s(point), s(line)] });
            if let Some(p) = point_roles(&[*point_position, CurvePosition::Arbitrary]) {
                v["positions"] = p;
            }
            v
        }
        // `positions[0]` = which point of `point`; `positions[1]` = where on the
        // CURVE it is pinned. Two different concepts sharing one array — never
        // conflate them (SCHEMA §7.3, SKETCH-V2 P3).
        Constraint::OnCurve {
            point,
            point_position,
            curve,
            position,
            ..
        } => json!({
            "id": cid(c), "type": "OnCurve",
            "entities": [s(point), s(curve)],
            "positions": [curve_position_role(*point_position), curve_position_str(*position)],
        }),
        Constraint::Parallel { line1, line2, .. } => {
            json!({ "id": cid(c), "type": "Parallel", "entities": [s(line1), s(line2)] })
        }
        Constraint::Perpendicular { line1, line2, .. } => {
            json!({ "id": cid(c), "type": "Perpendicular", "entities": [s(line1), s(line2)] })
        }
        Constraint::Tangent {
            entity1, entity2, ..
        } => json!({ "id": cid(c), "type": "Tangent", "entities": [s(entity1), s(entity2)] }),
        Constraint::TangentAtPoint {
            entity1,
            entity2,
            entity1_position,
            entity2_position,
            ..
        } => json!({
            "id": cid(c), "type": "TangentAtPoint", "entities": [s(entity1), s(entity2)],
            "positions": [curve_position_str(*entity1_position), curve_position_str(*entity2_position)],
        }),
        Constraint::Concentric {
            entity1, entity2, ..
        } => json!({ "id": cid(c), "type": "Concentric", "entities": [s(entity1), s(entity2)] }),
        Constraint::Equal {
            entity1, entity2, ..
        } => json!({ "id": cid(c), "type": "Equal", "entities": [s(entity1), s(entity2)] }),
        Constraint::Distance {
            entity1,
            entity1_position,
            entity2,
            entity2_position,
            value,
            ..
        } => {
            let mut v = json!({
                "id": cid(c), "type": "Distance",
                "entities": [s(entity1), s(entity2)], "value": value.value,
            });
            if let Some(p) = point_roles(&[*entity1_position, *entity2_position]) {
                v["positions"] = p;
            }
            v
        }
        Constraint::HorizontalDistance {
            point1,
            point1_position,
            point2,
            point2_position,
            value,
            ..
        } => {
            let mut v = json!({
                "id": cid(c), "type": "HorizontalDistance",
                "entities": [s(point1), s(point2)], "value": value.value,
            });
            if let Some(p) = point_roles(&[*point1_position, *point2_position]) {
                v["positions"] = p;
            }
            v
        }
        Constraint::VerticalDistance {
            point1,
            point1_position,
            point2,
            point2_position,
            value,
            ..
        } => {
            let mut v = json!({
                "id": cid(c), "type": "VerticalDistance",
                "entities": [s(point1), s(point2)], "value": value.value,
            });
            if let Some(p) = point_roles(&[*point1_position, *point2_position]) {
                v["positions"] = p;
            }
            v
        }
        Constraint::Angle {
            line1,
            line2,
            value,
            ..
        } => json!({
            "id": cid(c), "type": "Angle",
            "entities": [s(line1), s(line2)], "value": value.value,
        }),
        Constraint::Radius { entity, value, .. } => json!({
            "id": cid(c), "type": "Radius", "entities": [s(entity)], "value": value.value,
        }),
        Constraint::Diameter { entity, value, .. } => json!({
            "id": cid(c), "type": "Diameter", "entities": [s(entity)], "value": value.value,
        }),
        Constraint::Symmetric {
            point1,
            point1_position,
            point2,
            point2_position,
            axis,
            ..
        } => {
            let mut v = json!({
                "id": cid(c), "type": "Symmetric", "entities": [s(point1), s(point2), s(axis)],
            });
            if let Some(p) =
                point_roles(&[*point1_position, *point2_position, CurvePosition::Arbitrary])
            {
                v["positions"] = p;
            }
            v
        }
        // SNAP P3. Both slots are POINTS, so the `positions` discipline is
        // exactly `Coincident`'s: emitted only when a side names an arc
        // endpoint, absent otherwise.
        Constraint::HorizontalPoints {
            point1,
            point1_position,
            point2,
            point2_position,
            ..
        } => {
            let mut v = json!({
                "id": cid(c), "type": "HorizontalPoints", "entities": [s(point1), s(point2)],
            });
            if let Some(p) = point_roles(&[*point1_position, *point2_position]) {
                v["positions"] = p;
            }
            v
        }
        Constraint::VerticalPoints {
            point1,
            point1_position,
            point2,
            point2_position,
            ..
        } => {
            let mut v = json!({
                "id": cid(c), "type": "VerticalPoints", "entities": [s(point1), s(point2)],
            });
            if let Some(p) = point_roles(&[*point1_position, *point2_position]) {
                v["positions"] = p;
            }
            v
        }
    }
}

fn cid(c: &Constraint) -> String {
    c.id().to_string()
}

/// The `positions` array for a constraint whose point slots MAY name an
/// owner+role, or `None` when every slot is `Arbitrary`.
///
/// Emitting nothing in the all-arbitrary case is what keeps every constraint
/// authored before SKETCH-V2 P3 byte-identical on the wire — the same
/// discipline `Coincident` has used since W0b.
fn point_roles(roles: &[CurvePosition]) -> Option<Value> {
    if roles.iter().all(CurvePosition::is_arbitrary) {
        return None;
    }
    Some(Value::Array(
        roles
            .iter()
            .map(|r| Value::String(curve_position_role(*r).to_string()))
            .collect(),
    ))
}

fn curve_position_str(p: CurvePosition) -> &'static str {
    match p {
        CurvePosition::Start => "Start",
        CurvePosition::End => "End",
        CurvePosition::Center => "Center",
        CurvePosition::Arbitrary => "Arbitrary",
    }
}

/// Same tokens, but `Arbitrary` renders as the EMPTY role — the spelling a
/// `positions` slot uses when the operand is a point entity in its own right.
fn curve_position_role(p: CurvePosition) -> &'static str {
    match p {
        CurvePosition::Arbitrary => "",
        other => curve_position_str(other),
    }
}

fn anchor_to_wire(anchor: &AnchorIntent) -> Value {
    serde_json::to_value(anchor).unwrap_or_else(|_| json!({}))
}

fn element_kind_str(kind: ElementKind) -> &'static str {
    match kind {
        ElementKind::Face => "face",
        ElementKind::Edge => "edge",
        ElementKind::Vertex => "vertex",
    }
}

fn parse_dof(result: &Value) -> u32 {
    result
        .get("dof")
        .and_then(Value::as_i64)
        .map(|d| d.max(0) as u32)
        .unwrap_or(0)
}

/// Parses a solver `positions` map (`{handle: [x, y]}`), keyed by the point
/// entity id (the wire handle for a point).
fn parse_positions(v: Option<&Value>) -> BTreeMap<String, [f64; 2]> {
    let Some(obj) = v.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    obj.iter()
        .filter_map(|(k, xy)| {
            let a = xy.as_array()?;
            let x = a.first()?.as_f64()?;
            let y = a.get(1)?.as_f64()?;
            Some((k.clone(), [x, y]))
        })
        .collect()
}

/// Parses a solver `curves` map (`{entityId: {radius?, startAngle?, endAngle?}}`)
/// — SCHEMA §7.4's additive companion to `positions`, carrying what a drag changed
/// that is NOT a point coordinate (a radius drag moves no point; an arcEnd drag
/// reshapes the arc; a Tangent propagates a plain point drag into a neighbour's
/// radius).
///
/// The key is absent on a pre-SP-2 worker ⇒ empty map (optional/additive, exactly
/// like `conflicting`). Members are individually optional: an absent member is
/// UNCHANGED, never zero. Finiteness is NOT enforced here (mirroring
/// [`parse_positions`]); the typed apply step drops non-finite values.
fn parse_curves(v: Option<&Value>) -> BTreeMap<String, CurveParamsDto> {
    let Some(obj) = v.and_then(Value::as_object) else {
        return BTreeMap::new();
    };
    obj.iter()
        .filter_map(|(k, members)| {
            let m = members.as_object()?;
            Some((
                k.clone(),
                CurveParamsDto {
                    radius: m.get("radius").and_then(Value::as_f64),
                    start_angle: m.get("startAngle").and_then(Value::as_f64),
                    end_angle: m.get("endAngle").and_then(Value::as_f64),
                },
            ))
        })
        .collect()
}

/// Parses a solver `entityStates` map (`{entityId: token}`) — SCHEMA §7.4's
/// per-entity constrained state, keyed by WIRE entity id (the `curves` keyspace).
///
/// Absent ⇒ empty map: the worker had **nothing to say** (a pre-field worker, or an
/// ellipse-bearing sketch whose naive-DOF fallback produced no diagnosis), never
/// "everything is unconstrained". An UNRECOGNIZED token drops that ENTRY only —
/// §7.4 says a reader treats it as unknown, so it is neither an error frame nor a
/// default (defaulting would assert a state the worker never claimed). `SolveDrag`
/// never carries the field, so [`parse_solve_drag`] does not call this.
fn parse_entity_states(v: Option<&Value>) -> EntityStates {
    let Some(obj) = v.and_then(Value::as_object) else {
        return EntityStates::new();
    };
    obj.iter()
        .filter_map(|(k, token)| Some((k.clone(), EntityConstrainedState::parse(token.as_str()?)?)))
        .collect()
}

/// Validates the frame-level binary section table shared by region and mesh
/// parsers. Alignment gaps are permitted; duplicate names, overlap, overflow,
/// and out-of-tail sections are not.
pub(super) fn validate_bin_sections<'a>(
    context: &str,
    sections: &'a [BinSection],
    tail: &[u8],
) -> Result<HashMap<&'a str, &'a BinSection>, String> {
    if sections.is_empty() && !tail.is_empty() {
        return Err(format!(
            "{context}: binary tail present without named sections"
        ));
    }
    let mut by_name = HashMap::with_capacity(sections.len());
    let mut intervals = Vec::with_capacity(sections.len());
    for section in sections {
        if section.name.is_empty() {
            return Err(format!("{context}: empty binary section name"));
        }
        if by_name.insert(section.name.as_str(), section).is_some() {
            return Err(format!(
                "{context}: duplicate binary section {:?}",
                section.name
            ));
        }
        let start = section.off as usize;
        let end = start
            .checked_add(section.len as usize)
            .ok_or_else(|| format!("{context}: binary section range overflow"))?;
        if end > tail.len() {
            return Err(format!(
                "{context}: binary section {:?} out of bounds",
                section.name
            ));
        }
        intervals.push((start, end, section.name.as_str()));
    }
    intervals.sort_unstable_by_key(|interval| interval.0);
    for pair in intervals.windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(format!(
                "{context}: binary sections {:?} and {:?} overlap",
                pair[0].2, pair[1].2
            ));
        }
    }
    Ok(by_name)
}

pub(super) fn reject_unreferenced_sections(
    context: &str,
    sections: &HashMap<&str, &BinSection>,
    referenced: &HashSet<String>,
) -> Result<(), String> {
    let mut unreferenced: Vec<&str> = sections
        .keys()
        .copied()
        .filter(|name| !referenced.contains(*name))
        .collect();
    unreferenced.sort_unstable();
    if unreferenced.is_empty() && referenced.len() == sections.len() {
        return Ok(());
    }
    Err(format!(
        "{context}: unreferenced/unexpected binary sections {unreferenced:?}"
    ))
}

/// Decodes one required region `previewTriangles` section (f32 xyz vertices then
/// u32 indices) into planar `(u,v)` positions + triangle indices.
fn parse_preview_triangles(
    v: Option<&Value>,
    hole_count: usize,
    sections: &HashMap<&str, &BinSection>,
    tail: &[u8],
    context: &str,
) -> Result<(PreviewTrianglesDto, String), String> {
    let pt = v
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{context}: missing/invalid previewTriangles object"))?;
    if pt.get("format").and_then(Value::as_str) != Some("f32xyz+u32idx") {
        return Err(format!("{context}: invalid previewTriangles format"));
    }
    let section_name = required_nonempty_string(pt.get("bin"), context, "previewTriangles.bin")?;
    let vertex_count = required_nonzero_count(pt.get("vertexCount"), context, "vertexCount")?;
    let triangle_count = required_nonzero_count(pt.get("triangleCount"), context, "triangleCount")?;
    let holes_subtracted = required_holes_subtracted(pt.get("holesSubtracted"), context)?;
    if holes_subtracted as usize != hole_count {
        return Err(format!(
            "{context}: holesSubtracted {holes_subtracted} != holes.len() {hole_count}"
        ));
    }
    let section = sections
        .get(section_name.as_str())
        .copied()
        .ok_or_else(|| format!("{context}: missing binary section {section_name:?}"))?;
    let expected_len = preview_triangle_payload_len(vertex_count, triangle_count, context)?;
    if section.len as usize != expected_len {
        return Err(format!(
            "{context}: binary section length {} != expected {expected_len}",
            section.len
        ));
    }
    let start = section.off as usize;
    let bytes = tail
        .get(start..start + expected_len)
        .ok_or_else(|| format!("{context}: binary section out of bounds"))?;
    let positions = decode_region_positions(bytes, vertex_count, context)?;
    let indices = decode_region_indices(bytes, vertex_count, triangle_count, context)?;
    Ok((
        PreviewTrianglesDto {
            positions,
            indices,
            holes_subtracted,
        },
        section_name,
    ))
}

fn required_nonzero_count(
    value: Option<&Value>,
    context: &str,
    field: &str,
) -> Result<usize, String> {
    let raw = value
        .and_then(Value::as_u64)
        .filter(|count| *count > 0)
        .ok_or_else(|| format!("{context}: missing/invalid nonzero {field}"))?;
    usize::try_from(raw).map_err(|_| format!("{context}: {field} exceeds usize"))
}

fn required_holes_subtracted(value: Option<&Value>, context: &str) -> Result<u32, String> {
    let raw = value
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{context}: missing/invalid holesSubtracted"))?;
    u32::try_from(raw).map_err(|_| format!("{context}: holesSubtracted exceeds u32"))
}

fn preview_triangle_payload_len(
    vertex_count: usize,
    triangle_count: usize,
    context: &str,
) -> Result<usize, String> {
    let vertex_bytes = vertex_count
        .checked_mul(12)
        .ok_or_else(|| format!("{context}: vertex byte count overflow"))?;
    let index_bytes = triangle_count
        .checked_mul(3)
        .and_then(|count| count.checked_mul(4))
        .ok_or_else(|| format!("{context}: index byte count overflow"))?;
    vertex_bytes
        .checked_add(index_bytes)
        .ok_or_else(|| format!("{context}: triangle payload length overflow"))
}

fn decode_region_positions(
    bytes: &[u8],
    vertex_count: usize,
    context: &str,
) -> Result<Vec<f64>, String> {
    let mut positions = Vec::with_capacity(vertex_count * 2);
    for index in 0..vertex_count {
        let base = index * 12;
        let xyz = [
            read_f32(bytes, base, context)?,
            read_f32(bytes, base + 4, context)?,
            read_f32(bytes, base + 8, context)?,
        ];
        if xyz.iter().any(|value| !value.is_finite()) {
            return Err(format!("{context}: vertex[{index}] is non-finite"));
        }
        if xyz[2] != 0.0 {
            return Err(format!("{context}: vertex[{index}] is not plane-local"));
        }
        positions.extend([f64::from(xyz[0]), f64::from(xyz[1])]);
    }
    Ok(positions)
}

fn decode_region_indices(
    bytes: &[u8],
    vertex_count: usize,
    triangle_count: usize,
    context: &str,
) -> Result<Vec<u32>, String> {
    let index_count = triangle_count * 3;
    let index_base = vertex_count * 12;
    let mut indices = Vec::with_capacity(index_count);
    for position in 0..index_count {
        let index = read_u32(bytes, index_base + position * 4, context)?;
        if index as u64 >= vertex_count as u64 {
            return Err(format!(
                "{context}: triangle index {index} outside vertexCount {vertex_count}"
            ));
        }
        indices.push(index);
    }
    Ok(indices)
}

fn read_f32(bytes: &[u8], offset: usize, context: &str) -> Result<f32, String> {
    let raw: [u8; 4] = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| format!("{context}: truncated f32"))?
        .try_into()
        .map_err(|_| format!("{context}: invalid f32 width"))?;
    Ok(f32::from_le_bytes(raw))
}

fn read_u32(bytes: &[u8], offset: usize, context: &str) -> Result<u32, String> {
    let raw: [u8; 4] = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| format!("{context}: truncated u32"))?
        .try_into()
        .map_err(|_| format!("{context}: invalid u32 width"))?;
    Ok(u32::from_le_bytes(raw))
}

// ─────────────────────────────────────────────────────────────────────────────
// Small helpers
// ─────────────────────────────────────────────────────────────────────────────

fn parse_kind(s: &str) -> ElementKind {
    match s {
        "edge" => ElementKind::Edge,
        "vertex" => ElementKind::Vertex,
        _ => ElementKind::Face,
    }
}

fn str_array(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

fn u64_at(v: Option<&Value>, key: &str) -> u64 {
    v.and_then(|o| o.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **INVERTED by UX-2026-09-14 WP-1 (2026-09-15), deliberately.** This golden
    /// used to pin `hostFace` being DROPPED (VF-B5a: a core-only dependency field
    /// with no wire consumer). SCHEMA §7.3 now carries it, because the worker
    /// resolves it at the `Sketch` step and re-seats the sketch onto the face it
    /// names — dropping it restores exactly the B1 defect, a sketch left behind at
    /// a stale plane cutting at the wrong depth with no diagnostic. What the test
    /// pins now is the full contract: the key AND its `frameTransportVersion`
    /// reach `params`, and it still does NOT become a wire `inputs[]` entry.
    #[test]
    fn sketch_host_face_reaches_the_wire_params_but_not_inputs() {
        use onecad_core::document::record::{PlaneKind, SketchOpParams, SketchPlaneRef};
        use onecad_core::document::refs::{ElementKind, ElementRef, PrimaryRef};
        use onecad_core::ids::{ElementId, SketchId};
        use onecad_core::math::Vec3;

        let body = BodyId(Uuid::from_u128(0x77));
        let op = Operation::Known(KnownOperation::Sketch(SketchOpParams {
            sketch: SketchId(Uuid::from_u128(0x11)),
            plane: SketchPlaneRef {
                kind: PlaneKind::Xy,
                origin: Vec3::new_unchecked(0.0, 0.0, 0.0),
                x_axis: Vec3::new_unchecked(0.0, 1.0, 0.0),
                y_axis: Vec3::new_unchecked(-1.0, 0.0, 0.0),
                normal: Vec3::new_unchecked(0.0, 0.0, 1.0),
                extra: Default::default(),
            },
            entities: vec![],
            constraints: vec![],
            host_face: Some(ElementRef {
                import_source_identity: None,
                primary: Some(PrimaryRef {
                    body,
                    element: ElementId::new("el_top"),
                    kind: ElementKind::Face,
                    extra: Default::default(),
                }),
                intent: None,
                anchor: None,
                extra: Default::default(),
            }),
            extra: Default::default(),
        }));
        let lowered = preview_wire_op(&op, "op_1");
        assert_eq!(lowered["opType"], "Sketch");
        assert_eq!(
            lowered["params"]["hostFace"]["primary"]["elementId"], "el_top",
            "hostFace must reach the worker verbatim, got {}",
            lowered["params"]
        );
        assert_eq!(
            lowered["params"]["frameTransportVersion"], 1,
            "the transport policy version rides beside it (SCHEMA §7.3), got {}",
            lowered["params"]
        );
        // …and it is STILL not echoed into the §7.3 `inputs[]` array: the `Sketch`
        // step resolves the host itself (the `mate.target` rule), because the
        // generic input pre-flight would zero the plan's bodies on an unresolved
        // host AND skip the very op that materialises the sketch.
        assert_eq!(lowered["inputs"], serde_json::json!([]));

        // A world/datum sketch renders NEITHER key, so its plan frame is
        // byte-identical to every build before this one.
        let Operation::Known(KnownOperation::Sketch(mut params)) = op else {
            unreachable!("built a Sketch op above")
        };
        params.host_face = None;
        let plain = preview_wire_op(&Operation::Known(KnownOperation::Sketch(params)), "op_1");
        assert!(plain["params"].get("hostFace").is_none());
        assert!(plain["params"].get("frameTransportVersion").is_none());
    }

    /// A record authored against a LATER transport policy keeps ITS version.
    ///
    /// `frameTransportVersion` is not a typed field of `SketchOpParams`, so a
    /// document written by a newer build carries it in the params `extra` map and
    /// round-trips it verbatim (M2). Stamping this build's `1` over it would hand
    /// the worker a version the producer never authored: the §13 refusal could
    /// never fire and the sketch would be re-seated under a rule nobody asked for.
    #[test]
    fn a_stored_frame_transport_version_is_never_overwritten_by_this_builds_default() {
        use onecad_core::document::record::{PlaneKind, SketchOpParams, SketchPlaneRef};
        use onecad_core::document::refs::{ElementKind, ElementRef, PrimaryRef};
        use onecad_core::ids::{ElementId, SketchId};
        use onecad_core::math::Vec3;

        let mut params = SketchOpParams {
            sketch: SketchId(Uuid::from_u128(0x11)),
            plane: SketchPlaneRef {
                kind: PlaneKind::Xy,
                origin: Vec3::new_unchecked(0.0, 0.0, 0.0),
                x_axis: Vec3::new_unchecked(0.0, 1.0, 0.0),
                y_axis: Vec3::new_unchecked(-1.0, 0.0, 0.0),
                normal: Vec3::new_unchecked(0.0, 0.0, 1.0),
                extra: Default::default(),
            },
            entities: vec![],
            constraints: vec![],
            host_face: Some(ElementRef {
                import_source_identity: None,
                primary: Some(PrimaryRef {
                    body: BodyId(Uuid::from_u128(0x77)),
                    element: ElementId::new("el_top"),
                    kind: ElementKind::Face,
                    extra: Default::default(),
                }),
                intent: None,
                anchor: None,
                extra: Default::default(),
            }),
            extra: Default::default(),
        };
        params
            .extra
            .insert("frameTransportVersion".into(), Value::from(2));
        // The record survives a full document round-trip with the unknown key in
        // place — the shape a newer build actually leaves on disk.
        let round_tripped: SketchOpParams =
            serde_json::from_value(serde_json::to_value(&params).expect("serialize"))
                .expect("deserialize");
        assert_eq!(
            round_tripped.extra.get("frameTransportVersion"),
            Some(&Value::from(2)),
            "the unknown key must survive the round trip for this test to mean anything"
        );
        let lowered = preview_wire_op(
            &Operation::Known(KnownOperation::Sketch(round_tripped)),
            "op_1",
        );
        assert_eq!(
            lowered["params"]["frameTransportVersion"], 2,
            "a stored version reaches the worker unchanged, got {}",
            lowered["params"]
        );
    }

    /// SCHEMA §7.2 `sketchPlacement`: MALFORMED is a malformed `planStep`, not
    /// "absent".
    ///
    /// Absent means "the authored plane is current". The worker has already
    /// materialised the transported frame into the step it executed, so silently
    /// degrading a malformed placement to absent would leave Rust believing the
    /// authored plane while every downstream feature of that same regen was cut
    /// against a different one.
    #[test]
    fn a_malformed_sketch_placement_rejects_the_plan_step() {
        let step = |placement: Value| -> Result<PlanStepEvent, String> {
            parse_plan_step(
                &json!({ "stepIndex": 0, "bodyEvents": [], "sketchPlacement": placement }),
                0,
            )
        };
        let basis = json!({
            "origin": [0.0, 0.0, 25.0],
            "xAxis": [0.0, 1.0, 0.0],
            "yAxis": [-1.0, 0.0, 0.0],
            "normal": [0.0, 0.0, 1.0],
        });

        let ok = step(json!({ "plane": basis, "translationMm": 15.0, "rotationDeg": 0.0 }))
            .expect("a well-formed placement parses");
        let adopted = ok.sketch_placement.expect("adopted");
        assert!((adopted.plane.origin.z - 25.0).abs() < 1e-12);
        assert!((adopted.translation_mm - 15.0).abs() < 1e-12);

        let mut no_normal = basis.as_object().expect("object").clone();
        no_normal.remove("normal");
        let err = step(json!({ "plane": no_normal })).expect_err("a missing axis is rejected");
        assert!(err.contains("normal"), "reason names the axis, got {err}");

        let mut skewed = basis.as_object().expect("object").clone();
        skewed.insert("yAxis".into(), json!([0.0, 1.0, 0.0]));
        assert!(step(json!({ "plane": skewed }))
            .expect_err("a non-orthogonal basis is rejected")
            .contains("orthogonal"));

        let mut long = basis.as_object().expect("object").clone();
        long.insert("xAxis".into(), json!([0.0, 2.0, 0.0]));
        assert!(step(json!({ "plane": long }))
            .expect_err("a non-unit axis is rejected")
            .contains("unit"));

        let mut left_handed = basis.as_object().expect("object").clone();
        left_handed.insert("normal".into(), json!([0.0, 0.0, -1.0]));
        assert!(step(json!({ "plane": left_handed }))
            .expect_err("a left-handed basis is rejected")
            .contains("left-handed"));

        let mut nan = basis.as_object().expect("object").clone();
        nan.insert("origin".into(), json!([0.0, 0.0, "nope"]));
        assert!(
            step(json!({ "plane": nan })).is_err(),
            "a non-number is rejected"
        );

        // ABSENT still means absent — the authored plane stands and the step parses.
        assert!(
            parse_plan_step(&json!({ "stepIndex": 0, "bodyEvents": [] }), 0)
                .expect("no placement parses")
                .sketch_placement
                .is_none()
        );
    }

    /// MEASURE V1a: `magnitude` / `size` / `curveType` used to be DROPPED here.
    #[test]
    fn parse_query_element_keeps_the_measurable_descriptor_fields() {
        let result = json!({
            "elementId": "el_7",
            "topoKey": "f:22",
            "bodyId": "body_1",
            "kind": "face",
            "present": true,
            "descriptor": {
                "center": [1.0, 2.0, 3.0],
                "normal": [0.0, 0.0, 1.0],
                "hasNormal": true,
                "surfaceType": 0,
                "curveType": 0,
                "size": 44.72,
                "magnitude": 800.0,
            },
        });
        let info = parse_query_element(&result).expect("present element");
        assert_eq!(info.element_id, "el_7");
        assert_eq!(info.kind, "face");
        assert_eq!(info.surface_type, 0);
        assert_eq!(info.curve_type, 0);
        assert!((info.magnitude - 800.0).abs() < 1e-9);
        assert!((info.size - 44.72).abs() < 1e-9);
    }

    /// A descriptor that carries no curve type must read as −1, NOT 0 —
    /// `GeomAbs_Line` is 0, so a defaulted 0 would claim "this is a line"
    /// (the same trap `surface_type` already guards against for `GeomAbs_Plane`).
    #[test]
    fn parse_query_element_missing_type_ordinals_are_negative_one() {
        let result = json!({
            "elementId": "el_9",
            "kind": "edge",
            "descriptor": { "magnitude": 40.0 },
        });
        let info = parse_query_element(&result).expect("present element");
        assert_eq!(info.surface_type, -1);
        assert_eq!(info.curve_type, -1);
        assert!((info.magnitude - 40.0).abs() < 1e-9);
        assert!((info.size - 0.0).abs() < 1e-9);
    }

    /// `present: false` (a stale pick after an edit) stays `None`, so a vanished
    /// element can never be measured as a zero-area face at the origin.
    #[test]
    fn parse_query_element_absent_is_none() {
        assert!(parse_query_element(&json!({ "elementId": "el_9", "present": false })).is_none());
    }

    #[test]
    fn body_topology_requires_both_bounded_counts() {
        let body = BodyId(Uuid::from_u128(7));
        assert_eq!(query_body_topology_args(body)["bodyId"], body_id_wire(body));
        let parsed =
            parse_body_topology("body_7".into(), &json!({ "solidCount": 1, "faceCount": 6 }))
                .expect("valid topology");
        assert_eq!((parsed.solid_count, parsed.face_count), (1, 6));
        assert!(parse_body_topology("body_7".into(), &json!({ "solidCount": 1 })).is_err());
        assert!(parse_body_topology(
            "body_7".into(),
            &json!({ "solidCount": 1, "faceCount": u64::from(u32::MAX) + 1 }),
        )
        .is_err());
    }

    #[test]
    fn body_id_round_trips_through_wire() {
        let b = BodyId(Uuid::from_u128(0x4a1));
        let wire = body_id_wire(b);
        assert!(wire.starts_with("body_"));
        assert_eq!(parse_body_id(&wire).unwrap(), b);
    }

    #[test]
    fn job_id_wire_is_lossless_for_counter_minted_ids() {
        // JobId collision-safety invariant: counter-minted ids (u128::from(u64))
        // truncate to u64 losslessly, so distinct counters ⇒ distinct wire ids.
        for counter in [0u64, 1, 2, 88, u32::MAX as u64, u64::MAX] {
            let job = JobId(Uuid::from_u128(u128::from(counter)));
            assert_eq!(job_id_wire(job), counter, "wire id must equal the counter");
        }
        // A large counter and its successor never collide on the wire.
        let a = JobId(Uuid::from_u128(u128::from(u64::MAX - 1)));
        let b = JobId(Uuid::from_u128(u128::from(u64::MAX)));
        assert_ne!(job_id_wire(a), job_id_wire(b));
    }

    // ── SCHEMA §7.5 ResolveRefs echo ─────────────────────────────────────────

    fn resolve_req(snapshot: u64, ref_ids: &[&str]) -> ResolveRequest {
        use onecad_core::regen::ResolveRef;

        ResolveRequest {
            snapshot_id: SnapshotId(snapshot),
            refs: ref_ids
                .iter()
                .map(|id| ResolveRef {
                    ref_id: (*id).to_string(),
                    element: ElementRef {
                        import_source_identity: None,
                        primary: None,
                        intent: None,
                        anchor: None,
                        extra: Default::default(),
                    },
                })
                .collect(),
        }
    }

    #[test]
    fn resolve_refs_rejects_malformed_needs_repair_instead_of_dropping_it() {
        let req = resolve_req(9, &["op.input0"]);
        let result = json!({"resolutions": [{
            "refId": "op.input0", "snapshotId": 9, "revision": 4,
            "outcome": "needsRepair", "needsRepair": {
                "reason": "no-candidates", "candidates": [], "ladderFailed": "invalid"
            }
        }]});
        assert!(validate_resolve_refs_result(&req, &result)
            .unwrap_err()
            .contains("invalid outcome payload"));
    }

    #[test]
    fn resolve_refs_rejects_duplicate_or_mismatched_repair_identity() {
        let req = resolve_req(9, &["op.input0"]);
        let mut result = json!({"resolutions": [{
            "refId": "op.input0", "snapshotId": 9, "revision": 4,
            "outcome": "needsRepair", "needsRepair": {
                "refId": "op.other", "ladderFailed": "descriptor",
                "reason": "no-candidates", "candidates": []
            }
        }]});
        assert!(validate_resolve_refs_result(&req, &result)
            .unwrap_err()
            .contains("repair refId mismatch"));
        result["resolutions"][0]["needsRepair"]["refId"] = json!("op.input0");
        assert!(validate_resolve_refs_result(&req, &result).is_ok());
        let duplicate_req = resolve_req(9, &["op.input0", "op.input0"]);
        let first = result["resolutions"][0].clone();
        result["resolutions"].as_array_mut().unwrap().push(first);
        assert!(validate_resolve_refs_result(&duplicate_req, &result)
            .unwrap_err()
            .contains("duplicate refId"));
        let distinct_req = resolve_req(9, &["op.input0", "op.input1"]);
        assert!(validate_resolve_refs_result(&distinct_req, &result)
            .unwrap_err()
            .contains("mismatched refId"));
    }

    #[test]
    fn resolve_refs_retains_unknown_repair_reason_and_empty_anchor() {
        let req = resolve_req(9, &["op.input0"]);
        let result = json!({"resolutions": [{
            "refId": "op.input0", "snapshotId": 9, "revision": 4,
            "bodyId": body_id_wire(BodyId(Uuid::from_u128(3))), "outcome": "needsRepair",
            "needsRepair": {"ladderFailed": "descriptor", "reason": "future-reason",
                            "anchor": {}, "candidates": []}
        }]});
        assert!(validate_resolve_refs_result(&req, &result).is_ok());
        let parsed = parse_resolve_refs(&result);
        assert_eq!(parsed.len(), 1);
        let ResolveOutcome::NeedsRepair(item) = &parsed[0].outcome else {
            panic!("expected repair")
        };
        assert_eq!(item.ref_id, "op.input0");
        assert!(item.anchor.is_none());
        assert_eq!(serde_json::to_value(item).unwrap()["reason"], "unknown");
    }

    #[test]
    fn resolve_refs_preserves_and_validates_full_import_source_identity() {
        let body = Uuid::from_u128(3);
        let mut req = resolve_req(9, &["op.input0"]);
        req.refs[0].element = serde_json::from_value(json!({
            "primary": {"bodyId": body, "elementId": "el_face", "kind": "face"},
            "importSourceIdentity": {"version": 1, "sourceSha256": "a".repeat(64),
                "codec": "step", "codecVersion": "occt-step-stream-v1", "readerPolicy": "step-v1",
                "kernelFingerprint": "0a6a1dce34181289", "producerRecordId": Uuid::from_u128(5),
                "bodyId": body, "unitScaleBits": "3ff0000000000000",
                "sourceAddress": {"kind": "step", "rootEntityLabel": 3, "occurrencePath": [], "faceEntityLabel": 7}}
        })).unwrap();
        let args = resolve_refs_args(&req);
        let mut expected =
            serde_json::to_value(req.refs[0].element.import_source_identity.as_ref().unwrap())
                .unwrap();
        expected["bodyId"] = json!(body_id_wire(BodyId(body)));
        assert_eq!(args["refs"][0]["importSourceIdentity"], expected);
        assert!(validate_import_source_identities(&args).is_ok());
        let mut malformed = args.clone();
        malformed["refs"][0]["importSourceIdentity"]["sourceAddress"]["faceEntityLabel"] = json!(0);
        assert!(validate_import_source_identities(&malformed).is_err());
    }

    #[test]
    fn resolve_refs_echo_validates_snapshot_ref_id_and_arity() {
        let req = resolve_req(5012, &["op_5.input0", "op_5.input1"]);
        let good = json!({"resolutions": [
            {"refId": "op_5.input0", "snapshotId": 5012, "revision": 44,
             "bodyId": "body_3", "outcome": "unchanged", "elementId": "el_a"},
            {"refId": "op_5.input1", "snapshotId": 5012, "revision": 44,
             "outcome": "needsRepair", "needsRepair": {"refId": "op_5.input1",
             "ladderFailed": "descriptor", "reason": "no-candidates", "candidates": []}},
        ]});
        assert!(validate_resolve_refs_result(&req, &good).is_ok());

        // The load-bearing one: a resolution computed against ANOTHER snapshot must
        // not be filed under the requested one — that is the stale-candidate bind.
        let wrong_snapshot = json!({"resolutions": [
            {"refId": "op_5.input0", "snapshotId": 4999, "revision": 44, "outcome": "unchanged"},
            {"refId": "op_5.input1", "snapshotId": 5012, "revision": 44, "outcome": "unchanged"},
        ]});
        let err = validate_resolve_refs_result(&req, &wrong_snapshot).unwrap_err();
        assert!(err.contains("echoed snapshot 4999"), "{err}");

        // A worker that echoes nothing is refused too: silence is exactly the state
        // this echo exists to eliminate, so it cannot be the tolerated case.
        let no_echo = json!({"resolutions": [
            {"refId": "op_5.input0", "outcome": "unchanged"},
            {"refId": "op_5.input1", "outcome": "unchanged"},
        ]});
        assert!(validate_resolve_refs_result(&req, &no_echo)
            .unwrap_err()
            .contains("no snapshotId echo"));

        // Order is identity here: swapped resolutions would attach one ref's
        // evidence to the other's repair dialog.
        let swapped = json!({"resolutions": [
            {"refId": "op_5.input1", "snapshotId": 5012, "outcome": "unchanged"},
            {"refId": "op_5.input0", "snapshotId": 5012, "outcome": "unchanged"},
        ]});
        assert!(validate_resolve_refs_result(&req, &swapped)
            .unwrap_err()
            .contains("mismatched refId"));

        let short = json!({"resolutions": [
            {"refId": "op_5.input0", "snapshotId": 5012, "outcome": "unchanged"},
        ]});
        assert!(validate_resolve_refs_result(&req, &short)
            .unwrap_err()
            .contains("expected 2 resolutions"));

        assert!(validate_resolve_refs_result(&req, &json!({}))
            .unwrap_err()
            .contains("missing resolutions array"));
    }

    #[test]
    fn resolve_refs_rejects_wrong_or_unproven_body_provenance() {
        use onecad_core::document::refs::{ElementKind, PrimaryRef};
        let mut req = resolve_req(9, &["op.input0"]);
        req.refs[0].element.primary = Some(PrimaryRef {
            body: BodyId(Uuid::from_u128(3)),
            element: ElementId::new("el_a"),
            kind: ElementKind::Face,
            extra: Default::default(),
        });
        let primary_body = body_id_wire(BodyId(Uuid::from_u128(3)));
        let base = json!({"resolutions": [{
            "refId": "op.input0", "snapshotId": 9, "revision": 4,
            "bodyId": primary_body, "outcome": "unchanged", "elementId": "el_a"
        }]});
        assert!(validate_resolve_refs_result(&req, &base).is_ok());

        let mut wrong = base.clone();
        wrong["resolutions"][0]["bodyId"] = json!("body_4");
        assert!(validate_resolve_refs_result(&req, &wrong)
            .unwrap_err()
            .contains("!= primary"));

        let mut absent = base.clone();
        absent["resolutions"][0]
            .as_object_mut()
            .unwrap()
            .remove("bodyId");
        assert!(validate_resolve_refs_result(&req, &absent)
            .unwrap_err()
            .contains("omitted bodyId"));

        absent["resolutions"][0]["outcome"] = json!("needsRepair");
        absent["resolutions"][0]["needsRepair"] =
            json!({"ladderFailed": "descriptor", "reason": "no-candidates", "candidates": []});
        assert!(validate_resolve_refs_result(&req, &absent).is_ok());
    }

    #[test]
    fn parse_resolve_refs_carries_the_echo_onto_every_resolution() {
        let result = json!({"resolutions": [
            {"refId": "op_5.input0", "snapshotId": 5012, "revision": 44,
             "bodyId": "body_00000000-0000-0000-0000-000000000003",
             "outcome": "autoBind", "elementId": "el_a", "score": 0.94, "margin": 0.31,
             "topoKey": "f:1"},
        ]});
        let parsed = parse_resolve_refs(&result);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].snapshot_id, SnapshotId(5012));
        assert_eq!(parsed[0].revision, 44);
        assert_eq!(
            parsed[0].body_id,
            Some(BodyId(Uuid::from_u128(3))),
            "the echoed body is parsed back out of its wire form"
        );
    }

    #[test]
    fn parse_body_id_rejects_bad_shapes() {
        assert!(parse_body_id("body_not-a-uuid").is_err());
        assert!(parse_body_id("7").is_err(), "missing prefix");
        assert!(
            parse_body_id("body_00000000-0000-0000-0000-000000000001:x").is_err(),
            "non-integer ordinal"
        );
        assert!(
            parse_body_id("body_not-a-uuid:0").is_err(),
            "split child with non-uuid opId"
        );
    }

    // Serializes the interner-mutating tests: the split interner is a process-global,
    // and `clear_split_interner_for_test` wipes it, so two such tests must not race.
    static INTERNER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn split_child_body_id_round_trips_and_is_deterministic() {
        let _guard = INTERNER_TEST_LOCK.lock().unwrap();
        // A split child parses to a DERIVED uuid (not the opId), and body_id_wire
        // rebuilds the EXACT `body_<opId>:<k>` string via the interner (SCHEMA §2).
        let op = Uuid::from_u128(0xABCD);
        let s0 = format!("body_{op}:0");
        let s1 = format!("body_{op}:1");
        let child0 = parse_body_id(&s0).unwrap();
        let child1 = parse_body_id(&s1).unwrap();
        assert_ne!(child0, child1, "distinct ordinals → distinct ids");
        assert_ne!(child0, BodyId(op), "child id is NOT the opId uuid");
        assert_eq!(
            body_id_wire(child0),
            s0,
            "round-trips to the exact wire form"
        );
        assert_eq!(body_id_wire(child1), s1);
        // Deterministic (pure function of opId + k) — a re-parse yields the same id.
        assert_eq!(parse_body_id(&s0).unwrap(), child0);
        // split_parts recovers (opId, k) for adoption.
        assert_eq!(split_parts(child0), Some((op, 0)));
        assert_eq!(split_parts(child1), Some((op, 1)));
        assert_eq!(
            split_parts(BodyId(op)),
            None,
            "a plain NewBody id is not a split child"
        );
    }

    #[test]
    fn split_child_reinterns_after_fresh_process_simulation() {
        let _guard = INTERNER_TEST_LOCK.lock().unwrap();
        // A worker mint parses the child + interns it (the warm-process path).
        let op = Uuid::from_u128(0xF00D);
        let child = parse_body_id(&format!("body_{op}:1")).unwrap();
        assert_eq!(body_id_wire(child), format!("body_{op}:1"));

        // Simulate a FRESH PROCESS: nothing parsed yet, interner empty.
        clear_split_interner_for_test();
        // PRE-FIX behavior (the gap): body_id_wire MISSES and renders the bare derived
        // uuid — an id the worker never minted ⇒ REF_UNRESOLVED for any downstream ref.
        assert_eq!(
            body_id_wire(child),
            format!("body_{}", child.0),
            "pre-fix: a cold interner renders the wrong (bare-uuid) id"
        );
        assert_ne!(body_id_wire(child), format!("body_{op}:1"));

        // THE FIX: re-intern from the persisted split_of (opId, k) — exactly what
        // DocumentRuntime does at open — and the render is correct again.
        let rederived = intern_split_child(op, 1);
        assert_eq!(
            rederived, child,
            "re-intern derives the SAME BodyId (deterministic)"
        );
        assert_eq!(
            body_id_wire(child),
            format!("body_{op}:1"),
            "fixed: the persisted split_of repopulates the interner"
        );
        clear_split_interner_for_test(); // leave the interner clean for other tests
    }

    #[test]
    fn high_ordinal_child_full_identity_round_trip() {
        let _guard = INTERNER_TEST_LOCK.lock().unwrap();
        // WP-0: ordinal 300 exceeds the deleted 256-probe cap. The whole chain —
        // parse → registry origin stamp → fresh-process re-intern → wire render —
        // must hold for ANY ordinal, or a >256-solid op (multi-solid STEP import)
        // silently loses bodies on reopen.
        use onecad_core::document::body::{BodyLifecycleEvent, BodyRegistry, SplitOrigin};
        use onecad_core::ids::RecordId;
        let op = Uuid::from_u128(0xBEEF);
        let k = 300;
        let child = parse_body_id(&format!("body_{op}:{k}")).unwrap();

        // Core registry stamps the exact origin (this is what document.json persists).
        let by = RecordId(op);
        let mut reg = BodyRegistry::new();
        reg.fold(0, by, BodyLifecycleEvent::Created { body: child });
        let origin = reg.get(child).expect("registered").split_of;
        assert_eq!(
            origin,
            Some(SplitOrigin { op: by, k }),
            "origin exact at k=300"
        );

        // Fresh process: re-intern from the persisted origin → exact wire form.
        clear_split_interner_for_test();
        let o = origin.unwrap();
        let rederived = intern_split_child(o.op.as_uuid(), o.k);
        assert_eq!(
            rederived, child,
            "persisted origin re-derives the same BodyId"
        );
        assert_eq!(body_id_wire(child), format!("body_{op}:{k}"));
        clear_split_interner_for_test();
    }

    #[test]
    fn plan_step_parses_created_body_and_delta() {
        let op = Uuid::from_u128(0x10);
        let payload = json!({
            "stepIndex": 3,
            "bodyEvents": [ { "kind": "created", "bodyId": format!("body_{op}"), "health": "quarantined" } ],
            "elementMapDelta": {
                "added": [ { "elementId": "el_1", "topoKey": "f:2", "kind": "face", "bodyId": format!("body_{op}") } ],
                "removed": ["el_9"], "relabeled": []
            },
            "needsRepair": [],
            "signatures": { "geometry": "aa", "bodyLifecycle": "bb", "referencedBinding": "cc" },
            "diagnostics": [ { "severity": "warning", "code": "X", "message": "m" } ]
        });
        let step = parse_plan_step(&payload, 3).unwrap();
        assert_eq!(step.step_index, 3);
        assert!(
            matches!(step.body_events[0], BodyLifecycleEvent::Created { body } if body == BodyId(op))
        );
        assert_eq!(
            step.body_health.get(&BodyId(op)),
            Some(&BodyHealth::Quarantined)
        );
        assert_eq!(step.element_map_delta.added[0].body, BodyId(op));
        assert_eq!(step.element_map_delta.removed[0], ElementId::new("el_9"));
        assert_eq!(step.signatures.geometry.as_str(), "aa");
        assert_eq!(step.diagnostics.len(), 1);
    }

    #[test]
    fn plan_step_rejects_unadoptable_body_id() {
        let payload = json!({
            "stepIndex": 0,
            "bodyEvents": [ { "kind": "created", "bodyId": "body_bogus" } ]
        });
        assert!(parse_plan_step(&payload, 0).is_err());
    }

    #[test]
    fn plan_step_requires_matching_integer_step_index() {
        for payload in [json!({}), json!({"stepIndex": "3"})] {
            assert!(parse_plan_step(&payload, 3).is_err());
        }
        assert!(parse_plan_step(&json!({"stepIndex": 3}), 2).is_err());
    }

    /// SCHEMA §3.4 serialization fallback (kernel-hardening WP-H): when an `event`
    /// envelope cannot be serialized, the worker substitutes an event of the SAME
    /// kind whose payload is the documented minimum — `stepIndex`, a `status` of
    /// `"Failed"`, and one `EVENT_SERIALIZATION_FAILED` error diagnostic.
    ///
    /// This asserts the reader half of that contract byte for byte, because the
    /// whole point of the substitute's shape is what it AVOIDS: a payload this
    /// parser rejected would surface as `PROTOCOL_ERROR`, which tears the worker
    /// down and replays the document, instead of as one failed step. `status` is a
    /// key this parser has never read — the substitute carries it for a human
    /// reading the frame — so it must be ignored rather than tripping anything.
    #[test]
    fn plan_step_accepts_the_schema_34_serialization_fallback_payload() {
        let payload = json!({
            "stepIndex": 4,
            "status": "Failed",
            "diagnostics": [ {
                "severity": "error",
                "code": "EVENT_SERIALIZATION_FAILED",
                "message": "non-finite float (NaN/Inf) rejected in envelope"
            } ]
        });
        let step = parse_plan_step(&payload, 4).expect(
            "the §3.4 substitute event must parse as a FAILED STEP, never as a PROTOCOL_ERROR",
        );
        assert_eq!(step.step_index, 4);
        assert_eq!(step.diagnostics.len(), 1, "one diagnostic survives");
        assert_eq!(step.diagnostics[0].code, "EVENT_SERIALIZATION_FAILED");
        assert!(matches!(step.diagnostics[0].severity, Severity::Error));
        assert_eq!(
            step.diagnostics[0].message,
            "non-finite float (NaN/Inf) rejected in envelope"
        );
        // The substitute carries none of the step's real evidence — that is what
        // "the step failed" MEANS here — so nothing must be invented for it.
        assert!(step.body_events.is_empty());
        assert!(step.element_map_delta.added.is_empty());
        assert!(step.needs_repair.is_empty());
    }

    #[test]
    fn needs_repair_injects_step_index_and_keeps_scoring_version() {
        let payload = json!({
            "stepIndex": 5,
            "needsRepair": [ {
                "refId": "op_5.input0", "ladderFailed": "descriptor", "reason": "ambiguous",
                "scoringVersion": 1, "candidates": []
            } ]
        });
        let step = parse_plan_step(&payload, 5).unwrap();
        assert_eq!(step.needs_repair.len(), 1);
        assert_eq!(step.needs_repair[0].step_index, 5);
        assert_eq!(step.needs_repair[0].scoring_version, Some(1));
    }

    /// SCHEMA §7.6/§7.8: the WP-H reader/writer fence is OPTIONAL, and "optional"
    /// means the key is ABSENT — not `null`.
    ///
    /// The worker refuses a PRESENT but malformed `snapshotId` (a `null` included)
    /// with `PROTOCOL_ERROR`, which is fatal: it restarts the worker and replays the
    /// document. So an unfenced request that serialised `"snapshotId": null` would
    /// turn every plain `Tessellate` or export into a worker restart. This pins the
    /// omission for all five builders at once, plus the exact `serde_json` shape a
    /// regression would take (`Value::Null` is a KEY that exists).
    #[test]
    fn an_unfenced_reader_omits_the_snapshot_key_entirely() {
        use crate::export::StepExportAttributes;

        let body = BodyId(Uuid::from_u128(0x10));
        let attrs = StepExportAttributes::default();
        let unfenced = [
            (
                "Tessellate",
                tessellate_args(&TessellateRequest {
                    bodies: BodySelector::Ids(vec![body]),
                    lod: Lod::Coarse,
                    include_edges: true,
                    snapshot_id: None,
                }),
            ),
            (
                "ExportStep",
                export_step_args("/tmp/x.step", &[body], "AP242DIS", &attrs, None),
            ),
            (
                "ExportStl",
                export_stl_args("/tmp/x.stl", &[body], true, "fine", None),
            ),
            (
                "ExportObj",
                export_obj_args("/tmp/x.obj", &[body], "fine", None),
            ),
            (
                "ExportGeometry",
                export_geometry_args("/tmp/x.brep", &[body], "brep", false, None),
            ),
        ];
        for (verb, args) in &unfenced {
            let obj = args.as_object().expect("args is an object");
            assert!(
                !obj.contains_key("snapshotId"),
                "{verb} unfenced must OMIT snapshotId (a present-but-null fence is a \
                 PROTOCOL_ERROR and restarts the worker), got {args}"
            );
        }

        // …and present, as a bare number, the moment a fence is given.
        let fenced = [
            tessellate_args(&TessellateRequest {
                bodies: BodySelector::Ids(vec![body]),
                lod: Lod::Coarse,
                include_edges: true,
                snapshot_id: Some(SnapshotId(5012)),
            }),
            export_step_args(
                "/tmp/x.step",
                &[body],
                "AP242DIS",
                &attrs,
                Some(SnapshotId(5012)),
            ),
            export_stl_args("/tmp/x.stl", &[body], true, "fine", Some(SnapshotId(5012))),
            export_obj_args("/tmp/x.obj", &[body], "fine", Some(SnapshotId(5012))),
            export_geometry_args(
                "/tmp/x.brep",
                &[body],
                "brep",
                false,
                Some(SnapshotId(5012)),
            ),
        ];
        for args in &fenced {
            assert_eq!(
                args.get("snapshotId"),
                Some(&json!(5012)),
                "a fenced request names the snapshot as a bare u64, got {args}"
            );
        }
    }

    /// SCHEMA §7.2: a present `baseCheckpoint` must carry a NON-EMPTY
    /// `checkpointId` — the worker refuses an empty one, and Rust would then
    /// re-plan from 0 for a checkpoint that was perfectly usable.
    ///
    /// The ids are minted `ckpt_<n>` by `InMemoryCheckpointStore::save` and carried
    /// through `CheckpointMeta` → `CheckpointRef`, so this pins the wire end of that
    /// chain: whatever the planner selected reaches the worker as a non-empty string
    /// alongside its `stepIndex`.
    #[test]
    fn base_checkpoint_always_names_a_non_empty_checkpoint_id() {
        use onecad_core::regen::{CheckpointId, CheckpointRef, PlanArtifacts, PolicyVersions};

        let mut req = PlanRequest {
            job_id: JobId(Uuid::from_u128(1)),
            document_revision: DocumentRevision(3),
            worker_epoch: WorkerEpoch(1),
            expected_base_hash: HistoryPrefixHash::new("aa".to_string()),
            prefix_hashes: vec![],
            policy_versions: PolicyVersions::default(),
            target_step: 2,
            ops: vec![],
            base_checkpoint: None,
            base_checkpoint_artifacts: None,
            edited_from: None,
            checkpoint_fallback_replay: false,
            artifacts: PlanArtifacts::default(),
        };
        // No checkpoint ⇒ the key is absent, exactly as before WP-H.
        assert!(execute_plan_args(&req).get("baseCheckpoint").is_none());

        req.base_checkpoint = Some(CheckpointRef {
            step_index: 1,
            checkpoint_id: CheckpointId::new("ckpt_1"),
        });
        let base = execute_plan_args(&req)["baseCheckpoint"].clone();
        assert_eq!(base["stepIndex"], json!(1));
        assert_eq!(base["checkpointId"], json!("ckpt_1"));
        assert!(
            !base["checkpointId"].as_str().unwrap_or("").is_empty(),
            "an empty checkpointId is refused by the worker, got {base}"
        );
    }

    #[test]
    fn plan_prepared_parses_terminal() {
        let job = JobId(Uuid::from_u128(7));
        let op = Uuid::from_u128(0x10);
        let result = json!({
            "planPrepared": true, "preparedSnapshotId": 5013, "lastValidStep": 6,
            "stoppedReason": "completed",
            "perStepResults": [ { "stepIndex": 6, "status": "ok", "bodyIds": [ format!("body_{op}") ] } ],
            "historyPrefixHash": "9c4d"
        });
        let p = parse_plan_prepared(job, &result).unwrap();
        assert_eq!(p.job_id, job);
        assert_eq!(p.prepared_snapshot_id, SnapshotId(5013));
        assert_eq!(p.last_valid_step, Some(6));
        assert_eq!(p.stopped_reason, StoppedReason::Completed);
        assert_eq!(p.per_step[0].body_ids[0], BodyId(op));
        assert_eq!(p.history_prefix_hash.as_str(), "9c4d");
    }

    #[test]
    fn plan_prepared_requires_known_typed_terminal_fields() {
        let job = JobId(Uuid::from_u128(7));
        let valid = json!({
            "preparedSnapshotId": 1,
            "lastValidStep": 0,
            "stoppedReason": "completed",
            "perStepResults": [{"stepIndex": 0, "status": "ok"}],
            "historyPrefixHash": "hash"
        });
        let cases = [
            ("stoppedReason", Value::Null),
            ("stoppedReason", json!("unknown")),
            ("lastValidStep", json!("0")),
            ("perStepResults", Value::Null),
        ];
        for (field, replacement) in cases {
            let mut malformed = valid.clone();
            malformed[field] = replacement;
            assert!(parse_plan_prepared(job, &malformed).is_err(), "{field}");
        }
        let mut missing = valid;
        missing.as_object_mut().unwrap().remove("stoppedReason");
        assert!(parse_plan_prepared(job, &missing).is_err());
    }

    #[test]
    fn plan_prepared_requires_known_typed_per_step_fields() {
        let job = JobId(Uuid::from_u128(7));
        for row in [
            json!({"status": "ok"}),
            json!({"stepIndex": "0", "status": "ok"}),
            json!({"stepIndex": 0}),
            json!({"stepIndex": 0, "status": 7}),
            json!({"stepIndex": 0, "status": "unknown"}),
        ] {
            let result = json!({
                "preparedSnapshotId": 1,
                "lastValidStep": 0,
                "stoppedReason": "completed",
                "perStepResults": [row],
                "historyPrefixHash": "hash"
            });
            assert!(parse_plan_prepared(job, &result).is_err());
        }
    }

    #[test]
    fn failed_terminal_diagnostics_keep_optional_evidence_and_ignore_bad_detail() {
        let job = JobId(Uuid::from_u128(8));
        let result = json!({
            "preparedSnapshotId": 12,
            "lastValidStep": null,
            "stoppedReason": "opFailed",
            "perStepResults": [{
                "stepIndex": 0,
                "status": "opFailed",
                "message": "fillet failed",
                "diagnostics": [{
                    "severity": "error",
                    "code": "FILLET_WALKING_FAILED",
                    "message": "fillet failed",
                    "stage": "build",
                    "evidence": {"metrics": {"requestedRadius": 11.0}}
                }, {
                    "severity": "error",
                    "code": "BAD_OPTIONAL",
                    "message": "still usable",
                    "stage": 7,
                    "evidence": []
                }]
            }],
            "historyPrefixHash": "e3b0"
        });
        let prepared = parse_plan_prepared(job, &result).unwrap();
        let diagnostics = &prepared.per_step[0].diagnostics;
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].stage.as_deref(), Some("build"));
        assert!(diagnostics[0].evidence.is_some());
        assert!(diagnostics[1].stage.is_none());
        assert!(diagnostics[1].evidence.is_none());
    }

    #[test]
    fn diagnostic_bounds_drop_excess_and_malformed_optional_fields() {
        let valid = json!({"severity": "info", "code": "OK", "message": "usable"});
        let many = Value::Array(std::iter::repeat_n(valid.clone(), 65).collect());
        assert_eq!(parse_diagnostics(Some(&many)).len(), 64);

        let bounded = json!([
            {"severity": "error", "code": "x".repeat(129), "message": "ignored"},
            {
                "severity": "warning",
                "code": "KEPT",
                "message": "usable",
                "stage": "x".repeat(65),
                "evidence": {"value": "x".repeat(65_537)}
            }
        ]);
        let parsed = parse_diagnostics(Some(&bounded));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].code, "KEPT");
        assert!(parsed[0].stage.is_none());
        assert!(parsed[0].evidence.is_none());
    }

    #[test]
    fn plan_prepared_base_only_last_valid_null() {
        let job = JobId(Uuid::from_u128(1));
        let result = json!({
            "preparedSnapshotId": 1, "lastValidStep": null, "stoppedReason": "needsRepair",
            "perStepResults": [{"stepIndex": 0, "status": "needsRepair"}],
            "historyPrefixHash": "e3b0"
        });
        let p = parse_plan_prepared(job, &result).unwrap();
        assert_eq!(p.last_valid_step, None);
        assert_eq!(p.stopped_reason, StoppedReason::NeedsRepair);
    }

    // ── Inline tessellate artifacts (SCHEMA §7.2 `artifacts.tessellate`) ─────
    //
    // The contract under test is the degradation rule: these bytes are a cache
    // fill, so EVERY defect must cost at most that one body's fast path — never
    // the plan, never the other bodies.

    const SNAP: u64 = 5013;

    /// A minimal but valid MESH1 blob (64-byte header, `sectionCount = 0`), padded
    /// with `extra` trailing zero bytes so two bodies get distinguishable blobs.
    fn mesh1(extra: usize) -> Vec<u8> {
        let mut b = vec![0u8; 64 + extra];
        b[0x00..0x04].copy_from_slice(&0x4D45_5348u32.to_le_bytes()); // "MESH" (LE)
        b[0x04..0x06].copy_from_slice(&1u16.to_le_bytes()); // version
        b
    }

    /// A §7.6 mesh handle over `blob`, all integrity fields correct.
    fn handle(body: &str, section: &str, blob: &[u8]) -> Value {
        json!({
            "bodyId": body,
            "format": "MESH1",
            "bin": section,
            "lod": "coarse",
            "totalBytes": blob.len(),
            "triangleCount": 0,
            "sha256": crate::imports::sha256_hex(blob),
            "snapshotId": SNAP,
        })
    }

    /// A terminal `PlanPrepared` result carrying `handles`, plus the section table
    /// and tail that back them (blobs laid out back-to-back in handle order).
    fn artifact_fixture(blobs: &[(&str, Vec<u8>)]) -> (Value, Vec<BinSection>, Vec<u8>) {
        let mut sections = Vec::new();
        let mut tail = Vec::new();
        let mut handles = Vec::new();
        for (body, blob) in blobs {
            let name = format!("mesh:{body}");
            sections.push(BinSection {
                name: name.clone(),
                off: tail.len() as u32,
                len: blob.len() as u32,
            });
            handles.push(handle(body, &name, blob));
            tail.extend_from_slice(blob);
        }
        let result = json!({
            "planPrepared": true, "preparedSnapshotId": SNAP, "lastValidStep": 0,
            "stoppedReason": "completed", "perStepResults": [], "historyPrefixHash": "9c4d",
            "artifacts": { "tessellate": { "meshes": handles } },
        });
        (result, sections, tail)
    }

    #[test]
    fn artifact_meshes_parse_both_bodies_including_a_split_child() {
        let op = Uuid::from_u128(0x10);
        let plain = format!("body_{op}");
        let child = format!("body_{op}:0");
        let (result, sections, tail) = artifact_fixture(&[
            (plain.as_str(), mesh1(0)),
            (child.as_str(), mesh1(16)), // distinguishable length
        ]);

        let meshes = parse_plan_artifact_meshes(&result, Some(&sections), &tail);
        assert_eq!(meshes.len(), 2, "both handles ingested");
        assert_eq!(meshes[0].body, BodyId(op));
        assert_eq!(meshes[0].lod, Lod::Coarse);
        assert_eq!(meshes[0].bytes.len(), 64);
        assert_eq!(
            meshes[1].body,
            parse_body_id(&child).unwrap(),
            "split-child `body_<uuid>:<k>` maps to the derived uuid"
        );
        assert_eq!(meshes[1].bytes.len(), 80, "the right slice per section");

        // And the terminal parse carries them onto PlanPrepared.
        let p = parse_plan_prepared_with_artifacts(
            JobId(Uuid::from_u128(7)),
            &result,
            Some(&sections),
            &tail,
        )
        .unwrap();
        assert_eq!(p.artifact_meshes.len(), 2);
        assert_eq!(p.prepared_snapshot_id, SnapshotId(SNAP));
    }

    #[test]
    fn missing_artifacts_key_is_empty_not_an_error() {
        // The RETRANSMIT shape: the worker's idempotent cached re-return deliberately
        // carries NO artifacts (its bytes rode the original resp's tail only).
        let result = json!({
            "planPrepared": true, "preparedSnapshotId": SNAP, "lastValidStep": 0,
            "stoppedReason": "completed", "perStepResults": [], "historyPrefixHash": "9c4d",
        });
        assert!(parse_plan_artifact_meshes(&result, None, &[]).is_empty());
        assert!(parse_plan_artifact_meshes(&result, Some(&[]), &[]).is_empty());
        let p = parse_plan_prepared_with_artifacts(JobId(Uuid::from_u128(7)), &result, None, &[])
            .expect("a retransmit still parses as a normal prepare");
        assert!(p.artifact_meshes.is_empty());
        assert_eq!(p.prepared_snapshot_id, SnapshotId(SNAP));
    }

    #[test]
    fn sha_mismatch_skips_only_that_handle() {
        let a = format!("body_{}", Uuid::from_u128(0x10));
        let b = format!("body_{}", Uuid::from_u128(0x11));
        let (mut result, sections, tail) =
            artifact_fixture(&[(a.as_str(), mesh1(0)), (b.as_str(), mesh1(0))]);
        result["artifacts"]["tessellate"]["meshes"][0]["sha256"] =
            json!("00000000000000000000000000000000000000000000000000000000deadbeef");

        let meshes = parse_plan_artifact_meshes(&result, Some(&sections), &tail);
        assert_eq!(
            meshes.len(),
            1,
            "the corrupt handle is dropped, not the plan"
        );
        assert_eq!(meshes[0].body, BodyId(Uuid::from_u128(0x11)));
    }

    #[test]
    fn total_bytes_mismatch_skips_only_that_handle() {
        let a = format!("body_{}", Uuid::from_u128(0x10));
        let b = format!("body_{}", Uuid::from_u128(0x11));
        let (mut result, sections, tail) =
            artifact_fixture(&[(a.as_str(), mesh1(0)), (b.as_str(), mesh1(0))]);
        result["artifacts"]["tessellate"]["meshes"][0]["totalBytes"] = json!(999);

        let meshes = parse_plan_artifact_meshes(&result, Some(&sections), &tail);
        assert_eq!(meshes.len(), 1);
        assert_eq!(meshes[0].body, BodyId(Uuid::from_u128(0x11)));
    }

    #[test]
    fn out_of_bounds_section_drops_the_artifacts_wholesale() {
        // An OOB section means the offsets cannot be trusted at all, so nothing is
        // ingested — but the PLAN still parses (the pull path serves every body).
        let a = format!("body_{}", Uuid::from_u128(0x10));
        let (result, mut sections, tail) = artifact_fixture(&[(a.as_str(), mesh1(0))]);
        sections[0].len = tail.len() as u32 + 1;

        assert!(parse_plan_artifact_meshes(&result, Some(&sections), &tail).is_empty());
        let p = parse_plan_prepared_with_artifacts(
            JobId(Uuid::from_u128(7)),
            &result,
            Some(&sections),
            &tail,
        )
        .expect("a bad section table never fails the plan");
        assert!(p.artifact_meshes.is_empty());
    }

    #[test]
    fn absent_bin_section_skips_only_that_handle() {
        let a = format!("body_{}", Uuid::from_u128(0x10));
        let b = format!("body_{}", Uuid::from_u128(0x11));
        let (mut result, sections, tail) =
            artifact_fixture(&[(a.as_str(), mesh1(0)), (b.as_str(), mesh1(0))]);
        result["artifacts"]["tessellate"]["meshes"][0]["bin"] = json!("mesh:nope");

        let meshes = parse_plan_artifact_meshes(&result, Some(&sections), &tail);
        assert_eq!(meshes.len(), 1);
        assert_eq!(meshes[0].body, BodyId(Uuid::from_u128(0x11)));
    }

    #[test]
    fn bad_mesh1_magic_skips_only_that_handle() {
        let a = format!("body_{}", Uuid::from_u128(0x10));
        let b = format!("body_{}", Uuid::from_u128(0x11));
        let mut bad = mesh1(0);
        bad[0] = 0xFF; // not "MESH"
        let (result, sections, tail) =
            artifact_fixture(&[(a.as_str(), bad), (b.as_str(), mesh1(0))]);

        let meshes = parse_plan_artifact_meshes(&result, Some(&sections), &tail);
        assert_eq!(meshes.len(), 1, "a non-MESH1 blob never reaches the cache");
        assert_eq!(meshes[0].body, BodyId(Uuid::from_u128(0x11)));
    }

    #[test]
    fn wrong_snapshot_id_skips_that_handle() {
        // Geometry stamped with a DIFFERENT prepare would be cached under this
        // publish's generation — the one defect that would be a correctness bug.
        let a = format!("body_{}", Uuid::from_u128(0x10));
        let (mut result, sections, tail) = artifact_fixture(&[(a.as_str(), mesh1(0))]);
        result["artifacts"]["tessellate"]["meshes"][0]["snapshotId"] = json!(SNAP + 1);
        assert!(parse_plan_artifact_meshes(&result, Some(&sections), &tail).is_empty());
    }

    #[test]
    fn unparseable_body_id_skips_that_handle() {
        let a = format!("body_{}", Uuid::from_u128(0x10));
        let (mut result, sections, tail) = artifact_fixture(&[(a.as_str(), mesh1(0))]);
        result["artifacts"]["tessellate"]["meshes"][0]["bodyId"] = json!("not-a-body");
        assert!(parse_plan_artifact_meshes(&result, Some(&sections), &tail).is_empty());
    }

    #[test]
    fn ingest_cap_truncates_and_keeps_the_prefix() {
        // The production cap is 256 MiB; the rule is exercised at a scale a test can
        // allocate. Once the running total would pass it, ingestion stops and the
        // remaining bodies fall back to the pull.
        let a = format!("body_{}", Uuid::from_u128(0x10));
        let b = format!("body_{}", Uuid::from_u128(0x11));
        let c = format!("body_{}", Uuid::from_u128(0x12));
        let (result, sections, tail) = artifact_fixture(&[
            (a.as_str(), mesh1(0)),  // 64
            (b.as_str(), mesh1(0)),  // 64 ⇒ 128 total
            (c.as_str(), mesh1(16)), // 80 ⇒ would be 208 > 200
        ]);

        let meshes = parse_artifact_meshes_capped(&result, Some(&sections), &tail, 200);
        assert_eq!(meshes.len(), 2, "stopped at the cap");
        assert_eq!(meshes[1].body, BodyId(Uuid::from_u128(0x11)));
        // Uncapped, all three ride through.
        assert_eq!(
            parse_plan_artifact_meshes(&result, Some(&sections), &tail).len(),
            3
        );
    }

    #[test]
    fn error_mapping_keeps_needs_repair_out() {
        let e = map_error(&ErrorObject {
            code: ErrorCode::ProtocolError,
            message: "boom".into(),
            detail: None,
            retriable: false,
        });
        assert!(matches!(e, EngineError::Protocol { .. }));
        let e = map_error(&ErrorObject {
            code: ErrorCode::OpFailed,
            message: "x".into(),
            detail: None,
            retriable: false,
        });
        assert!(matches!(
            e,
            EngineError::OpFailed {
                recoverable: true,
                ..
            }
        ));

        let e = map_error(&ErrorObject {
            code: ErrorCode::OpFailed,
            message: "top-level remains usable".into(),
            detail: Some(json!({"diagnostics": "malformed"})),
            retriable: false,
        });
        assert!(matches!(
            e,
            EngineError::OpFailed {
                diagnostics,
                ..
            } if diagnostics.is_empty()
        ));

        let e = map_error(&ErrorObject {
            code: ErrorCode::GeometryInvalid,
            message: "top-level remains usable".into(),
            detail: Some(json!({
                "diagnostics": [
                    {"severity": "future", "code": "BAD", "message": "ignored"},
                    {"severity": "error", "code": "GOOD", "message": "kept"}
                ]
            })),
            retriable: false,
        });
        assert!(matches!(
            e,
            EngineError::OpFailed {
                diagnostics,
                ..
            } if diagnostics.len() == 1 && diagnostics[0].code == "GOOD"
        ));
    }
}

#[cfg(test)]
mod solver_wire_tests {
    use super::*;
    use onecad_core::document::variables::Scalar;
    use onecad_core::ids::{ConstraintId, SketchId};
    use onecad_core::math::Vec2;
    use onecad_core::regen::Pick;
    use onecad_core::sketch::{Constraint, Sketch, SketchEntity, WorldPlane};

    fn eid(n: u128) -> EntityId {
        EntityId(Uuid::from_u128(n))
    }
    fn cid(n: u128) -> ConstraintId {
        ConstraintId(Uuid::from_u128(n))
    }

    fn valid_region_response() -> (Value, Vec<BinSection>, Vec<u8>) {
        let mut tail = Vec::new();
        for xyz in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for value in xyz {
                tail.extend_from_slice(&value.to_le_bytes());
            }
        }
        for index in [0_u32, 1, 2] {
            tail.extend_from_slice(&index.to_le_bytes());
        }
        let sections = vec![BinSection {
            name: "region:r0".into(),
            off: 0,
            len: tail.len() as u32,
        }];
        let result = json!({
            "sketchId": "sk_1",
            "sketchRevision": 1,
            "regionIdentityVersion": 2,
            "regions": [{
                "regionId": "r0",
                "outerLoop": ["outer"],
                "holes": [],
                "previewTriangles": {
                    "format": "f32xyz+u32idx",
                    "bin": "region:r0",
                    "vertexCount": 3,
                    "triangleCount": 1,
                    "holesSubtracted": 0
                }
            }]
        });
        (result, sections, tail)
    }

    fn assert_region_parse_error(result: &Value, sections: &[BinSection], tail: &[u8]) {
        assert!(
            parse_sketch_regions("sk_1", result, sections, tail).is_err(),
            "malformed SketchRegions response must fail closed"
        );
    }

    /// A point-referenced line + a circle (center inlined) + two constraints,
    /// translated to the worker `WireSketch` shapes (SCHEMA §7.3/§7.4).
    #[test]
    fn sketch_wire_maps_topology_to_worker_shapes() {
        let sid = SketchId(Uuid::from_u128(1));
        let (p0, p1, c) = (eid(0x10), eid(0x11), eid(0x12));
        let (line, circle) = (eid(0x20), eid(0x21));
        let mut sk = Sketch::on_world_plane(sid, "S", WorldPlane::XY);
        sk.add_entity(SketchEntity::point(
            p0,
            Vec2::new_unchecked(0.0, 0.0),
            false,
            false,
        ))
        .unwrap();
        sk.add_entity(SketchEntity::point(
            p1,
            Vec2::new_unchecked(40.0, 0.0),
            false,
            false,
        ))
        .unwrap();
        sk.add_entity(SketchEntity::point(
            c,
            Vec2::new_unchecked(10.0, 10.0),
            false,
            false,
        ))
        .unwrap();
        sk.add_entity(SketchEntity::line(line, p0, p1, false))
            .unwrap();
        sk.add_entity(SketchEntity::circle(circle, c, 3.0, false).unwrap())
            .unwrap();
        sk.add_constraint(Constraint::Horizontal { id: cid(1), line })
            .unwrap();
        sk.add_constraint(Constraint::Distance {
            id: cid(2),
            entity1: p0,
            entity1_position: CurvePosition::Arbitrary,
            entity2: p1,
            entity2_position: CurvePosition::Arbitrary,
            value: Scalar::new(40.0),
        })
        .unwrap();

        let (plane, entities, constraints) = sketch_wire(&sk);
        // Named plane keeps the non-standard XY basis.
        assert_eq!(plane["kind"], "XY");
        assert_eq!(plane["xAxis"], json!([0.0, 1.0, 0.0]));

        let ents = entities.as_array().unwrap();
        // Line references its endpoints by id (p0Ref/p1Ref) — the point-ref form.
        let l = ents
            .iter()
            .find(|e| e["id"] == json!(line.to_string()))
            .unwrap();
        assert_eq!(l["type"], "Line");
        assert_eq!(l["p0Ref"], json!(p0.to_string()));
        assert_eq!(l["p1Ref"], json!(p1.to_string()));
        // Circle inlines its center coordinate.
        let ci = ents
            .iter()
            .find(|e| e["id"] == json!(circle.to_string()))
            .unwrap();
        assert_eq!(ci["type"], "Circle");
        assert_eq!(ci["center"], json!([10.0, 10.0]));
        assert_eq!(ci["radius"], json!(3.0));
        // Both the solver and re-entry use the authored center Point identity.
        assert_eq!(ci["centerRef"], json!(c.to_string()));

        let cons = constraints.as_array().unwrap();
        let h = cons
            .iter()
            .find(|c| c["type"] == json!("Horizontal"))
            .unwrap();
        assert_eq!(h["entities"], json!([line.to_string()]));
        let d = cons
            .iter()
            .find(|c| c["type"] == json!("Distance"))
            .unwrap();
        assert_eq!(d["entities"], json!([p0.to_string(), p1.to_string()]));
        assert_eq!(d["value"], json!(40.0));
    }

    /// An ellipse renders exactly like a circle plus the three shape scalars —
    /// inlined `center`, shared Point `centerRef`, `majorR`/`minorR`/`rotation`
    /// verbatim from the core fields (SCHEMA §7.3). Before W3 this entity was
    /// dropped on the floor, so an ellipse never reached the worker at all.
    #[test]
    fn sketch_wire_renders_ellipse_with_inline_center_and_scalars() {
        let sid = SketchId(Uuid::from_u128(2));
        let (c, ellipse) = (eid(0x30), eid(0x31));
        let mut sk = Sketch::on_world_plane(sid, "S", WorldPlane::XY);
        sk.add_entity(SketchEntity::point(
            c,
            Vec2::new_unchecked(-2.5, 4.0),
            false,
            false,
        ))
        .unwrap();
        sk.add_entity(SketchEntity::ellipse(ellipse, c, 6.0, 3.0, 0.25, false).unwrap())
            .unwrap();

        let (_, entities, _) = sketch_wire(&sk);
        let ents = entities.as_array().unwrap();
        assert_eq!(
            ents.len(),
            2,
            "the center Point and the Ellipse both render"
        );
        let e = ents
            .iter()
            .find(|e| e["id"] == json!(ellipse.to_string()))
            .expect("the ellipse is no longer skipped");
        assert_eq!(e["type"], "Ellipse");
        assert_eq!(e["center"], json!([-2.5, 4.0]));
        assert_eq!(e["centerRef"], json!(c.to_string()));
        assert_eq!(e["majorR"], json!(6.0));
        assert_eq!(e["minorR"], json!(3.0));
        // Radians on the wire, not degrees.
        assert_eq!(e["rotation"], json!(0.25));
        assert_eq!(e["construction"], json!(false));
    }

    /// `referenceLocked` is emitted ONLY when true (SCHEMA §7.3), on all five
    /// kinds. The omission is the load-bearing half: every sketch authored
    /// before the flag existed must still marshal byte-identically, and with
    /// zero producers that is every sketch in existence.
    #[test]
    fn sketch_wire_emits_reference_locked_only_when_set() {
        let sid = SketchId(Uuid::from_u128(9));
        let mut sk = Sketch::on_world_plane(sid, "S", WorldPlane::XY);
        let (p0, p1, c) = (eid(0x50), eid(0x51), eid(0x52));
        for (id, locked) in [(p0, false), (p1, false), (c, true)] {
            sk.add_entity(SketchEntity::point(
                id,
                Vec2::new_unchecked(0.0, 0.0),
                false,
                locked,
            ))
            .unwrap();
        }
        let (line, arc, circle, ellipse) = (eid(0x53), eid(0x54), eid(0x55), eid(0x56));
        sk.add_entity(SketchEntity::line(line, p0, p1, false))
            .unwrap();
        sk.add_entity(
            SketchEntity::arc(arc, c, 5.0, 0.0, 1.0, false)
                .unwrap()
                .with_reference_locked(true),
        )
        .unwrap();
        sk.add_entity(
            SketchEntity::circle(circle, c, 5.0, false)
                .unwrap()
                .with_reference_locked(true),
        )
        .unwrap();
        sk.add_entity(
            SketchEntity::ellipse(ellipse, c, 6.0, 3.0, 0.0, false)
                .unwrap()
                .with_reference_locked(true),
        )
        .unwrap();

        let (_, entities, _) = sketch_wire(&sk);
        let ents = entities.as_array().unwrap();
        let at = |id: EntityId| {
            ents.iter()
                .find(|e| e["id"] == json!(id.to_string()))
                .unwrap()
                .clone()
        };
        for id in [c, arc, circle, ellipse] {
            assert_eq!(at(id)["referenceLocked"], json!(true), "{id} is locked");
        }
        for id in [p0, p1, line] {
            assert!(
                at(id).get("referenceLocked").is_none(),
                "{id} is free, so the key must be ABSENT (not `false`)"
            );
        }
    }

    /// The construction flag rides through to the wire, where the worker's
    /// synthesized center Point inherits it. (The "center missing" arm of
    /// `wire_entity` is unreachable through the public API — core rejects a
    /// dangling center with `DanglingEntityRef` at `add_entity` — so the `?` on
    /// `point_pos` is a defensive belt, matching circle/arc.)
    #[test]
    fn sketch_wire_ellipse_carries_construction_flag() {
        let sid = SketchId(Uuid::from_u128(3));
        let (c, ellipse) = (eid(0x40), eid(0x41));
        let mut sk = Sketch::on_world_plane(sid, "S", WorldPlane::XY);
        sk.add_entity(SketchEntity::point(
            c,
            Vec2::new_unchecked(0.0, 0.0),
            true,
            false,
        ))
        .unwrap();
        sk.add_entity(SketchEntity::ellipse(ellipse, c, 5.0, 5.0, 0.0, true).unwrap())
            .unwrap();
        let (_, entities, _) = sketch_wire(&sk);
        let ents = entities.as_array().unwrap();
        let e = ents
            .iter()
            .find(|e| e["id"] == json!(ellipse.to_string()))
            .unwrap();
        assert_eq!(e["construction"], json!(true));
        // A circular ellipse (major == minor) still renders both scalars — the
        // worker's `addEllipse` normalization is a no-op here.
        assert_eq!(e["majorR"], json!(5.0));
        assert_eq!(e["minorR"], json!(5.0));
    }

    /// W0b: an arc-endpoint Coincident carries `positions`; a plain
    /// point-to-point one must stay byte-identical to the pre-W0b wire (the
    /// worker parses `positions` per slot, so a spurious array would change how
    /// every existing Coincident resolves).
    #[test]
    fn coincident_emits_positions_only_for_arc_endpoints() {
        let (p, arc) = (eid(0x50), eid(0x51));

        let plain = wire_constraint(&Constraint::Coincident {
            id: ConstraintId(Uuid::from_u128(1)),
            point1: p,
            point2: arc,
            point1_position: CurvePosition::Arbitrary,
            point2_position: CurvePosition::Arbitrary,
        });
        assert_eq!(
            plain,
            json!({
                "id": ConstraintId(Uuid::from_u128(1)).to_string(),
                "type": "Coincident",
                "entities": [p.to_string(), arc.to_string()],
            }),
            "a point-to-point Coincident renders exactly as it always has"
        );

        let welded = wire_constraint(&Constraint::Coincident {
            id: ConstraintId(Uuid::from_u128(2)),
            point1: p,
            point2: arc,
            point1_position: CurvePosition::Arbitrary,
            point2_position: CurvePosition::End,
        });
        // The Arbitrary slot is the EMPTY role, not "Arbitrary" — see
        // `curve_position_role`.
        assert_eq!(welded["positions"], json!(["", "End"]));
        assert_eq!(welded["entities"], json!([p.to_string(), arc.to_string()]));

        let both = wire_constraint(&Constraint::Coincident {
            id: ConstraintId(Uuid::from_u128(3)),
            point1: arc,
            point2: arc,
            point1_position: CurvePosition::Start,
            point2_position: CurvePosition::End,
        });
        assert_eq!(both["positions"], json!(["Start", "End"]));
    }

    /// The core serde form is likewise unchanged for the default positions —
    /// this is what keeps the frozen sketch fixtures byte-identical.
    #[test]
    fn coincident_serde_skips_default_positions() {
        let plain = Constraint::Coincident {
            id: ConstraintId(Uuid::from_u128(1)),
            point1: eid(0x50),
            point2: eid(0x51),
            point1_position: CurvePosition::Arbitrary,
            point2_position: CurvePosition::Arbitrary,
        };
        let v = serde_json::to_value(&plain).unwrap();
        assert!(v.get("point1Position").is_none());
        assert!(v.get("point2Position").is_none());
        // …and a document written before the fields existed still loads.
        let legacy = json!({
            "kind": "coincident",
            "id": ConstraintId(Uuid::from_u128(1)).to_string(),
            "point1": eid(0x50).to_string(),
            "point2": eid(0x51).to_string(),
        });
        assert_eq!(serde_json::from_value::<Constraint>(legacy).unwrap(), plain);

        let welded = Constraint::Coincident {
            id: ConstraintId(Uuid::from_u128(2)),
            point1: eid(0x50),
            point2: eid(0x51),
            point1_position: CurvePosition::Arbitrary,
            point2_position: CurvePosition::Start,
        };
        let v = serde_json::to_value(&welded).unwrap();
        assert!(
            v.get("point1Position").is_none(),
            "default slot stays absent"
        );
        assert_eq!(
            v["point2Position"],
            json!("start"),
            "camelCase field, camelCase value"
        );
    }

    /// The pre-SP-2 `BeginGesture.args`, spelled out literally. If the Point branch
    /// ever drifts from this, every legacy client + the frozen `sketch_gesture`
    /// fixture drift with it.
    fn legacy_begin_gesture_json(drag_point: EntityId) -> Value {
        json!({
            "sketchId": "sk_1",
            "sketchRevision": 4,
            "gestureId": 51,
            "solverPolicyHash": "",
            "drag": { "pointId": drag_point.to_string() },
            "pointId": drag_point.to_string(),
        })
    }

    #[test]
    fn begin_gesture_point_kind_is_byte_identical_to_the_legacy_form() {
        let p = eid(0x10);
        let args = begin_gesture_args("sk_1", 4, 51, p, &GestureTarget::point(p), "");
        let legacy = legacy_begin_gesture_json(p);
        assert_eq!(args, legacy, "the point branch emits the legacy JSON");
        assert_eq!(
            serde_json::to_string(&args).unwrap(),
            serde_json::to_string(&legacy).unwrap(),
            "byte-identical serialization (no kind key, both legacy pointId slots)"
        );
        assert!(args["drag"].get("kind").is_none(), "no kind key on a point");
        assert!(args["drag"].get("entity").is_none());

        // `pointId` WINS on the point path (§7.4): a target naming a DIFFERENT
        // entity does not change the emitted request.
        let other = GestureTarget {
            entity: eid(0x99),
            role: Some("start"),
            grab: None,
            ..GestureTarget::point(p)
        };
        assert_eq!(
            begin_gesture_args("sk_1", 4, 51, p, &other, ""),
            legacy,
            "a point-kind target without grab preserves legacy bytes — pointId wins"
        );
    }

    #[test]
    fn point_grab_is_additive_and_preserves_the_legacy_handle() {
        let point = EntityId(Uuid::from_u128(0x10));
        let target = GestureTarget {
            grab: Some([1.0, 2.0]),
            ..GestureTarget::point(point)
        };
        let args = begin_gesture_args("sk_1", 4, 51, point, &target, "");
        assert_eq!(args["drag"]["grab"], json!([1.0, 2.0]));
        assert_eq!(args["drag"]["pointId"], point.to_string());
        assert!(!args["drag"].as_object().unwrap().contains_key("kind"));
    }

    #[test]
    fn begin_gesture_non_point_kinds_drop_the_legacy_keys() {
        let p = eid(0x10);
        let arc = eid(0x41);
        // arcEnd: kind + entity + role, no grab (§7.4 ignores it for this kind).
        let args = begin_gesture_args(
            "sk_1",
            4,
            51,
            p,
            &GestureTarget {
                kind: DragKind::ArcEnd,
                entity: arc,
                role: Some("end"),
                grab: None,
            },
            "",
        );
        assert_eq!(
            args["drag"],
            json!({ "kind": "arcEnd", "entity": arc.to_string(), "role": "end" })
        );
        assert!(
            args.get("pointId").is_none() && args["drag"].get("pointId").is_none(),
            "a non-point kind drops BOTH legacy pointId slots"
        );
        assert_eq!(args["sketchRevision"], json!(4));
        assert_eq!(args["gestureId"], json!(51));

        // radius: grab rides, role is absent.
        let args = begin_gesture_args(
            "sk_1",
            4,
            51,
            p,
            &GestureTarget {
                kind: DragKind::Radius,
                entity: arc,
                role: None,
                grab: Some([31.2, 4.0]),
            },
            "",
        );
        assert_eq!(
            args["drag"],
            json!({ "kind": "radius", "entity": arc.to_string(), "grab": [31.2, 4.0] })
        );

        // entityBody: grab RECOMMENDED, still optional.
        let args = begin_gesture_args(
            "sk_1",
            4,
            51,
            p,
            &GestureTarget {
                kind: DragKind::EntityBody,
                entity: arc,
                role: None,
                grab: None,
            },
            "",
        );
        assert_eq!(
            args["drag"],
            json!({ "kind": "entityBody", "entity": arc.to_string() })
        );
    }

    #[test]
    fn drag_kind_tokens_round_trip_and_reject_the_unknown() {
        for kind in [
            DragKind::Point,
            DragKind::ArcEnd,
            DragKind::Radius,
            DragKind::EntityBody,
        ] {
            assert_eq!(DragKind::parse(kind.wire()), Some(kind));
        }
        assert_eq!(DragKind::Point.wire(), "point");
        assert_eq!(DragKind::ArcEnd.wire(), "arcEnd");
        assert_eq!(DragKind::Radius.wire(), "radius");
        assert_eq!(DragKind::EntityBody.wire(), "entityBody");
        // STRICT: unknown + wrong case are rejected, never degraded to `point`.
        for bad in ["", "Point", "ARCEND", "arcend", "entitybody", "scale"] {
            assert_eq!(DragKind::parse(bad), None, "{bad:?} must not parse");
        }
    }

    #[test]
    fn parse_curves_reads_changed_members_and_tolerates_absence() {
        let result = json!({
            "gestureId": 51, "seq": 3, "status": "success", "dof": 1,
            "curves": {
                "e7": { "radius": 12.5 },
                "e9": { "startAngle": 0.35, "endAngle": 1.9634 },
                "e11": { "radius": 4.0, "startAngle": -0.5, "endAngle": 2.0 },
                "e13": {},
                "e15": 7,
            }
        });
        let d = parse_solve_drag(&result);
        assert_eq!(
            d.curves["e7"],
            CurveParamsDto {
                radius: Some(12.5),
                ..Default::default()
            },
            "an absent member stays None (UNCHANGED, not zero)"
        );
        assert_eq!(
            d.curves["e9"],
            CurveParamsDto {
                radius: None,
                start_angle: Some(0.35),
                end_angle: Some(1.9634),
            }
        );
        assert_eq!(
            d.curves["e11"],
            CurveParamsDto {
                radius: Some(4.0),
                start_angle: Some(-0.5),
                end_angle: Some(2.0),
            }
        );
        assert_eq!(d.curves["e13"], CurveParamsDto::default());
        assert!(
            !d.curves.contains_key("e15"),
            "a non-object entry is skipped"
        );

        // Absent `curves` ⇒ empty, on BOTH parsers (pre-SP-2 worker).
        let legacy = json!({ "gestureId": 51, "seq": 3, "status": "success", "dof": 1 });
        assert!(parse_solve_drag(&legacy).curves.is_empty());
        let end = json!({ "gestureId": 51, "status": "success", "dof": 0, "sketchRevision": 5 });
        assert!(parse_sketch_upsert("sk_1", &end).solved_curves.is_empty());
        // EndGesture carries it through the SketchUpsert parser.
        let end = json!({ "gestureId": 51, "status": "success", "dof": 0, "sketchRevision": 5,
            "positions": {}, "curves": { "e7": { "radius": 8.25 } } });
        assert_eq!(
            parse_sketch_upsert("sk_1", &end).solved_curves["e7"].radius,
            Some(8.25)
        );
    }

    #[test]
    fn solve_drag_parses_superseded_and_positions() {
        let ok = json!({
            "gestureId": 51, "seq": 129, "status": "success", "dof": 1,
            "conflicting": [], "positions": { "e3.start": [42.0, 19.5] }, "solveMicros": 1840
        });
        let d = parse_solve_drag(&ok);
        assert_eq!(d.seq, 129);
        assert!(!d.superseded);
        assert_eq!(d.positions["e3.start"], [42.0, 19.5]);
        assert_eq!(d.dof, 1);

        let stale =
            json!({ "gestureId": 51, "seq": 3, "status": "superseded", "dof": 1, "positions": {} });
        let d = parse_solve_drag(&stale);
        assert!(
            d.superseded,
            "a stale seq resolves superseded (latest-wins)"
        );
        assert!(d.positions.is_empty());
    }

    #[test]
    fn sketch_upsert_parses_state_and_end_gesture_derives_status() {
        // SketchUpsert carries `state`.
        let up = json!({ "sketchId": "sk_1", "sketchRevision": 4, "dof": 2, "state": "UnderConstrained" });
        let d = parse_sketch_upsert("sk_1", &up);
        assert_eq!(d.sketch_revision, 4);
        assert_eq!(d.dof, 2);
        assert_eq!(d.status, SketchSolveStatus::UnderConstrained);
        // EndGesture carries `status` (drag status) + dof; the DTO derives the solve
        // status from dof (0 ⇒ FullyConstrained).
        let end = json!({ "gestureId": 51, "status": "success", "dof": 0,
            "positions": { "00000000-0000-0000-0000-000000000010": [1.0, 2.0] }, "sketchRevision": 5 });
        let d = parse_sketch_upsert("sk_1", &end);
        assert_eq!(d.status, SketchSolveStatus::FullyConstrained);
        assert_eq!(d.sketch_revision, 5);
        assert_eq!(d.solved_positions.len(), 1);
    }

    #[test]
    fn sketch_upsert_parses_conflicting_present_and_absent() {
        // Conflicting upsert: the constraint ids ride the `conflicting` field.
        let up = json!({ "sketchId": "sk_1", "sketchRevision": 3, "dof": 0,
            "state": "Conflicting", "conflicting": ["c-a", "c-b"] });
        let d = parse_sketch_upsert("sk_1", &up);
        assert_eq!(d.status, SketchSolveStatus::Conflicting);
        assert_eq!(d.conflicting, vec!["c-a".to_string(), "c-b".to_string()]);
        // Absent field (legacy worker / clean sketch) ⇒ empty, no panic.
        let clean = json!({ "sketchId": "sk_1", "sketchRevision": 4, "dof": 2, "state": "UnderConstrained" });
        assert!(parse_sketch_upsert("sk_1", &clean).conflicting.is_empty());
        // EndGesture carries it too (same parser).
        let end = json!({ "gestureId": 51, "status": "conflicting", "dof": 0,
            "conflicting": ["c-x"], "positions": {}, "sketchRevision": 6 });
        assert_eq!(
            parse_sketch_upsert("sk_1", &end).conflicting,
            vec!["c-x".to_string()]
        );
    }

    #[test]
    fn entity_states_parse_on_upsert_begin_and_end_but_never_on_solve_drag() {
        use crate::dto::EntityConstrainedState as S;

        // SketchUpsert — the §7.4 round-1 shape: a pinned line and a free circle in
        // ONE UnderConstrained sketch. The point of the field is that these differ.
        let up = json!({ "sketchId": "es", "sketchRevision": 1, "dof": 3,
            "state": "UnderConstrained", "conflicting": [],
            "entityStates": { "p1": "fullyConstrained", "p2": "fullyConstrained",
                              "L": "fullyConstrained", "C": "underConstrained" } });
        let d = parse_sketch_upsert("es", &up);
        assert_eq!(d.entity_states.len(), 4);
        assert_eq!(d.entity_states["L"], S::FullyConstrained);
        assert_eq!(d.entity_states["C"], S::UnderConstrained);

        // `conflicting` outranks both and rides the same map.
        let cf = json!({ "sketchId": "cf", "sketchRevision": 1, "dof": 0,
            "state": "Conflicting", "conflicting": ["hd"],
            "entityStates": { "p1": "conflicting", "C": "underConstrained" } });
        assert_eq!(
            parse_sketch_upsert("cf", &cf).entity_states["p1"],
            S::Conflicting
        );

        // ABSENT ⇒ empty: the worker had nothing to say (pre-field worker, or an
        // ellipse-bearing sketch that omits the WHOLE map).
        let quiet =
            json!({ "sketchId": "el", "sketchRevision": 1, "dof": 5, "state": "UnderConstrained" });
        assert!(parse_sketch_upsert("el", &quiet).entity_states.is_empty());

        // An UNRECOGNIZED token drops that ENTRY only — never an error, and never a
        // default (§7.4: a reader treats it as unknown). The siblings survive.
        let odd = json!({ "sketchId": "es", "sketchRevision": 2, "dof": 1,
            "state": "UnderConstrained",
            "entityStates": { "p1": "fullyConstrained", "p2": "partiallyConstrained",
                              "L": "FullyConstrained", "C": 7 } });
        let d = parse_sketch_upsert("es", &odd);
        assert_eq!(
            d.entity_states.keys().collect::<Vec<_>>(),
            vec!["p1"],
            "only the recognized entry survives, got {:?}",
            d.entity_states
        );

        // EndGesture echoes the BeginGesture map through the SAME parser.
        let end = json!({ "gestureId": 71, "status": "success", "dof": 3, "sketchRevision": 2,
            "entityStates": { "L": "fullyConstrained", "C": "underConstrained" } });
        assert_eq!(
            parse_sketch_upsert("gs", &end).entity_states["C"],
            S::UnderConstrained
        );

        // BeginGesture carries it on its own DTO.
        let begin = json!({ "gestureId": 71, "ready": true,
            "entityStates": { "L": "fullyConstrained" } });
        let b = parse_begin_gesture(71, &begin);
        assert!(b.ready && b.gesture_id == 71);
        assert_eq!(b.entity_states["L"], S::FullyConstrained);
        // ... and tolerates its absence (a pre-field worker still opens gestures).
        let bare = json!({ "gestureId": 71, "ready": true });
        assert!(parse_begin_gesture(71, &bare).entity_states.is_empty());

        // SolveDrag MUST NOT carry it (§7.4 normative). The DTO has no field, so a
        // worker that emitted one anyway is ignored rather than mis-parsed.
        let drag = json!({ "gestureId": 71, "seq": 1, "status": "success", "dof": 3,
            "conflicting": [], "positions": {},
            "entityStates": { "L": "fullyConstrained" } });
        let parsed = serde_json::to_value(parse_solve_drag(&drag)).unwrap();
        assert!(
            parsed.get("entityStates").is_none(),
            "the drag DTO carries no entityStates, got {parsed}"
        );
    }

    #[test]
    fn sketch_regions_preserve_holes_subtracted_evidence() {
        let mut tail = Vec::new();
        for xyz in [[0.0_f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for value in xyz {
                tail.extend_from_slice(&value.to_le_bytes());
            }
        }
        for index in [0_u32, 1, 2] {
            tail.extend_from_slice(&index.to_le_bytes());
        }
        let sections = vec![BinSection {
            name: "region:r0".into(),
            off: 0,
            len: tail.len() as u32,
        }];
        let result = json!({
            "sketchId": "sk_1",
            "sketchRevision": 1,
            "regionIdentityVersion": 2,
            "regions": [{
                "regionId": "r0",
                "outerLoop": ["outer"],
                "holes": [["inner"]],
                "previewTriangles": {
                    "format": "f32xyz+u32idx",
                    "bin": "region:r0",
                    "vertexCount": 3,
                    "triangleCount": 1,
                    "holesSubtracted": 1
                }
            }]
        });

        let regions = parse_sketch_regions("sk_1", &result, &sections, &tail).unwrap();
        assert_eq!(regions.region_identity_version, 2);
        let triangles = regions.regions[0].preview_triangles.as_ref().unwrap();
        assert_eq!(triangles.holes_subtracted, 1);
        assert_eq!(triangles.indices, vec![0, 1, 2]);

        let mut v3_result = result;
        v3_result["regionIdentityVersion"] = json!(3);
        let v3 = parse_sketch_regions("sk_1", &v3_result, &sections, &tail).unwrap();
        assert_eq!(v3.region_identity_version, 3);
    }

    #[test]
    fn sketch_regions_require_response_and_region_structure() {
        let (result, sections, tail) = valid_region_response();
        for field in [
            "sketchId",
            "sketchRevision",
            "regionIdentityVersion",
            "regions",
        ] {
            let mut malformed = result.clone();
            malformed.as_object_mut().unwrap().remove(field);
            assert_region_parse_error(&malformed, &sections, &tail);
        }
        let mut wrong_sketch = result.clone();
        wrong_sketch["sketchId"] = json!("sk_other");
        assert_region_parse_error(&wrong_sketch, &sections, &tail);
        let mut legacy_version = result.clone();
        legacy_version["regionIdentityVersion"] = json!(1);
        assert_region_parse_error(&legacy_version, &sections, &tail);

        for field in ["regionId", "outerLoop", "holes", "previewTriangles"] {
            let mut malformed = result.clone();
            malformed["regions"][0]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert_region_parse_error(&malformed, &sections, &tail);
        }
        let empty = json!({
            "sketchId": "sk_1",
            "sketchRevision": 1,
            "regionIdentityVersion": 2,
            "regions": []
        });
        assert!(parse_sketch_regions("sk_1", &empty, &[], &[])
            .unwrap()
            .regions
            .is_empty());
    }

    #[test]
    fn sketch_regions_reject_invalid_loops_holes_and_duplicates() {
        let (result, sections, tail) = valid_region_response();
        for invalid_outer in [json!([]), json!([""])] {
            let mut malformed = result.clone();
            malformed["regions"][0]["outerLoop"] = invalid_outer;
            assert_region_parse_error(&malformed, &sections, &tail);
        }
        for invalid_holes in [json!([[]]), json!(["not-an-array"]), json!([[""]])] {
            let mut malformed = result.clone();
            malformed["regions"][0]["holes"] = invalid_holes;
            assert_region_parse_error(&malformed, &sections, &tail);
        }
        let mut duplicate_region = result.clone();
        let copy = duplicate_region["regions"][0].clone();
        duplicate_region["regions"]
            .as_array_mut()
            .unwrap()
            .push(copy);
        assert_region_parse_error(&duplicate_region, &sections, &tail);

        let mut reused_bin = result.clone();
        let mut second = reused_bin["regions"][0].clone();
        second["regionId"] = json!("r1");
        reused_bin["regions"].as_array_mut().unwrap().push(second);
        assert_region_parse_error(&reused_bin, &sections, &tail);
    }

    #[test]
    fn sketch_regions_reject_invalid_triangle_metadata() {
        let (result, sections, tail) = valid_region_response();
        for (field, value) in [
            ("format", json!("other")),
            ("vertexCount", json!(0)),
            ("triangleCount", json!(0)),
            ("holesSubtracted", json!(1)),
        ] {
            let mut malformed = result.clone();
            malformed["regions"][0]["previewTriangles"][field] = value;
            assert_region_parse_error(&malformed, &sections, &tail);
        }
        for field in ["bin", "vertexCount", "triangleCount", "holesSubtracted"] {
            let mut malformed = result.clone();
            malformed["regions"][0]["previewTriangles"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert_region_parse_error(&malformed, &sections, &tail);
        }
        let mut wrong_count = result.clone();
        wrong_count["regions"][0]["previewTriangles"]["triangleCount"] = json!(2);
        assert_region_parse_error(&wrong_count, &sections, &tail);
    }

    #[test]
    fn sketch_regions_reject_invalid_binary_geometry() {
        let (result, sections, tail) = valid_region_response();
        let mut bad_index = tail.clone();
        bad_index[36..40].copy_from_slice(&3_u32.to_le_bytes());
        assert_region_parse_error(&result, &sections, &bad_index);
        let mut nonfinite = tail.clone();
        nonfinite[0..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_region_parse_error(&result, &sections, &nonfinite);
        let mut off_plane = tail.clone();
        off_plane[8..12].copy_from_slice(&1_f32.to_le_bytes());
        assert_region_parse_error(&result, &sections, &off_plane);

        let mut short = sections.clone();
        short[0].len -= 1;
        assert_region_parse_error(&result, &short, &tail);
        let mut out_of_bounds = sections.clone();
        out_of_bounds[0].off = tail.len() as u32;
        assert_region_parse_error(&result, &out_of_bounds, &tail);
    }

    #[test]
    fn sketch_regions_reject_bad_section_tables_but_allow_alignment_gaps() {
        let (result, sections, tail) = valid_region_response();
        let mut duplicate = sections.clone();
        duplicate.push(sections[0].clone());
        assert_region_parse_error(&result, &duplicate, &tail);
        let mut overlap = sections.clone();
        overlap.push(BinSection {
            name: "extra".into(),
            off: 4,
            len: 4,
        });
        assert_region_parse_error(&result, &overlap, &tail);
        let mut tail_with_extra = tail.clone();
        tail_with_extra.extend_from_slice(&[0; 4]);
        let mut unexpected = sections.clone();
        unexpected.push(BinSection {
            name: "extra".into(),
            off: tail.len() as u32,
            len: 4,
        });
        assert_region_parse_error(&result, &unexpected, &tail_with_extra);

        let mut aligned_tail = vec![0; 4];
        aligned_tail.extend_from_slice(&tail);
        let mut aligned = sections;
        aligned[0].off = 4;
        assert!(parse_sketch_regions("sk_1", &result, &aligned, &aligned_tail).is_ok());
    }

    /// SCHEMA §7.7 wire pin: the four `RestoreCheckpoint` arg keys, and specifically
    /// that `workerEpoch` comes from the REQUEST (the plan's fenced token), not from a
    /// live engine read — two verbs of one plan reading two epochs is the VF-B4 desync.
    #[test]
    fn restore_checkpoint_args_pin_the_wire_keys() {
        let req = RestoreRequest {
            checkpoint: onecad_core::regen::CheckpointRef {
                step_index: 4,
                checkpoint_id: onecad_core::regen::CheckpointId::new("ckpt_9"),
            },
            expected_history_prefix_hash: onecad_core::regen::HistoryPrefixHash::new("9c4d"),
            worker_epoch: WorkerEpoch(7),
            artifacts: None,
        };
        let args = restore_checkpoint_args(&req);
        assert_eq!(args["checkpointId"], "ckpt_9");
        assert_eq!(args["stepIndex"], 4);
        assert_eq!(args["expectedHistoryPrefixHash"], "9c4d");
        assert_eq!(args["workerEpoch"], 7);
        assert_eq!(
            args.as_object().unwrap().len(),
            4,
            "exactly the four §7.7 keys"
        );
    }

    #[test]
    fn acquire_args_and_evidence_round_trip() {
        let body = BodyId(Uuid::from_u128(0x3));
        let req = AcquireRequest {
            snapshot_id: SnapshotId(5012),
            body,
            picks: vec![Pick {
                topo_key: TopoKey::new("f:22"),
                anchor: None,
            }],
        };
        let args = acquire_element_ids_args(&req);
        assert_eq!(args["snapshotId"], 5012);
        assert_eq!(args["bodyId"], json!(body_id_wire(body)));
        assert_eq!(args["picks"][0]["topoKey"], "f:22");

        // Worker echoes evidence (existing id present ⇒ carried through).
        let result = json!({ "ids": [
            { "topoKey": "f:22", "kind": "face", "bodyId": body_id_wire(body), "elementId": "el_00000000000004a1", "descriptor": {} },
            { "topoKey": "e:3", "kind": "edge", "bodyId": body_id_wire(body), "elementId": "" }
        ]});
        let ev = parse_acquire_evidence(&result, body).unwrap();
        assert_eq!(ev.len(), 2);
        assert_eq!(
            ev[0].existing.as_ref().unwrap().as_str(),
            "el_00000000000004a1"
        );
        assert_eq!(ev[0].kind, onecad_core::document::refs::ElementKind::Face);
        assert!(ev[1].existing.is_none(), "empty elementId ⇒ Rust mints");
        assert_eq!(ev[1].kind, onecad_core::document::refs::ElementKind::Edge);
    }

    #[test]
    fn bind_element_ids_args_and_exact_echo() {
        use onecad_core::regen::ElementBinding;

        let body = BodyId(Uuid::from_u128(3));
        let req = BindElementIdsRequest {
            snapshot_id: SnapshotId(5012),
            bindings: vec![ElementBinding {
                import_source_identity: None,
                element_id: ElementId::new("el_face"),
                topo_key: TopoKey::new("f:2"),
                body,
                kind: ElementKind::Face,
                anchor: None,
            }],
        };
        let args = bind_element_ids_args(&req);
        assert_eq!(args["snapshotId"], 5012);
        assert_eq!(args["bindings"][0]["bodyId"], body_id_wire(body));
        assert_eq!(args["bindings"][0]["topoKey"], "f:2");
        assert_eq!(args["bindings"][0]["elementId"], "el_face");
        assert_eq!(args["bindings"][0]["kind"], "face");

        let ok = json!({ "bound": [{
            "bodyId": body_id_wire(body),
            "topoKey": "f:2",
            "elementId": "el_face",
            "kind": "face"
        }] });
        assert!(validate_bind_element_ids_result(&req, &ok).is_ok());
        let wrong = json!({ "bound": [{
            "bodyId": body_id_wire(body),
            "topoKey": "f:3",
            "elementId": "el_face",
            "kind": "face"
        }] });
        assert!(validate_bind_element_ids_result(&req, &wrong).is_err());
        assert!(validate_bind_element_ids_result(&req, &json!({ "bound": [] })).is_err());
    }

    #[test]
    fn resolve_refs_parses_all_three_outcomes() {
        let result = json!({ "resolutions": [
            // M4a shape: `elementId` in its own slot (Rust-minted), `topoKey` = evidence.
            { "refId": "op_5.input0", "outcome": "autoBind", "elementId": "el_top", "topoKey": "f:1", "score": 0.94, "margin": 0.31 },
            { "refId": "op_5.input1", "outcome": "unchanged", "elementId": "el_9", "topoKey": "f:2" },
            { "refId": "op_5.input2", "outcome": "needsRepair",
              "needsRepair": { "refId": "op_5.input2", "ladderFailed": "descriptor", "reason": "ambiguous", "candidates": [] } },
            // Unminted dry-run autoBind: empty elementId, topoKey still rides as evidence.
            { "refId": "op_5.input3", "outcome": "autoBind", "elementId": "", "topoKey": "f:3", "score": 0.9, "margin": 0.2 }
        ]});
        let res = parse_resolve_refs(&result);
        assert_eq!(res.len(), 4);
        match &res[0].outcome {
            ResolveOutcome::AutoBind {
                element_id,
                score,
                topo_key,
                ..
            } => {
                assert_eq!(element_id.as_str(), "el_top", "elementId in its own slot");
                assert!((score - 0.94).abs() < 1e-9);
                assert_eq!(
                    topo_key.as_ref().map(TopoKey::as_str),
                    Some("f:1"),
                    "topoKey rides as evidence"
                );
            }
            other => panic!("expected AutoBind, got {other:?}"),
        }
        assert!(matches!(
            &res[1].outcome,
            ResolveOutcome::Unchanged { element_id } if element_id.as_ref().map(ElementId::as_str) == Some("el_9")
        ));
        assert!(matches!(res[2].outcome, ResolveOutcome::NeedsRepair(_)));
        // Unminted autoBind: empty elementId, topoKey preserved as evidence.
        match &res[3].outcome {
            ResolveOutcome::AutoBind {
                element_id,
                topo_key,
                ..
            } => {
                assert!(element_id.as_str().is_empty(), "unminted ⇒ empty elementId");
                assert_eq!(topo_key.as_ref().map(TopoKey::as_str), Some("f:3"));
            }
            other => panic!("expected AutoBind, got {other:?}"),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// BodyId wire-form rendering (M2 code-review defects 1–6) — the params/inputs body
// fields must cross the wire as `body_<uuid>` (SCHEMA §2), never a bare core-serde
// uuid (which the worker's BodyStore, keyed `body_<opId>`, would never resolve).
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod body_wire_tests {
    use super::*;
    use onecad_core::document::record::{
        BooleanMode, BooleanOp, BooleanParams, DeterminismSettings, ExtrudeParams, FilletParams,
        OperationInputs, RevolveParams, SweepParams,
    };
    use onecad_core::document::refs::{AxisRef, ElementKind, ElementRef, Extra, PrimaryRef};
    use onecad_core::document::variables::Scalar;
    use onecad_core::ids::RecordId;

    fn planned(op: Operation, inputs: OperationInputs) -> PlannedOp {
        PlannedOp {
            record_id: RecordId(Uuid::from_u128(0xE0)),
            step_index: 1,
            operation: op,
            inputs,
            determinism: DeterminismSettings::default(),
        }
    }

    fn extrude_cut(target: BodyId) -> ExtrudeParams {
        ExtrudeParams {
            profile: None,
            distance: Scalar::new(5.0),
            draft_angle_deg: Scalar::new(0.0),
            mode: ExtrudeMode::Blind,
            boolean_mode: BooleanMode::Cut,
            target_body: Some(target),
            target_face: None,
            two_directions: false,
            mode2: ExtrudeMode::Blind,
            distance2: Scalar::new(0.0),
            target_face2: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn to_wire_body_form_rewrites_only_body_keys() {
        let u = Uuid::from_u128(0xABC);
        let bare = u.to_string();
        let mut v = json!({
            "targetBodyId": bare,
            "toolBodyId": bare,
            "sourceBodyId": bare,
            "bodyId": bare,
            "sketchId": bare,        // not a body key
            "elementId": "el_1",
            "bodyIdList": bare,      // contains but does not END with BodyId
            "nested": { "axis": { "bodyId": bare } },
            "already": { "targetBodyId": format!("body_{u}") },  // idempotent
            "empty": { "targetBodyId": "" },                     // NewBody
            // Worker-authored frozen evidence: round-trips verbatim, never rewritten.
            "intent": { "bodyId": bare, "descriptor": { "refBodyId": bare } },
        });
        to_wire_body_form(&mut v);
        let want = format!("body_{u}");
        for k in ["targetBodyId", "toolBodyId", "sourceBodyId", "bodyId"] {
            assert_eq!(v[k], json!(want), "{k} → body_<uuid>");
        }
        assert_eq!(v["sketchId"], json!(bare), "sketchId is not a body key");
        assert_eq!(
            v["bodyIdList"],
            json!(bare),
            "suffix match only (not substring)"
        );
        assert_eq!(v["nested"]["axis"]["bodyId"], json!(want), "recurses");
        assert_eq!(
            v["already"]["targetBodyId"],
            json!(want),
            "already-prefixed is left as-is (idempotent)"
        );
        assert_eq!(v["empty"]["targetBodyId"], json!(""), "empty stays empty");
        assert_eq!(
            v["intent"],
            json!({ "bodyId": bare, "descriptor": { "refBodyId": bare } }),
            "intent subtree (worker-authored evidence) round-trips verbatim"
        );
    }

    #[test]
    fn wire_op_boolean_renders_body_wire_form() {
        let target = BodyId(Uuid::from_u128(0x11));
        let tool = BodyId(Uuid::from_u128(0x22));
        let op = Operation::Known(KnownOperation::Boolean(BooleanParams::single(
            BooleanOp::Cut,
            target,
            tool,
        )));
        let inputs = op.derive_inputs();
        let w = wire_op(&planned(op, inputs));
        assert_eq!(w["params"]["targetBodyId"], json!(body_id_wire(target)));
        assert_eq!(w["params"]["toolBodyId"], json!(body_id_wire(tool)));
        // inputs[] whole-body refs carry the same wire form + kind "body".
        assert_eq!(
            w["inputs"][0]["primary"]["bodyId"],
            json!(body_id_wire(target))
        );
        assert_eq!(w["inputs"][0]["primary"]["kind"], json!("body"));
        assert_eq!(
            w["inputs"][1]["primary"]["bodyId"],
            json!(body_id_wire(tool))
        );
    }

    #[test]
    fn wire_op_boolean_tools_array_renders_every_tool() {
        let target = BodyId(Uuid::from_u128(0x11));
        let tools = [0x22, 0x23, 0x24].map(|n| BodyId(Uuid::from_u128(n)));
        let op = Operation::Known(KnownOperation::Boolean(BooleanParams::new(
            BooleanOp::Intersect,
            target,
            tools.to_vec(),
            true,
        )));
        let w = wire_op(&planned(op.clone(), op.derive_inputs()));
        let wire_tools: Vec<String> = tools.iter().map(|t| body_id_wire(*t)).collect();
        assert_eq!(
            w["params"],
            json!({"operation":"Intersect","targetBodyId":body_id_wire(target),
                "toolBodyIds":wire_tools,"keepTools":true})
        );
        let slots: Vec<Value> = w["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|input| input["primary"]["bodyId"].clone())
            .collect();
        let expected: Vec<Value> = std::iter::once(target)
            .chain(tools)
            .map(|b| json!(body_id_wire(b)))
            .collect();
        assert_eq!(slots, expected, "inputs[] = target, then tools in order");
        let previewed = preview_wire_op(&op, "op_preview");
        assert_eq!(previewed["params"], w["params"]);
        assert_eq!(previewed["inputs"], w["inputs"]);
    }

    #[test]
    fn wire_op_extrude_cut_renders_target_body_wire_form() {
        let target = BodyId(Uuid::from_u128(0x33));
        let op = Operation::Known(KnownOperation::Extrude(extrude_cut(target)));
        let inputs = op.derive_inputs();
        let w = wire_op(&planned(op, inputs));
        assert_eq!(w["params"]["targetBodyId"], json!(body_id_wire(target)));
    }

    /// The worker has no expression engine and no variable table: it receives the
    /// NUMBER, never the text. (The planner hashes the same stripped form, so the
    /// hash always describes the bytes the worker actually gets.)
    #[test]
    fn wire_op_strips_a_scalar_expression_and_keeps_its_value() {
        let mut params = extrude_cut(BodyId(Uuid::from_u128(0x33)));
        params.distance = Scalar::with_expr(25.0, "depth * 2 + 5mm");
        let op = Operation::Known(KnownOperation::Extrude(params));
        let inputs = op.derive_inputs();
        let w = wire_op(&planned(op, inputs));
        assert_eq!(w["params"]["distance"], json!({ "value": 25.0 }));
        assert!(
            !serde_json::to_string(&w["params"])
                .unwrap()
                .contains("expr"),
            "no expression text may reach the wire: {}",
            w["params"]
        );
    }

    /// F1 — the DetachComponent counterpart of the strip test above. This op
    /// exposes no registered scalars, so `lower_operation`'s strip cannot reach
    /// its placement: the seam (`FrozenPlacement::clear_bindings`, called by
    /// `library::detach_component_at`) is the only thing keeping an expression
    /// off the wire, and the worker has no way to evaluate one.
    #[test]
    fn a_detached_placement_carries_no_expression_onto_the_wire() {
        use onecad_core::document::record::{
            ComponentSourceRef, DetachComponentParams, FrozenPlacement,
        };

        let mut placement = FrozenPlacement {
            translate: [
                Scalar::with_expr(20.0, "w * 2"),
                Scalar::new(0.0),
                Scalar::new(4.0),
            ],
            rotate: Default::default(),
        };
        let lower = |placement: FrozenPlacement| {
            let op = Operation::Known(KnownOperation::DetachComponent(DetachComponentParams {
                source: ComponentSourceRef::Generator {
                    generator_id: "iso4762".into(),
                    generator_version: 1,
                    params: Default::default(),
                    extra: Default::default(),
                },
                placement,
                extra: Default::default(),
            }));
            let inputs = op.derive_inputs();
            wire_op(&planned(op, inputs))
        };

        // Unstripped, the text really would reach the worker — asserted so the
        // check below cannot pass vacuously.
        assert!(
            serde_json::to_string(&lower(placement.clone()).clone()["params"])
                .unwrap()
                .contains("expr")
        );

        placement.clear_bindings();
        let w = lower(placement);
        assert_eq!(
            w["params"]["placement"]["translate"][0],
            json!({ "value": 20.0 })
        );
        assert!(
            !serde_json::to_string(&w["params"])
                .unwrap()
                .contains("expr"),
            "no expression text may reach the wire: {}",
            w["params"]
        );
    }

    #[test]
    fn element_ref_wire_body_form_kind_and_extra_survive() {
        let body = BodyId(Uuid::from_u128(0x44));
        let mut extra = Extra::new();
        extra.insert("alienRefKey".into(), json!({ "keep": true }));
        let r = ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body,
                element: ElementId::new("el_9"),
                kind: ElementKind::Face,
                extra: Default::default(),
            }),
            intent: None,
            anchor: None,
            extra,
        };
        let w = element_ref_wire(&r);
        assert_eq!(w["primary"]["bodyId"], json!(body_id_wire(body)));
        assert_eq!(w["primary"]["elementId"], json!("el_9"));
        assert_eq!(
            w["primary"]["kind"],
            json!("face"),
            "kind lowercases via derive"
        );
        assert_eq!(
            w["alienRefKey"],
            json!({ "keep": true }),
            "serde-flattened extra preserved (hand-rolled builder dropped it)"
        );
    }

    #[test]
    fn edge_input_refs_bare_fallback_attaches_operated_body() {
        let body = BodyId(Uuid::from_u128(0x55));
        let ids = vec![ElementId::new("e:5"), ElementId::new("e:6")];
        let with_body = edge_input_refs(&[], &ids, &[body]);
        assert_eq!(
            with_body[0]["primary"]["bodyId"],
            json!(body_id_wire(body)),
            "bare fallback attaches the operated body (defect 5)"
        );
        assert_eq!(with_body[0]["primary"]["elementId"], json!("e:5"));
        assert_eq!(with_body[0]["primary"]["kind"], json!("edge"));
        // No body input ⇒ element-only (a clear worker-side "requires body input").
        let no_body = edge_input_refs(&[], &ids, &[]);
        assert!(no_body[0]["primary"].get("bodyId").is_none());
        assert_eq!(no_body[0]["primary"]["elementId"], json!("e:5"));
    }

    #[test]
    fn wire_op_fillet_bare_edge_ids_carries_operated_body() {
        let body = BodyId(Uuid::from_u128(0x66));
        let op = Operation::Known(KnownOperation::Fillet(FilletParams {
            radius: Scalar::new(2.0),
            edge_ids: vec![ElementId::new("e:14")],
            edges: vec![],
            chain_tangent_edges: false,
            tangent_closure_version: None,
            overflow: None,
            overflow_version: None,
            extra: Default::default(),
        }));
        // The graph-view carries the operated body at bodies[0] (as the plan would
        // when the fillet's body input is known), exercising the bare-fallback attach.
        let mut inputs = OperationInputs::default();
        inputs.bodies.push(body);
        inputs.elements.push(ElementId::new("e:14"));
        let w = wire_op(&planned(op, inputs));
        assert_eq!(
            w["inputs"][0]["primary"]["bodyId"],
            json!(body_id_wire(body))
        );
        assert_eq!(w["inputs"][0]["primary"]["kind"], json!("edge"));
    }

    /// SCHEMA §7.3 (2026-08-06) `op.offsetFace`: the params lower every scalar +
    /// the bare `faceIds`, `targetBodyId` crosses in the worker's `body_<uuid>`
    /// form, and `inputs[]` carries the typed refs in the NORMATIVE slot order
    /// (operative faces in stored order, `Total` opposite LAST).
    #[test]
    fn wire_op_offset_face_lowers_params_and_the_normative_slot_order() {
        use onecad_core::document::record::{OffsetDistanceType, OffsetFaceParams};

        let body = BodyId(Uuid::from_u128(0x68));
        let face = |el: &str| ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body,
                element: ElementId::new(el),
                kind: ElementKind::Face,
                extra: Default::default(),
            }),
            intent: None,
            anchor: Some(onecad_core::document::refs::AnchorIntent {
                world_point: Vec3::new_unchecked(1.0, 2.0, 3.0),
                surface_uv: None,
                local_frame: None,
                adjacency_hint: None,
                extra: Default::default(),
            }),
            extra: Default::default(),
        };
        let lower = |p: OffsetFaceParams| {
            let op = Operation::Known(KnownOperation::OffsetFace(p));
            let inputs = op.derive_inputs();
            wire_op(&planned(op, inputs))
        };

        let multi = lower(OffsetFaceParams {
            face_ids: vec![ElementId::new("el_f1"), ElementId::new("el_f2")],
            primary_face_ids: vec![ElementId::new("el_f1")],
            faces: vec![face("el_f1"), face("el_f2")],
            distance: Scalar::new(2.5),
            distance_type: OffsetDistanceType::Offset,
            chain_tangent_faces: true,
            opposite_face_id: None,
            opposite_face: None,
            target_body: body,
            result_policy_version: Some(2),
            extra: Default::default(),
        });
        assert_eq!(multi["opType"], json!("OffsetFace"));
        assert_eq!(multi["params"]["faceIds"], json!(["el_f1", "el_f2"]));
        assert_eq!(multi["params"]["primaryFaceIds"], json!(["el_f1"]));
        assert_eq!(multi["params"]["resultPolicyVersion"], json!(2));
        assert_eq!(multi["params"]["distance"], json!({ "value": 2.5 }));
        assert_eq!(multi["params"]["distanceType"], json!("Offset"));
        assert_eq!(multi["params"]["chainTangentFaces"], json!(true));
        assert_eq!(
            multi["params"]["targetBodyId"],
            json!(body_id_wire(body)),
            "the worker keys its BodyStore by body_<uuid>, not a bare uuid"
        );
        // Skip-none: an `Offset` push-pull emits no opposite-face keys at all.
        assert!(multi["params"].get("oppositeFaceId").is_none());
        assert!(multi["params"].get("oppositeFace").is_none());
        // Slot table: one typed ref per operative face, in stored order.
        let slots = multi["inputs"].as_array().expect("inputs[]");
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0]["primary"]["elementId"], json!("el_f1"));
        assert_eq!(slots[1]["primary"]["elementId"], json!("el_f2"));
        assert_eq!(
            slots[0]["primary"]["bodyId"],
            json!(body_id_wire(body)),
            "a nested primary.bodyId is rewritten to wire form too"
        );

        let total = lower(OffsetFaceParams {
            face_ids: vec![ElementId::new("el_top")],
            primary_face_ids: vec![ElementId::new("el_top")],
            faces: vec![face("el_top")],
            distance: Scalar::new(12.0),
            distance_type: OffsetDistanceType::Total,
            chain_tangent_faces: false,
            opposite_face_id: Some(ElementId::new("el_bottom")),
            opposite_face: Some(face("el_bottom")),
            target_body: body,
            result_policy_version: Some(2),
            extra: Default::default(),
        });
        assert_eq!(total["params"]["distanceType"], json!("Total"));
        assert_eq!(total["params"]["oppositeFaceId"], json!("el_bottom"));
        let slots = total["inputs"].as_array().expect("inputs[]");
        assert_eq!(slots.len(), 2);
        assert_eq!(slots[0]["primary"]["elementId"], json!("el_top"));
        assert_eq!(
            slots[1]["primary"]["elementId"],
            json!("el_bottom"),
            "the Total opposite face is the LAST slot"
        );
    }

    /// SCHEMA §7.3: a two-distance chamfer's second leg reaches the worker as
    /// `params.distance2` and a distance-angle one as `params.angleDeg` (DEGREES on
    /// the wire); an equal-leg chamfer emits NEITHER key — the wire form of every
    /// existing chamfer is byte-identical. The mode is read off PRESENCE, so a
    /// payload carrying both is refused upstream by the session rather than
    /// resolved here (`ChamferParams::validate`).
    #[test]
    fn wire_op_chamfer_carries_distance2_or_angle_deg_only_when_set() {
        use onecad_core::document::record::ChamferParams;

        let body = BodyId(Uuid::from_u128(0x67));
        let chamfer = |d2: Option<f64>, angle: Option<f64>| {
            let op = Operation::Known(KnownOperation::Chamfer(ChamferParams {
                radius: Scalar::new(1.0),
                distance2: d2.map(Scalar::new),
                angle_deg: angle.map(Scalar::new),
                edge_ids: vec![ElementId::new("e:14")],
                edges: vec![],
                reference_faces: Vec::new(),
                reference_face_refs: Vec::new(),
                chain_tangent_edges: true,
                tangent_closure_version: None,
                overflow: None,
                overflow_version: None,
                extra: Default::default(),
            }));
            let mut inputs = OperationInputs::default();
            inputs.bodies.push(body);
            inputs.elements.push(ElementId::new("e:14"));
            wire_op(&planned(op, inputs))
        };

        let equal = chamfer(None, None);
        assert!(
            equal["params"].get("distance2").is_none(),
            "equal-leg chamfer emits no distance2: {}",
            equal["params"]
        );
        assert!(
            equal["params"].get("angleDeg").is_none(),
            "equal-leg chamfer emits no angleDeg: {}",
            equal["params"]
        );

        let asym = chamfer(Some(2.5), None);
        assert_eq!(asym["params"]["distance2"], json!({ "value": 2.5 }));
        assert_eq!(asym["params"]["radius"], json!({ "value": 1.0 }));
        assert!(asym["params"].get("angleDeg").is_none());

        let angled = chamfer(None, Some(30.0));
        assert_eq!(angled["params"]["angleDeg"], json!({ "value": 30.0 }));
        assert_eq!(angled["params"]["radius"], json!({ "value": 1.0 }));
        assert!(
            angled["params"].get("distance2").is_none(),
            "a distance-angle chamfer names no second distance: {}",
            angled["params"]
        );

        // The mutually-exclusive payload never reaches the wire: it is refused by
        // the single writer, BY NAME, before an op is ever lowered.
        let both = ChamferParams {
            radius: Scalar::new(1.0),
            distance2: Some(Scalar::new(2.5)),
            angle_deg: Some(Scalar::new(30.0)),
            edge_ids: vec![ElementId::new("e:14")],
            edges: vec![],
            reference_faces: Vec::new(),
            reference_face_refs: Vec::new(),
            chain_tangent_edges: true,
            tangent_closure_version: None,
            overflow: None,
            overflow_version: None,
            extra: Default::default(),
        };
        let err = both.validate().expect_err("both modes at once is refused");
        assert!(
            err.contains("distance2") && err.contains("angleDeg"),
            "the refusal names BOTH fields: {err}"
        );
    }

    #[test]
    fn sweep_commit_and_preview_preserve_explicit_profile_path_and_legacy_version() {
        use onecad_core::document::refs::SketchRegionRef;
        use onecad_core::ids::{RegionId, SketchId};

        let ranges = [
            None,
            Some(onecad_core::document::record::SweepPathRange {
                start_radians: -0.4,
                end_radians: 0.3,
            }),
        ];
        for version in [None, Some(2), Some(3)] {
            for path_range in ranges {
                let sketch = SketchId(Uuid::from_u128(0x5c));
                let path = SketchId(Uuid::from_u128(0x5d));
                let operation = Operation::Known(KnownOperation::Sweep(SweepParams {
                    profile: Some(SketchRegionRef {
                        sketch,
                        region: RegionId::new("r_0123456789abcdef"),
                        region_identity_version: version,
                        region_anchor: Some([0.25, -0.5]),
                        extra: Default::default(),
                    }),
                    path_sketch: Some(path),
                    path_edge: None,
                    path_range,
                    boolean_mode: BooleanMode::NewBody,
                    extra: Default::default(),
                }));
                let planned = planned(operation.clone(), operation.derive_inputs());
                let commit = wire_op(&planned);
                let preview = preview_wire_op(&operation, commit["opId"].as_str().unwrap());
                assert_eq!(commit["params"], preview["params"]);
                assert_eq!(
                    commit["params"].get("pathRange"),
                    path_range
                        .map(|range| serde_json::to_value(range).unwrap())
                        .as_ref()
                );
                assert_eq!(commit["inputs"], json!([]));
                assert_eq!(commit["params"]["sketchId"], sketch.to_string());
                assert_eq!(commit["params"]["pathSketchId"], path.to_string());
                assert_eq!(commit["params"]["regionId"], "r_0123456789abcdef");
                assert_eq!(commit["params"]["regionAnchor"], json!([0.25, -0.5]));
                assert!(commit["params"].get("profile").is_none());
                assert!(commit["params"].get("pathEdgeId").is_none());
                assert_eq!(
                    commit["params"].get("regionIdentityVersion"),
                    version.map(|v| json!(v)).as_ref()
                );
            }
        }
    }

    #[test]
    fn wire_op_lifts_profile_to_sketch_and_region_for_extrude_and_revolve() {
        use onecad_core::document::refs::SketchRegionRef;
        use onecad_core::ids::{RegionId, SketchId};

        let sid = SketchId(Uuid::from_u128(0x5c));
        let region = "r_0123456789abcdef";
        let profile = SketchRegionRef {
            sketch: sid,
            region: RegionId::new(region),
            region_identity_version: Some(2),
            region_anchor: None,
            extra: Default::default(),
        };

        // Extrude: profile {sketchId, regionId} is lifted to top-level params; the
        // core-only `profile` wrapper (SCHEMA §7.3 has none) is dropped.
        let ex = Operation::Known(KnownOperation::Extrude(ExtrudeParams {
            profile: Some(profile.clone()),
            distance: Scalar::new(5.0),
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
        let w = wire_op(&planned(ex.clone(), ex.derive_inputs()));
        assert_eq!(w["params"]["sketchId"], json!(sid.to_string()));
        assert_eq!(w["params"]["regionId"], json!(region));
        assert_eq!(w["params"]["regionIdentityVersion"], json!(2));
        assert!(
            w["params"].get("profile").is_none(),
            "the core-only `profile` wrapper is dropped from the wire"
        );

        // Revolve: same lift (the frontend Revolve WP now sends a profile too; the
        // worker's RevolveOp reads params.sketchId/regionId via the SAME find_sketch +
        // build_profile_face path as Extrude).
        let rev = Operation::Known(KnownOperation::Revolve(RevolveParams {
            profile: Some(profile),
            angle_deg: Scalar::new(360.0),
            axis: None,
            boolean_mode: BooleanMode::NewBody,
            target_body: None,
            extra: Default::default(),
        }));
        let w = wire_op(&planned(rev.clone(), rev.derive_inputs()));
        assert_eq!(w["params"]["sketchId"], json!(sid.to_string()));
        assert_eq!(w["params"]["regionId"], json!(region));
        assert_eq!(w["params"]["regionIdentityVersion"], json!(2));
        assert!(w["params"].get("profile").is_none());

        // An EMPTY regionId is NOT forwarded (keeps the worker's first-region fallback).
        let ex_empty = Operation::Known(KnownOperation::Extrude(ExtrudeParams {
            profile: Some(SketchRegionRef {
                sketch: sid,
                region: RegionId::new(""),
                region_identity_version: None,
                region_anchor: None,
                extra: Default::default(),
            }),
            distance: Scalar::new(5.0),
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
        let w = wire_op(&planned(ex_empty.clone(), ex_empty.derive_inputs()));
        assert_eq!(w["params"]["sketchId"], json!(sid.to_string()));
        assert!(
            w["params"].get("regionId").is_none(),
            "empty regionId is not forwarded (first-region fallback)"
        );
    }

    /// SCHEMA §7.3 "Region anchor": the optional `regionAnchor` rides the wire as
    /// a FLAT `params.regionAnchor` `[u, v]` array — present exactly when the core
    /// profile carries one, and absent otherwise (an anchor key the worker sees is
    /// an anchor the user actually picked, never a lift artifact).
    #[test]
    fn wire_op_lifts_region_anchor_only_when_the_profile_carries_one() {
        use onecad_core::document::refs::SketchRegionRef;
        use onecad_core::ids::{RegionId, SketchId};

        let sid = SketchId(Uuid::from_u128(0x5d));
        let profile = |anchor: Option<[f64; 2]>| SketchRegionRef {
            sketch: sid,
            region: RegionId::new("r_anchor"),
            region_identity_version: Some(3),
            region_anchor: anchor,
            extra: Default::default(),
        };
        let extrude = |anchor: Option<[f64; 2]>| {
            Operation::Known(KnownOperation::Extrude(ExtrudeParams {
                profile: Some(profile(anchor)),
                distance: Scalar::new(5.0),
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
            }))
        };
        let revolve = |anchor: Option<[f64; 2]>| {
            Operation::Known(KnownOperation::Revolve(RevolveParams {
                profile: Some(profile(anchor)),
                angle_deg: Scalar::new(360.0),
                axis: None,
                boolean_mode: BooleanMode::NewBody,
                target_body: None,
                extra: Default::default(),
            }))
        };

        for build in [
            &extrude as &dyn Fn(Option<[f64; 2]>) -> Operation,
            &revolve as &dyn Fn(Option<[f64; 2]>) -> Operation,
        ] {
            let with = build(Some([12.0, 8.0]));
            let w = wire_op(&planned(with.clone(), with.derive_inputs()));
            assert_eq!(
                w["params"]["regionAnchor"],
                json!([12.0, 8.0]),
                "a picked anchor rides the wire flat and verbatim"
            );

            let without = build(None);
            let w = wire_op(&planned(without.clone(), without.derive_inputs()));
            assert!(
                w["params"].get("regionAnchor").is_none(),
                "no anchor in the core profile means no key on the wire"
            );
        }
    }

    /// PreviewOp and ExecutePlan MUST lower the SAME typed `Operation` to the SAME
    /// wire op — for EVERY op the frontend can open a preview session on, not just
    /// Extrude (`src/ipc/previewOps.ts` `OP_BUILDERS`). Both sides go through
    /// `lower_operation`, so this is a regression fence around that single seam:
    /// any future opType-specific branch on either path breaks it here first.
    #[test]
    fn preview_and_commit_share_profile_and_body_lowering() {
        use onecad_core::document::record::{ChamferParams, ShellParams};
        use onecad_core::document::refs::SketchRegionRef;
        use onecad_core::ids::{RegionId, SketchId};

        let target = BodyId(Uuid::from_u128(0x88));
        let tool = BodyId(Uuid::from_u128(0x89));
        let edge_body = BodyId(Uuid::from_u128(0x8a));
        let profile = SketchRegionRef {
            sketch: SketchId(Uuid::from_u128(0x99)),
            region: RegionId::new("r_non_first"),
            region_identity_version: Some(2),
            region_anchor: None,
            extra: Default::default(),
        };
        let edge_ref = |body: BodyId, element: &str| ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body,
                element: ElementId::new(element),
                kind: ElementKind::Edge,
                extra: Default::default(),
            }),
            intent: None,
            anchor: None,
            extra: Default::default(),
        };
        let face_ref = |body: BodyId, element: &str| ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body,
                element: ElementId::new(element),
                kind: ElementKind::Face,
                extra: Default::default(),
            }),
            intent: None,
            anchor: None,
            extra: Default::default(),
        };

        let mut extrude = extrude_cut(target);
        extrude.profile = Some(profile.clone());

        let cases: Vec<(&str, Operation)> = vec![
            (
                "Extrude",
                Operation::Known(KnownOperation::Extrude(extrude)),
            ),
            (
                "Revolve",
                Operation::Known(KnownOperation::Revolve(RevolveParams {
                    profile: Some(profile.clone()),
                    angle_deg: Scalar::new(90.0),
                    axis: Some(AxisRef::Element {
                        body: target,
                        edge: ElementId::new("e:2"),
                        edge_ref: None,
                        extra: Default::default(),
                    }),
                    boolean_mode: BooleanMode::Cut,
                    target_body: Some(target),
                    extra: Default::default(),
                })),
            ),
            (
                "Fillet",
                Operation::Known(KnownOperation::Fillet(FilletParams {
                    radius: Scalar::new(2.0),
                    edge_ids: vec![ElementId::new("e:14"), ElementId::new("e:15")],
                    edges: vec![edge_ref(edge_body, "e:14"), edge_ref(edge_body, "e:15")],
                    chain_tangent_edges: true,
                    tangent_closure_version: None,
                    overflow: None,
                    overflow_version: None,
                    extra: Default::default(),
                })),
            ),
            (
                "Chamfer",
                Operation::Known(KnownOperation::Chamfer(ChamferParams {
                    radius: Scalar::new(1.0),
                    distance2: None,
                    angle_deg: None,
                    edge_ids: vec![ElementId::new("e:16")],
                    edges: vec![edge_ref(edge_body, "e:16")],
                    reference_faces: Vec::new(),
                    reference_face_refs: Vec::new(),
                    chain_tangent_edges: true,
                    tangent_closure_version: None,
                    overflow: None,
                    overflow_version: None,
                    extra: Default::default(),
                })),
            ),
            (
                "Shell",
                Operation::Known(KnownOperation::Shell(ShellParams {
                    thickness: Scalar::new(1.5),
                    open_faces: vec![ElementId::new("el_f1")],
                    faces: vec![face_ref(target, "el_f1")],
                    target_body: Some(target),
                    extra: Default::default(),
                })),
            ),
            (
                "Boolean",
                Operation::Known(KnownOperation::Boolean(BooleanParams::single(
                    BooleanOp::Cut,
                    target,
                    tool,
                ))),
            ),
        ];

        for (name, operation) in cases {
            let planned = planned(operation.clone(), operation.derive_inputs());
            let committed = wire_op(&planned);
            let previewed = preview_wire_op(&operation, &planned.record_id.to_string());
            assert_eq!(previewed["opType"], json!(name), "{name}: opType tag");
            for key in ["opType", "opId", "inputs", "params"] {
                assert_eq!(
                    previewed[key], committed[key],
                    "{name}: PreviewOp and ExecutePlan diverged at {key}"
                );
            }
        }

        // Extrude keeps its named pins (EXTRUDE-REGION-PARITY): the boolean target
        // renders in worker body form, a non-first region survives, and the
        // core-only `profile` wrapper is gone.
        let mut params = extrude_cut(target);
        params.profile = Some(profile);
        let operation = Operation::Known(KnownOperation::Extrude(params));
        let previewed = preview_wire_op(&operation, "op-1");
        assert_eq!(
            previewed["params"]["targetBodyId"],
            json!(body_id_wire(target))
        );
        assert_eq!(previewed["params"]["regionId"], json!("r_non_first"));
        assert_eq!(previewed["params"]["regionIdentityVersion"], json!(2));
        assert!(previewed["params"].get("profile").is_none());
    }

    #[test]
    fn wire_op_revolve_renders_axis_and_target_body_wire_form() {
        let axis_body = BodyId(Uuid::from_u128(0x77));
        let target = BodyId(Uuid::from_u128(0x88));
        let op = Operation::Known(KnownOperation::Revolve(RevolveParams {
            profile: None,
            angle_deg: Scalar::new(90.0),
            axis: Some(AxisRef::Element {
                body: axis_body,
                edge: ElementId::new("e:2"),
                edge_ref: None,
                extra: Default::default(),
            }),
            boolean_mode: BooleanMode::Cut,
            target_body: Some(target),
            extra: Default::default(),
        }));
        let inputs = op.derive_inputs();
        let w = wire_op(&planned(op, inputs));
        // Both body-bearing params fields (edge-axis body + boolean target) → wire form
        // via to_wire_body_form; the worker reads them from params (no inputs branch).
        assert_eq!(
            w["params"]["axis"]["bodyId"],
            json!(body_id_wire(axis_body)),
            "edge-axis body → wire form (defect 4)"
        );
        assert_eq!(w["params"]["targetBodyId"], json!(body_id_wire(target)));
    }

    #[test]
    fn wire_op_typed_revolve_axis_emits_one_repairable_input() {
        let body = BodyId(Uuid::from_u128(0x91));
        let typed = ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body,
                element: ElementId::new("el_axis"),
                kind: ElementKind::Edge,
                extra: Default::default(),
            }),
            intent: Some(onecad_core::document::refs::IntentQuery {
                version: 1,
                kind: ElementKind::Edge,
                descriptor: json!({ "curveType": 0 }),
                extra: Default::default(),
            }),
            anchor: None,
            extra: Default::default(),
        };
        let op = Operation::Known(KnownOperation::Revolve(RevolveParams {
            profile: None,
            angle_deg: Scalar::new(90.0),
            axis: Some(AxisRef::Element {
                body,
                edge: ElementId::new("e:stale-legacy"),
                edge_ref: Some(typed),
                extra: Default::default(),
            }),
            boolean_mode: BooleanMode::NewBody,
            target_body: None,
            extra: Default::default(),
        }));
        let wire = wire_op(&planned(op.clone(), op.derive_inputs()));
        assert_eq!(wire["params"]["axis"]["edgeId"], json!("e:stale-legacy"));
        assert_eq!(wire["inputs"].as_array().map(Vec::len), Some(1));
        assert_eq!(wire["inputs"][0]["primary"]["elementId"], json!("el_axis"));
        assert_eq!(wire["inputs"][0], wire["params"]["axis"]["edgeRef"]);
    }

    // ── HISTORY-HARDEN H5/H9 — one slot table, four mirrors ─────────────────

    /// One repair slot of an op, in `refId` order (`"<opId>.input<k>"`).
    #[derive(Clone, Copy, Debug)]
    enum Slot {
        /// A whole-body wire ref: never element-addressable.
        Body,
        /// A typed element ref the wire `inputs[k]` carries (by element id).
        Wire(&'static str),
        /// A typed element ref the worker resolves IN-OP at `<opId>.input<k>`
        /// but that deliberately rides `params`, not `inputs[]` (the
        /// `mate.target` rule: Sketch `hostFace`, PlaceComponent mate).
        OffWire(&'static str),
    }

    /// Every [`KnownOperation`] variant, by tag. The match is exhaustive, so a
    /// new variant fails to COMPILE here; adding its arm means bumping
    /// `ALL_VARIANT_TAGS` beside it, which then fails the test until the new
    /// variant also gets a fixture.
    fn variant_tag(k: &KnownOperation) -> &'static str {
        match k {
            KnownOperation::Sketch(_) => "Sketch",
            KnownOperation::Extrude(_) => "Extrude",
            KnownOperation::Revolve(_) => "Revolve",
            KnownOperation::Fillet(_) => "Fillet",
            KnownOperation::Chamfer(_) => "Chamfer",
            KnownOperation::Shell(_) => "Shell",
            KnownOperation::Boolean(_) => "Boolean",
            KnownOperation::LinearPattern(_) => "LinearPattern",
            KnownOperation::CircularPattern(_) => "CircularPattern",
            KnownOperation::FeaturePattern(_) => "FeaturePattern",
            KnownOperation::Loft(_) => "Loft",
            KnownOperation::Sweep(_) => "Sweep",
            KnownOperation::MirrorBody(_) => "MirrorBody",
            KnownOperation::ImportStep(_) => "ImportStep",
            KnownOperation::TransformBody(_) => "TransformBody",
            KnownOperation::Hole(_) => "Hole",
            KnownOperation::Gear(_) => "Gear",
            KnownOperation::OffsetFace(_) => "OffsetFace",
            KnownOperation::PlaceComponent(_) => "PlaceComponent",
            KnownOperation::DetachComponent(_) => "DetachComponent",
        }
    }
    const ALL_VARIANT_TAGS: usize = 20;

    fn primary_id(r: &ElementRef) -> String {
        r.primary
            .as_ref()
            .map_or_else(|| "<no primary>".into(), |p| p.element.as_str().to_string())
    }

    /// Every table that names an op's topological input slots, checked against
    /// one declared slot list per fixture. Mismatches are COLLECTED, not panicked
    /// on, so one run reports every diverging op at once.
    fn slot_table_mismatches(
        name: &str,
        op_type: &str,
        params: &Value,
        slots: &[Slot],
    ) -> Vec<String> {
        let mut out = Vec::new();
        let mut known: KnownOperation =
            serde_json::from_value(json!({ "opType": op_type, "params": params }))
                .unwrap_or_else(|e| panic!("{name}: fixture deserializes: {e}"));
        let element_ids: Vec<&str> = slots
            .iter()
            .filter_map(|s| match s {
                Slot::Wire(id) | Slot::OffWire(id) => Some(*id),
                Slot::Body => None,
            })
            .collect();

        // (a) evidence stamping covers exactly the element slots, in slot order.
        let stamped: Vec<String> = known
            .element_refs_mut()
            .into_iter()
            .map(|r| primary_id(r))
            .collect();
        if stamped != element_ids {
            out.push(format!(
                "{name}: element_refs_mut {stamped:?} != slot table {element_ids:?}"
            ));
        }
        // (b) the stored-ref view agrees (Extrude also keeps INACTIVE targets).
        let stored: Vec<String> = known
            .stored_element_refs()
            .into_iter()
            .map(primary_id)
            .collect();
        if op_type != "Extrude" && stored != element_ids {
            out.push(format!(
                "{name}: stored_element_refs {stored:?} != slot table {element_ids:?}"
            ));
        }

        let operation = Operation::Known(known);
        // (c) repair hydration: `<opId>.input<k>` names exactly slot k.
        for k in 0..=slots.len() {
            let want = match slots.get(k) {
                Some(Slot::Wire(id) | Slot::OffWire(id)) => Some((*id).to_string()),
                Some(Slot::Body) | None => None,
            };
            let got = crate::document_runtime::element_ref_input(&operation, k).map(primary_id);
            if got != want {
                out.push(format!(
                    "{name}: element_ref_input(input{k}) = {got:?}, want {want:?}"
                ));
            }
        }

        // (d) the wire `inputs[]` is the on-wire prefix, index-aligned with the
        // repair slots (an OffWire slot never precedes an on-wire one).
        let inputs = operation.derive_inputs();
        let wired = wire_op_inputs(&operation, &inputs);
        let wired = wired.as_array().expect("inputs[] is an array");
        let on_wire: Vec<&Slot> = slots
            .iter()
            .take_while(|s| !matches!(s, Slot::OffWire(_)))
            .collect();
        if slots
            .iter()
            .skip(on_wire.len())
            .any(|s| !matches!(s, Slot::OffWire(_)))
        {
            out.push(format!(
                "{name}: fixture error — an on-wire slot follows an OffWire one"
            ));
        }
        if wired.len() != on_wire.len() {
            out.push(format!(
                "{name}: wire inputs[] has {} slots, want {}",
                wired.len(),
                on_wire.len()
            ));
        }
        for (k, (slot, w)) in on_wire.iter().zip(wired.iter()).enumerate() {
            match slot {
                Slot::Body if w["primary"]["kind"] != "body" => {
                    out.push(format!("{name}: inputs[{k}] should be a body ref, got {w}"));
                }
                Slot::Wire(_) => {
                    let mirror = crate::document_runtime::element_ref_input(&operation, k)
                        .map(element_ref_wire);
                    if mirror.as_ref() != Some(w) {
                        out.push(format!(
                            "{name}: inputs[{k}] = {w} but repair slot hydrates {mirror:?}"
                        ));
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// **The slot-table consistency guard.** Four hand-synchronised tables name an
    /// op's topological input slots and MUST agree slot for slot:
    /// `KnownOperation::element_refs_mut` (evidence stamping, H5),
    /// `KnownOperation::stored_element_refs`, [`wire_op_inputs`] (what the worker's
    /// ladder receives, SCHEMA §7.3) and `document_runtime::element_ref_input` (what a
    /// repair `refId` `"<opId>.input<k>"` hydrates, SCHEMA §9).
    ///
    /// A slot missing from `element_ref_input` leaves a refId-only `resolve_refs`
    /// with no evidence while the planner lowers the full ref (the H9 Hole defect,
    /// later repeated for Gear `placement.face` and Sketch `hostFace`). A slot
    /// missing from `element_refs_mut` ships `intent: null` forever.
    ///
    /// Every variant has a fixture in its MOST ref-bearing form, with a DISTINCT
    /// element id per slot so a swapped order fails, not just a wrong count.
    /// `InputPath` (the `EditOperationInput` writer) is checked against the same
    /// hydration by `document_runtime::tests`
    /// `every_input_path_rebinds_the_slot_its_refid_hydrates`, because it needs an
    /// edit session; Gear/Sketch rebind through
    /// `UpdateOperationParams`/`UpdateSketchAttachment` instead (see
    /// `*_hydrates_and_rebinds_at_input0`).
    #[test]
    fn every_known_operation_agrees_on_its_ref_slot_table() {
        let b = "00000000-0000-0000-0000-0000000000b0";
        let b2 = "00000000-0000-0000-0000-0000000000b1";
        let sk = "00000000-0000-0000-0000-000000000011";
        let er = |el: &str, kind: &str| {
            json!({
                "primary": { "bodyId": b, "elementId": el, "kind": kind },
                "anchor": { "worldPoint": [1.0, 2.0, 3.0] }
            })
        };
        let plane = json!({ "kind": "XY", "origin": [0,0,0], "xAxis": [0,1,0], "yAxis": [-1,0,0], "normal": [0,0,1] });
        let involute = json!({
            "teeth": 20, "module": 2.0, "height": 5.0, "pressureAngleDeg": 20.0,
            "shift": 0.0, "helixAngleDeg": 0.0, "doubleHelix": false,
            "propertiesFromTool": false, "undercut": false, "backlash": 0.0,
            "clearance": 0.25, "head": 0.0, "sampleCount": 20,
            "axleHole": false, "offsetHole": false
        });
        let component = |mate: Option<Value>| {
            let mut p = json!({
                "componentId": "onecad.std.iso4762", "componentVersion": "1.0.0",
                "componentRevision": format!("sha256:{}", "0".repeat(64)),
                "source": { "kind": "generator", "generatorId": "iso4762", "generatorVersion": 1 },
                "placement": { "translate": [0.0, 0.0, 0.0] }
            });
            if let Some(m) = mate {
                p["mate"] = m;
            }
            p
        };
        use Slot::{Body, OffWire, Wire};

        let cases: Vec<(&str, &str, Value, Vec<Slot>)> = vec![
            (
                "sketch: hostFace is slot 0, off-wire (worker mints <opId>.input0)",
                "Sketch",
                json!({ "sketchId": sk, "plane": plane, "hostFace": er("f_host", "face") }),
                vec![OffWire("f_host")],
            ),
            (
                "sketch: world plane ⇒ no slots",
                "Sketch",
                json!({ "sketchId": sk, "plane": plane }),
                vec![],
            ),
            (
                "extrude ToFace both directions",
                "Extrude",
                json!({ "distance": 5.0, "draftAngleDeg": 0.0, "distance2": 0.0, "extrudeMode": "ToFace", "targetFace": er("f_t1", "face"), "twoDirections": true, "extrudeMode2": "ToFace", "targetFace2": er("f_t2", "face"), "booleanMode": "NewBody" }),
                vec![Wire("f_t1"), Wire("f_t2")],
            ),
            (
                "extrude Blind + ToFace2: targetFace2 collapses to slot 0",
                "Extrude",
                json!({ "distance": 5.0, "draftAngleDeg": 0.0, "distance2": 0.0, "extrudeMode": "Blind", "targetFace": er("f_t1", "face"), "twoDirections": true, "extrudeMode2": "ToFace", "targetFace2": er("f_t2", "face"), "booleanMode": "NewBody" }),
                vec![Wire("f_t2")],
            ),
            (
                "revolve typed edge axis",
                "Revolve",
                json!({ "angleDeg": 90.0, "booleanMode": "NewBody", "axis": { "kind": "edge", "bodyId": b, "edgeId": "e:2", "edgeRef": er("e_axis", "edge") } }),
                vec![Wire("e_axis")],
            ),
            (
                "fillet: edges in order",
                "Fillet",
                json!({ "radius": 2.0, "edgeIds": ["e_1", "e_2"], "edges": [er("e_1", "edge"), er("e_2", "edge")] }),
                vec![Wire("e_1"), Wire("e_2")],
            ),
            (
                "chamfer: N edges, then one reference face per pair",
                "Chamfer",
                json!({ "radius": 1.0, "distance2": 2.0, "edgeIds": ["e_1", "e_2"], "edges": [er("e_1", "edge"), er("e_2", "edge")],
                        "referenceFaces": [{ "edgeId": "e_1", "faceId": "f_r1" }], "referenceFaceRefs": [er("f_r1", "face")] }),
                vec![Wire("e_1"), Wire("e_2"), Wire("f_r1")],
            ),
            (
                "shell: open faces in order",
                "Shell",
                json!({ "thickness": 1.5, "openFaces": ["f_o1", "f_o2"], "faces": [er("f_o1", "face"), er("f_o2", "face")], "targetBodyId": b }),
                vec![Wire("f_o1"), Wire("f_o2")],
            ),
            (
                "boolean: target then tools, whole bodies",
                "Boolean",
                json!({ "operation": "Cut", "targetBodyId": b, "toolBodyId": b2 }),
                vec![Body, Body],
            ),
            (
                "linearPattern: source body",
                "LinearPattern",
                json!({ "direction": [1,0,0], "count": 2, "spacing": 5.0, "sourceBodyId": b }),
                vec![Body],
            ),
            (
                "circularPattern: source body",
                "CircularPattern",
                json!({ "axisOrigin": [0,0,0], "axisDirection": [0,0,1], "count": 3, "angleDeg": 120.0, "sourceBodyId": b }),
                vec![Body],
            ),
            (
                "featurePattern: source records only",
                "FeaturePattern",
                json!({ "sourceRecordIds": ["00000000-0000-0000-0000-0000000000f1"], "layout": { "kind": "Linear", "direction": [1,0,0], "spacing": 5.0 }, "count": 2, "semanticsVersion": 1 }),
                vec![],
            ),
            (
                "loft: profile sketches only",
                "Loft",
                json!({ "booleanMode": "NewBody", "profiles": [] }),
                vec![],
            ),
            (
                "sweep: sketches only",
                "Sweep",
                json!({ "booleanMode": "NewBody" }),
                vec![],
            ),
            (
                "mirrorBody: source body",
                "MirrorBody",
                json!({ "planePoint": [0,0,0], "planeNormal": [0,0,1], "sourceBodyId": b }),
                vec![Body],
            ),
            (
                "importStep: no inputs",
                "ImportStep",
                json!({ "sourceSha256": "aa", "sourceCodec": "step", "sourceName": "x.step" }),
                vec![],
            ),
            (
                "transformBody: one body per target",
                "TransformBody",
                json!({ "translate": [1,0,0], "targets": [b, b2] }),
                vec![Body, Body],
            ),
            (
                "hole: [host body, host face]",
                "Hole",
                json!({ "targetBodyId": b, "face": er("f_seat", "face"), "point": [0,0,0], "axis": [0,0,-1], "depth": null, "holeType": "simple", "diameter": 5.0 }),
                vec![Body, Wire("f_seat")],
            ),
            (
                "gear on a face: placement.face is slot 0",
                "Gear",
                json!({ "recipe": "involuteExternal", "placement": { "face": er("f_gear", "face"), "frame": null, "point": [1.0, 2.0, 3.0] }, "involuteExternal": involute }),
                vec![Wire("f_gear")],
            ),
            (
                "gear on a frame: no slots",
                "Gear",
                json!({ "recipe": "involuteExternal", "placement": { "face": null, "frame": { "origin": [1.0, 2.0, 3.0], "axis": [0.0, 0.0, 1.0], "xDir": [1.0, 0.0, 0.0] }, "point": [1.0, 2.0, 3.0] }, "involuteExternal": involute }),
                vec![],
            ),
            (
                "offsetFace Total: faces, then the opposite face LAST",
                "OffsetFace",
                json!({ "targetBodyId": b, "faceIds": ["f_1"], "faces": [er("f_1", "face")], "distance": 12.0, "distanceType": "Total", "chainTangentFaces": false, "oppositeFaceId": "f_opp", "oppositeFace": er("f_opp", "face") }),
                vec![Wire("f_1"), Wire("f_opp")],
            ),
            (
                "offsetFace: operative faces in stored order",
                "OffsetFace",
                json!({ "targetBodyId": b, "faceIds": ["f_1", "f_2"], "faces": [er("f_1", "face"), er("f_2", "face")], "distance": 2.5, "chainTangentFaces": true }),
                vec![Wire("f_1"), Wire("f_2")],
            ),
            (
                "placeComponent with mate: target is slot 0, off-wire (P3 WP-3.1)",
                "PlaceComponent",
                component(Some(
                    json!({ "selfAttachment": "shank_axis", "target": er("f_mate", "face"), "kind": "concentric", "flipped": false }),
                )),
                vec![OffWire("f_mate")],
            ),
            (
                "placeComponent free: no slots",
                "PlaceComponent",
                component(None),
                vec![],
            ),
            (
                "detachComponent: no slots",
                "DetachComponent",
                json!({ "source": { "kind": "generator", "generatorId": "iso4762", "generatorVersion": 1 }, "placement": { "translate": [0.0, 0.0, 0.0] } }),
                vec![],
            ),
        ];

        let mut mismatches = Vec::new();
        let mut covered = std::collections::BTreeSet::new();
        for (name, op_type, params, slots) in &cases {
            let known: KnownOperation =
                serde_json::from_value(json!({ "opType": op_type, "params": params }))
                    .unwrap_or_else(|e| panic!("{name}: fixture deserializes: {e}"));
            covered.insert(variant_tag(&known));
            mismatches.extend(slot_table_mismatches(name, op_type, params, slots));
        }
        assert_eq!(
            covered.len(),
            ALL_VARIANT_TAGS,
            "every KnownOperation variant needs a fixture; covered {covered:?}"
        );
        assert!(
            mismatches.is_empty(),
            "ref slot tables disagree:\n  {}",
            mismatches.join("\n  ")
        );
    }

    // ── HISTORY-HARDEN H9 — the repair SLOT TABLE ───────────────────────────

    /// H9: an EMPTY `anchor` object from the worker is read as "no anchor", not
    /// as a parse failure.
    ///
    /// `PlanExecutor.cpp` renders `{"anchor": {}}` for a ref authored WITHOUT one
    /// (`ref.anchor_json.is_null() ? json::object() : …`), while
    /// `AnchorIntent::world_point` is required. The strict read turned "this
    /// reference broke and carries no evidence" — the most ordinary unrepairable
    /// case — into a fatal `Protocol` error that tore the worker down, so the item
    /// never reached the repair panel at all. Structural fields stay strict; only
    /// this optional evidence field is tolerant.
    #[test]
    fn an_empty_anchor_object_parses_as_no_anchor_instead_of_failing() {
        let items = parse_needs_repair(
            Some(&json!([{
                "refId": "op_5.input1",
                "ladderFailed": "descriptor",
                "reason": "no-candidates",
                "anchor": {}
            }])),
            4,
        )
        .expect("an anchorless needsRepair item must PARSE, not tear down the worker");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].step_index, 4, "the enclosing step is injected");
        assert_eq!(items[0].ref_id, "op_5.input1");
        assert!(items[0].anchor.is_none(), "an empty anchor is no anchor");

        // `null` is treated the same way…
        let items = parse_needs_repair(
            Some(&json!([{ "refId": "r", "ladderFailed": "descriptor", "reason": "ambiguous", "anchor": null }])),
            0,
        )
        .expect("a null anchor parses");
        assert!(items[0].anchor.is_none());

        // …and a REAL anchor still rides through untouched.
        let items = parse_needs_repair(
            Some(&json!([{
                "refId": "r",
                "ladderFailed": "descriptor",
                "reason": "ambiguous",
                "anchor": { "worldPoint": [1.0, 2.0, 3.0], "surfaceUv": [0.25, 0.75] }
            }])),
            0,
        )
        .expect("a populated anchor parses");
        let anchor = items[0].anchor.as_ref().expect("anchor survives");
        assert_eq!(anchor.world_point.x, 1.0);
        assert!(anchor.surface_uv.is_some());

        // A malformed STRUCTURAL field is still a hard error (no blanket leniency).
        assert!(parse_needs_repair(
            Some(&json!([{ "refId": "r", "ladderFailed": "not-a-level", "reason": "ambiguous" }])),
            0
        )
        .is_err());
    }

    #[test]
    fn feature_pattern_ownership_mismatch_repair_parses_with_a_closed_ladder_level() {
        // The worker's `FEATURE_PATTERN_PRODUCER_BIND` items carry FeaturePattern
        // extras and a `reason` outside the documented set; both must degrade, and
        // `ladderFailed` must stay inside the closed enum or the whole planStep
        // fails to parse (SCHEMA §9, 2026-09-13).
        let items = parse_needs_repair(
            Some(&json!([{
                "refId": "3f2a9c1e-5b7d-5c1a-8e2f-0a1b2c3d4e5f.input1",
                "elementId": "el_seat",
                "ladderFailed": "descriptor",
                "reason": "ownership-mismatch",
                "scoringVersion": 6,
                "instance": 2,
                "sourceRecordId": "source_chamfer",
                "inputIndex": 1,
                "candidates": [],
                "uiLabel": "FeaturePattern virtual reference ownership mismatch"
            }])),
            3,
        )
        .expect("an ownership-mismatch item parses");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].ladder_failed,
            onecad_core::document::repair::LadderLevel::Descriptor
        );
        assert_eq!(
            items[0].reason,
            onecad_core::document::repair::RepairReason::Unknown,
            "an unlisted reason token degrades instead of failing the payload"
        );
        assert!(parse_needs_repair(
            Some(&json!([{ "refId": "r.input0", "ladderFailed": "identity", "reason": "ownership-mismatch" }])),
            3
        )
        .is_err(), "a level outside the closed enum is still a hard error");
    }

    #[test]
    fn feature_pattern_repair_fixture_replays_through_strict_repair_parser() {
        let fixture = include_str!("../../../../protocol/fixtures/feature_pattern_repair.ndjson");
        let repair = fixture
            .lines()
            .filter(|line| !line.trim_start().starts_with('#'))
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|directive| {
                let expected = directive.get("expect")?;
                let repairs = &expected["payload"]["needsRepair"];
                (expected.get("event")?.as_str()? == "planStep"
                    && repairs.as_array().is_some_and(|items| !items.is_empty()))
                .then(|| repairs.clone())
            })
            .expect("canonical FeaturePattern repair event");
        let parsed = parse_needs_repair(Some(&repair), 2)
            .expect("canonical evidence repair obeys the closed repair schema");
        assert_eq!(parsed.len(), 1);
        assert_eq!(
            parsed[0].ladder_failed,
            onecad_core::document::repair::LadderLevel::Descriptor
        );
        assert_eq!(
            parsed[0].reason,
            onecad_core::document::repair::RepairReason::NoCandidates
        );
        assert!(parsed[0].ui_label.contains("instance 1"));
        assert!(parsed[0].ui_label.contains("source source_chamfer"));
        assert!(parsed[0].ui_label.contains("input 0"));
        assert!(parsed[0]
            .ui_label
            .contains("missing resolved source evidence"));

        let nested_failure = fixture
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find_map(|directive| {
                // The nested-failure case is the `resp` that stopped `opFailed`
                // (fixture jobId 904); a `resp` expectation carries no top-level
                // `jobId`, so select it by its outcome, not by job.
                let expected = directive.get("expect")?;
                (expected.get("t")?.as_str()? == "resp"
                    && expected["result"]["stoppedReason"].as_str()? == "opFailed")
                    .then(|| expected["result"]["perStepResults"][0]["diagnostics"][0].clone())
            })
            .expect("canonical nested source failure diagnostic");
        assert_eq!(nested_failure["code"], "FEATURE_PATTERN_SOURCE_FAILED");
        assert_eq!(nested_failure["evidence"]["featurePattern"]["instance"], 1);
        assert_eq!(
            nested_failure["evidence"]["featurePattern"]["sourceRecordId"],
            "source_hole"
        );
        assert_eq!(
            nested_failure["evidence"]["featurePattern"]["sourceIndex"],
            0
        );
    }

    /// **The slot table.** [`wire_op_inputs`] decides, per `opType`, what the
    /// `k`-th entry of `inputs[]` IS — and therefore what a repair `refId`
    /// (`"<recordId>.input<k>"`, SCHEMA §9) names. The frontend's
    /// `inputPathFor(opType, slot, params)` (`src/ipc/tauriCommandMap.ts`) must
    /// map the SAME `(opType, k)` to the `InputPath` that writes that slot, and
    /// its vitest twin (`tauriCommandMap.test.ts`,
    /// "inputPathFor mirrors the Rust wire_op_inputs slot table") asserts the
    /// mirror case by case against this list.
    ///
    /// **A divergence between the two is a SILENT MIS-REPAIR**: the panel would
    /// send a well-formed `EditOperationInput` that overwrites a DIFFERENT input
    /// than the one the user clicked — e.g. before H9 every op's rebind was sent
    /// as `FilletEdges{k}`, which the core rejected for Hole/Shell/Extrude and
    /// would have silently rewritten edge `k` of any fillet that happened to
    /// match. Change one side, change the other, in the same commit.
    ///
    /// Each slot is pinned as its `primary.kind`: `"body"` (a whole-body ref —
    /// NOT addressable from the repair panel, whose candidates are element
    /// `TopoKey`s) or `"face"`/`"edge"` (a topological element slot).
    #[test]
    fn wire_op_inputs_slot_order_is_the_repair_slot_table() {
        let b = "00000000-0000-0000-0000-0000000000b0";
        let b2 = "00000000-0000-0000-0000-0000000000b1";
        let face_ref = json!({
            "primary": { "bodyId": b, "elementId": "el_2", "kind": "face" },
            "anchor": { "worldPoint": [1.0, 2.0, 3.0] }
        });
        let edge_ref = |el: &str| {
            json!({
                "primary": { "bodyId": b, "elementId": el, "kind": "edge" },
                "anchor": { "worldPoint": [1.0, 2.0, 3.0] }
            })
        };

        // (case name, opType, params, ordered slot kinds).
        let cases: Vec<(&str, &str, Value, Vec<&str>)> = vec![
            (
                "fillet: one slot per edge, in `edges` order",
                "Fillet",
                json!({ "radius": 2.0, "edgeIds": ["el_1", "el_3"], "edges": [edge_ref("el_1"), edge_ref("el_3")] }),
                vec!["edge", "edge"],
            ),
            (
                "chamfer: same table as fillet",
                "Chamfer",
                json!({ "radius": 1.0, "edgeIds": ["el_1"], "edges": [edge_ref("el_1")] }),
                vec!["edge"],
            ),
            (
                "shell: one slot per open face, in `openFaces` order",
                "Shell",
                json!({ "thickness": 1.5, "openFaces": ["el_2", "el_4"], "targetBodyId": b }),
                vec!["face", "face"],
            ),
            (
                "hole: [host body, host face] — slot 0 is NOT element-addressable",
                "Hole",
                json!({ "targetBodyId": b, "face": face_ref, "point": [0,0,0], "depth": null, "holeType": "simple", "diameter": 5.0 }),
                vec!["body", "face"],
            ),
            (
                "boolean: [target, tool] — both whole bodies",
                "Boolean",
                json!({ "operation": "Cut", "targetBodyId": b, "toolBodyId": b2 }),
                vec!["body", "body"],
            ),
            (
                "extrude Blind: no ToFace target ⇒ NO slots at all",
                "Extrude",
                json!({ "distance": 5.0, "draftAngleDeg": 0.0, "distance2": 0.0, "extrudeMode": "Blind", "twoDirections": false, "extrudeMode2": "Blind", "booleanMode": "NewBody" }),
                vec![],
            ),
            (
                "extrude ToFace, one direction: slot 0 = targetFace",
                "Extrude",
                json!({ "distance": 5.0, "draftAngleDeg": 0.0, "distance2": 0.0, "extrudeMode": "ToFace", "targetFace": face_ref, "twoDirections": false, "extrudeMode2": "Blind", "booleanMode": "NewBody" }),
                vec!["face"],
            ),
            (
                "extrude ToFace both directions: slot 0 = targetFace, slot 1 = targetFace2",
                "Extrude",
                json!({ "distance": 5.0, "draftAngleDeg": 0.0, "distance2": 0.0, "extrudeMode": "ToFace", "targetFace": face_ref, "twoDirections": true, "extrudeMode2": "ToFace", "targetFace2": face_ref, "booleanMode": "NewBody" }),
                vec!["face", "face"],
            ),
            (
                // THE trap the frontend must mirror: direction 1 is Blind, so
                // `targetFace2` COLLAPSES to slot 0 — a mapper that assumed
                // "slot 0 ⇒ second:false" would rebind the wrong face.
                "extrude Blind + second direction ToFace: slot 0 = targetFace2",
                "Extrude",
                json!({ "distance": 5.0, "draftAngleDeg": 0.0, "distance2": 0.0, "extrudeMode": "Blind", "targetFace": face_ref, "twoDirections": true, "extrudeMode2": "ToFace", "targetFace2": face_ref, "booleanMode": "NewBody" }),
                vec!["face"],
            ),
            (
                "extrude ToFace + twoDirections but mode2 Blind: only slot 0",
                "Extrude",
                json!({ "distance": 5.0, "draftAngleDeg": 0.0, "distance2": 0.0, "extrudeMode": "ToFace", "targetFace": face_ref, "twoDirections": true, "extrudeMode2": "Blind", "targetFace2": face_ref, "booleanMode": "NewBody" }),
                vec!["face"],
            ),
            (
                "revolve typed edge axis: edgeRef is inputs[0]",
                "Revolve",
                json!({ "angleDeg": 90.0, "booleanMode": "NewBody", "axis": { "kind": "edge", "bodyId": b, "edgeId": "e:2", "edgeRef": edge_ref("el_axis") } }),
                vec!["edge"],
            ),
            (
                "linearPattern: the source body",
                "LinearPattern",
                json!({ "direction": [1,0,0], "count": 2, "spacing": 5.0, "sourceBodyId": b }),
                vec!["body"],
            ),
            (
                "circularPattern: the source body",
                "CircularPattern",
                json!({ "axisOrigin": [0,0,0], "axisDirection": [0,0,1], "count": 3, "angleDeg": 120.0, "sourceBodyId": b }),
                vec!["body"],
            ),
            (
                "mirrorBody: the source body",
                "MirrorBody",
                json!({ "planePoint": [0,0,0], "planeNormal": [0,0,1], "sourceBodyId": b }),
                vec!["body"],
            ),
            (
                "transformBody: one slot per target, in `targets` order",
                "TransformBody",
                json!({ "translate": [1,0,0], "targets": [b, b2] }),
                vec!["body", "body"],
            ),
            (
                "sketch: hostFace is core-only ⇒ no slots",
                "Sketch",
                json!({ "sketchId": "00000000-0000-0000-0000-000000000011", "plane": { "kind": "XY", "origin": [0,0,0], "xAxis": [0,1,0], "yAxis": [-1,0,0], "normal": [0,0,1] }, "hostFace": face_ref }),
                vec![],
            ),
            (
                "loft: profile sketches only",
                "Loft",
                json!({ "booleanMode": "NewBody", "profiles": [] }),
                vec![],
            ),
            (
                "sweep: profile + path sketches only",
                "Sweep",
                json!({ "booleanMode": "NewBody" }),
                vec![],
            ),
            (
                "importStep: no inputs at all",
                "ImportStep",
                json!({ "sourceSha256": "aa", "sourceCodec": "step", "sourceName": "x.step" }),
                vec![],
            ),
            (
                "offsetFace: one slot per operative face, in `faces` order",
                "OffsetFace",
                json!({ "targetBodyId": b, "faceIds": ["el_2", "el_2"], "faces": [face_ref, face_ref], "distance": 2.5, "chainTangentFaces": true }),
                vec!["face", "face"],
            ),
            (
                // The `Total` opposite face is the LAST slot — a mapper that
                // assumed "every slot is an operative face" would rebind the
                // thickness reference as if it were part of the moved set.
                "offsetFace Total: the opposite face is the LAST slot",
                "OffsetFace",
                json!({ "targetBodyId": b, "faceIds": ["el_2"], "faces": [face_ref], "distance": 12.0, "distanceType": "Total", "chainTangentFaces": false, "oppositeFaceId": "el_2", "oppositeFace": face_ref }),
                vec!["face", "face"],
            ),
            (
                "placeComponent: no mate ⇒ dropped in free space, no slots",
                "PlaceComponent",
                json!({
                    "componentId": "onecad.std.iso4762", "componentVersion": "1.0.0",
                    "componentRevision": format!("sha256:{}", "0".repeat(64)),
                    "source": { "kind": "generator", "generatorId": "iso4762", "generatorVersion": 1 },
                    "placement": { "translate": [0.0, 0.0, 0.0] }
                }),
                vec![],
            ),
            (
                // P3 WP-3.1: mate is NEVER a wire input, present or not — the
                // worker's generic pre-flight would otherwise block the op on an
                // unresolved mate, contradicting spec §5.5 ("never drop it, never
                // silently move it"). `ComponentOp.cpp::resolve_mate_reseat` owns
                // mate resolution entirely, in-process, from `params.mate` alone.
                "placeComponent: mate present ⇒ STILL no wire input slot",
                "PlaceComponent",
                json!({
                    "componentId": "onecad.std.iso4762", "componentVersion": "1.0.0",
                    "componentRevision": format!("sha256:{}", "0".repeat(64)),
                    "source": { "kind": "generator", "generatorId": "iso4762", "generatorVersion": 1 },
                    "mate": { "selfAttachment": "shank_axis", "target": face_ref, "kind": "concentric", "flipped": false },
                    "placement": { "translate": [0.0, 0.0, 0.0] }
                }),
                vec![],
            ),
            (
                "detachComponent: no mate, no identity ⇒ no slots at all",
                "DetachComponent",
                json!({
                    "source": { "kind": "generator", "generatorId": "iso4762", "generatorVersion": 1 },
                    "placement": { "translate": [0.0, 0.0, 0.0] }
                }),
                vec![],
            ),
        ];

        for (name, op_type, params, expected) in &cases {
            let known: KnownOperation =
                serde_json::from_value(json!({ "opType": op_type, "params": params }))
                    .unwrap_or_else(|e| panic!("{name}: fixture deserializes: {e}"));
            let operation = Operation::Known(known);
            let inputs = operation.derive_inputs();
            let wired = wire_op_inputs(&operation, &inputs);
            let kinds: Vec<String> = wired
                .as_array()
                .expect("inputs[] is an array")
                .iter()
                .map(|r| r["primary"]["kind"].as_str().unwrap_or("?").to_string())
                .collect();
            assert_eq!(
                kinds, *expected,
                "{name}: inputs[] slot table — got {wired}"
            );
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// PrepareEdgeOp codec
// ─────────────────────────────────────────────────────────────────────────────
// ─────────────────────────────────────────────────────────────────────────────
// Chamfer `referenceFaces` lowering (SCHEMA §7.3, kernel-hardening WP-F)
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod chamfer_reference_face_wire_tests {
    use super::*;
    use onecad_core::document::record::{ChamferParams, ChamferReferenceFace, DeterminismSettings};
    use onecad_core::document::refs::{
        AnchorIntent, ElementKind, ElementRef, IntentQuery, PrimaryRef,
    };
    use onecad_core::document::variables::Scalar;
    use onecad_core::ids::RecordId;

    fn body() -> BodyId {
        BodyId(Uuid::from_u128(0xB0))
    }

    fn typed_ref(el: &str, kind: ElementKind, point: [f64; 3]) -> ElementRef {
        ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body: body(),
                element: ElementId::new(el),
                kind,
                extra: Default::default(),
            }),
            intent: Some(IntentQuery {
                version: 1,
                kind,
                descriptor: json!({ "shapeType": 4 }),
                extra: Default::default(),
            }),
            anchor: Some(AnchorIntent {
                world_point: onecad_core::math::Vec3::new_unchecked(point[0], point[1], point[2]),
                surface_uv: None,
                local_frame: None,
                adjacency_hint: None,
                extra: Default::default(),
            }),
            extra: Default::default(),
        }
    }

    /// The whole §7.3 contract for a typed asymmetric chamfer, in one frame:
    ///
    /// * `params.referenceFaces` carries the BARE `{edgeId, faceId}` pairs;
    /// * `params.referenceFaceRefs` is STRIPPED — the typed evidence has exactly one
    ///   wire channel, and it is `inputs[]`;
    /// * `inputs[]` is the `N` edge refs, then one FACE ref per pair, so the pair's
    ///   ref is addressable as `<opId>.input<N+i>`.
    #[test]
    fn a_typed_asymmetric_chamfer_lowers_pairs_in_params_and_face_refs_in_slots() {
        let op = Operation::Known(KnownOperation::Chamfer(ChamferParams {
            radius: Scalar::new(4.0),
            distance2: Some(Scalar::new(1.0)),
            angle_deg: None,
            edge_ids: vec![ElementId::new("el_edge")],
            edges: vec![typed_ref("el_edge", ElementKind::Edge, [-20.0, 20.0, 10.0])],
            reference_faces: vec![ChamferReferenceFace {
                edge_id: ElementId::new("el_edge"),
                face_id: ElementId::new("el_top"),
            }],
            reference_face_refs: vec![typed_ref("el_top", ElementKind::Face, [-10.0, 20.0, 10.0])],
            chain_tangent_edges: true,
            tangent_closure_version: Some(1),
            overflow: None,
            overflow_version: None,
            extra: Default::default(),
        }));
        let inputs = op.derive_inputs();
        let w = wire_op(&PlannedOp {
            record_id: RecordId(Uuid::from_u128(0xE0)),
            step_index: 2,
            operation: op,
            inputs,
            determinism: DeterminismSettings::default(),
        });

        assert_eq!(
            w["params"]["referenceFaces"],
            json!([{ "edgeId": "el_edge", "faceId": "el_top" }]),
            "params carry the bare pairs — got {w}"
        );
        assert!(
            w["params"].get("referenceFaceRefs").is_none(),
            "the typed refs are document-only; inputs[] is the wire channel — got {w}"
        );

        let slots = w["inputs"].as_array().expect("inputs[] is an array");
        assert_eq!(slots.len(), 2, "N edge refs then one face ref — got {w}");
        assert_eq!(slots[0]["primary"]["elementId"], json!("el_edge"));
        assert_eq!(slots[0]["primary"]["kind"], json!("edge"));
        // Slot 1 = `<opId>.input1` — the refId a §9 repair names for pair 0.
        assert_eq!(slots[1]["primary"]["elementId"], json!("el_top"));
        assert_eq!(slots[1]["primary"]["kind"], json!("face"));
        assert_eq!(
            slots[1]["primary"]["bodyId"],
            json!(body_id_wire(body())),
            "the face ref rides the same body the edges operate on"
        );
        assert_eq!(
            slots[1]["anchor"]["worldPoint"],
            json!([-10.0, 20.0, 10.0]),
            "the anchor SCHEMA §7.3 makes non-optional reaches the ladder"
        );
    }

    /// A LEGACY asymmetric chamfer (no pairs) lowers byte-identically to before
    /// WP-F: no `referenceFaces` key, no trailing slot.
    #[test]
    fn a_chamfer_without_pairs_lowers_unchanged() {
        let op = Operation::Known(KnownOperation::Chamfer(ChamferParams {
            radius: Scalar::new(4.0),
            distance2: Some(Scalar::new(1.0)),
            angle_deg: None,
            edge_ids: vec![ElementId::new("el_edge")],
            edges: vec![typed_ref("el_edge", ElementKind::Edge, [-20.0, 20.0, 10.0])],
            reference_faces: Vec::new(),
            reference_face_refs: Vec::new(),
            chain_tangent_edges: true,
            tangent_closure_version: Some(1),
            overflow: None,
            overflow_version: None,
            extra: Default::default(),
        }));
        let inputs = op.derive_inputs();
        let w = wire_op(&PlannedOp {
            record_id: RecordId(Uuid::from_u128(0xE0)),
            step_index: 2,
            operation: op,
            inputs,
            determinism: DeterminismSettings::default(),
        });
        assert!(w["params"].get("referenceFaces").is_none(), "got {w}");
        assert_eq!(w["inputs"].as_array().expect("array").len(), 1);
    }
}

#[cfg(test)]
mod classify_element_tests {
    use super::*;

    #[test]
    fn malformed_origin_is_not_fabricated() {
        for origin in [json!(null), json!([1, 2]), json!([1, "bad", 3])] {
            let value = json!({"present": true, "kind": "face", "surfaceType": "plane", "frame": {"origin": origin, "normal": [0, 0, 1]}});
            assert!(parse_classify_element(&value).unwrap().frame.is_none());
        }
    }

    /// SCHEMA §7.5 (kernel-hardening WP-I): a cylinder FACE frame may carry
    /// `sidedness`. It is OPTIONAL and CLOSED — absent, and a token this build
    /// does not know, are the same answer ("not measured") and both read as
    /// `None`, so a newer worker can never put a value the UI has no branch for
    /// in front of the user. Every pre-WP-I payload parses exactly as before.
    #[test]
    fn cylinder_sidedness_is_optional_closed_and_round_trips() {
        let frame = |extra: Value| {
            let mut f = json!({
                "origin": [10.0, 5.0, 0.0],
                "axis": [0.0, 0.0, 1.0],
                "radius": 3.0
            });
            if let (Some(obj), Some(add)) = (f.as_object_mut(), extra.as_object()) {
                for (k, v) in add {
                    obj.insert(k.clone(), v.clone());
                }
            }
            json!({ "present": true, "kind": "face", "surfaceType": "cylinder", "frame": f })
        };

        let hole = parse_classify_element(&frame(json!({ "sidedness": "hole" })))
            .expect("present ⇒ a DTO");
        assert_eq!(
            hole.frame.as_ref().unwrap().sidedness.as_deref(),
            Some("hole")
        );
        // …and it reaches the frontend under the SCHEMA's own key.
        let wire = serde_json::to_value(&hole).unwrap();
        assert_eq!(wire["frame"]["sidedness"], "hole");

        let pin = parse_classify_element(&frame(json!({ "sidedness": "pin" }))).unwrap();
        assert_eq!(pin.frame.unwrap().sidedness.as_deref(), Some("pin"));

        // Absent (a pre-WP-I worker), a token from a later build, and a
        // non-string all mean "not measured" — and the key is then omitted
        // entirely rather than sent as null.
        for payload in [
            json!({}),
            json!({ "sidedness": "chirality-from-2027" }),
            json!({ "sidedness": 7 }),
        ] {
            let dto = parse_classify_element(&frame(payload.clone())).unwrap();
            assert_eq!(
                dto.frame.as_ref().unwrap().sidedness,
                None,
                "unmeasured for {payload}"
            );
            let wire = serde_json::to_value(&dto).unwrap();
            assert!(
                wire["frame"].get("sidedness").is_none(),
                "absent means the key is skipped, never null: {wire}"
            );
            // The rest of the frame is untouched by the new field.
            assert_eq!(wire["frame"]["radius"], 3.0);
            assert_eq!(wire["frame"]["axis"], json!([0.0, 0.0, 1.0]));
        }
    }
}

#[cfg(test)]
mod prepare_edge_op_tests {
    use super::*;

    fn body() -> BodyId {
        BodyId(Uuid::from_u128(0x70))
    }

    #[test]
    fn args_render_mode_fence_chain_and_both_addressing_rungs() {
        let picks = [
            EdgeOpPick {
                body: Some(body()),
                address: FaceAddress::TopoKey("e:4"),
            },
            EdgeOpPick {
                body: None,
                address: FaceAddress::ElementId("el_9"),
            },
        ];
        let args = prepare_edge_op_args(SnapshotId(5012), EdgeOpMode::Chamfer, &picks, false);
        assert_eq!(args["snapshotId"], json!(5012));
        assert_eq!(args["mode"], json!("Chamfer"));
        assert_eq!(args["chainTangentEdges"], json!(false));
        assert_eq!(
            args["pickedEdges"][0]["bodyId"],
            json!(body_id_wire(body()))
        );
        assert_eq!(args["pickedEdges"][0]["topoKey"], json!("e:4"));
        assert!(args["pickedEdges"][0].get("elementId").is_none());
        assert_eq!(args["pickedEdges"][1]["elementId"], json!("el_9"));
        assert!(args["pickedEdges"][1].get("topoKey").is_none());
    }

    #[test]
    fn parses_accepted_closure_and_refusal() {
        let accepted = parse_prepare_edge_op(&json!({
            "snapshotId": 5012,
            "targetBodyId": "body_1",
            "edges": [
                { "topoKey": "e:4", "picked": true, "anchor": { "worldPoint": [1,2,3] } },
                { "topoKey": "e:5", "picked": false, "descriptor": { "curveType": 0 } }
            ],
            "refusal": null
        }))
        .expect("accepted closure");
        assert_eq!(accepted.edges.len(), 2);
        assert!(accepted.edges[0].picked);
        assert_eq!(
            accepted.edges[1].descriptor,
            Some(json!({ "curveType": 0 }))
        );

        let refused = parse_prepare_edge_op(&json!({
            "snapshotId": 5012,
            "targetBodyId": "",
            "edges": [],
            "refusal": { "code": "chainMismatch", "message": "expanded", "edges": ["e:5"] }
        }))
        .expect("refusal is an answer");
        assert_eq!(refused.refusal.expect("refusal").code, "chainMismatch");
    }

    #[test]
    fn rejects_malformed_accepted_results() {
        assert!(parse_prepare_edge_op(&json!({ "targetBodyId": "body_1" })).is_err());
        assert!(parse_prepare_edge_op(&json!({
            "snapshotId": 1, "targetBodyId": "", "edges": [{ "topoKey": "e:1" }]
        }))
        .is_err());
        assert!(parse_prepare_edge_op(&json!({
            "snapshotId": 1, "targetBodyId": "body_1", "edges": []
        }))
        .is_err());
        assert!(parse_prepare_edge_op(&json!({
            "snapshotId": 1, "targetBodyId": "body_1", "edges": [{ "picked": true }]
        }))
        .is_err());
    }

    /// SCHEMA §7.6 `contour` + `adjacentFaces` (kernel-hardening WP-F): forwarded
    /// verbatim when present, absent on an older worker, and STRICT — a malformed
    /// entry fails the parse rather than reaching the frontend truncated, because a
    /// Chamfer's reference-face pick is authored straight off this list.
    #[test]
    fn parses_contour_and_adjacent_faces_when_present() {
        let parsed = parse_prepare_edge_op(&json!({
            "snapshotId": 1,
            "targetBodyId": "body_1",
            "edges": [
                { "topoKey": "e:10", "picked": true, "contour": 0,
                  "adjacentFaces": ["f:3", "f:6"] },
                { "topoKey": "e:12", "picked": true, "contour": 1,
                  "adjacentFaces": ["f:4", "f:6"] }
            ]
        }))
        .expect("accepted closure");
        assert_eq!(parsed.edges[0].contour, Some(0));
        assert_eq!(
            parsed.edges[0].adjacent_faces.as_deref(),
            Some(["f:3".to_string(), "f:6".to_string()].as_slice())
        );
        assert_eq!(parsed.edges[1].contour, Some(1));
    }

    #[test]
    fn an_older_worker_omitting_the_adjacency_fields_still_parses() {
        let parsed = parse_prepare_edge_op(&json!({
            "snapshotId": 1,
            "targetBodyId": "body_1",
            "edges": [{ "topoKey": "e:10", "picked": true }]
        }))
        .expect("accepted closure");
        assert_eq!(parsed.edges[0].contour, None);
        assert_eq!(parsed.edges[0].adjacent_faces, None);
    }

    #[test]
    fn rejects_malformed_contour_and_adjacent_faces() {
        let edge = |extra: Value| {
            let mut e = json!({ "topoKey": "e:10", "picked": true });
            for (k, v) in extra.as_object().expect("object") {
                e[k] = v.clone();
            }
            parse_prepare_edge_op(&json!({
                "snapshotId": 1, "targetBodyId": "body_1", "edges": [e]
            }))
        };
        assert!(edge(json!({ "contour": "0" })).is_err(), "contour string");
        assert!(edge(json!({ "contour": -1 })).is_err(), "contour negative");
        assert!(edge(json!({ "contour": 1.5 })).is_err(), "contour float");
        assert!(
            edge(json!({ "adjacentFaces": "f:3" })).is_err(),
            "adjacentFaces must be an array"
        );
        assert!(
            edge(json!({ "adjacentFaces": ["f:3", 6] })).is_err(),
            "adjacentFaces entries must be strings"
        );
        // An empty list is structurally fine (the worker decides what it means).
        assert!(edge(json!({ "adjacentFaces": [] })).is_ok());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// AnalyzeEdgeOpRange codec (SCHEMA §7.6, 2026-08-20)
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod analyze_edge_op_range_tests {
    use super::*;

    fn body() -> BodyId {
        BodyId(Uuid::from_u128(0x51))
    }

    fn picks() -> Vec<EdgeOpPick<'static>> {
        vec![EdgeOpPick {
            body: Some(body()),
            address: FaceAddress::TopoKey("e:4"),
        }]
    }

    fn answer() -> Value {
        json!({
            "snapshotId": 5012,
            "mode": "Fillet",
            "targetBodyId": "body_1",
            "edges": ["e:4", "e:5"],
            "searchedRange": { "min": 0.001, "max": 17.32 },
            "lowerBound": 0.001,
            "bestKnownMax": 9.99925,
            "provenUpperBound": 10.0,
            "feasibleIntervals": [{ "lower": 0.001, "upper": 9.99925 }],
            "intervalsTruncated": false,
            "limitingEntities": [{ "topoKey": "e:4", "kind": "edge" }],
            "confidence": "bracketed",
            "monotonicObserved": true,
            "probesUsed": 71,
            "budgetExhausted": false,
            "stoppedReason": "converged",
            "refusal": null
        })
    }

    #[test]
    fn optional_request_fields_are_omitted_not_defaulted() {
        let bare = analyze_edge_op_range_args(
            SnapshotId(5012),
            EdgeOpMode::Fillet,
            &picks(),
            true,
            EdgeOpRangeRequest::default(),
        );
        assert_eq!(bare["snapshotId"], json!(5012));
        assert_eq!(bare["mode"], json!("Fillet"));
        assert_eq!(bare["pickedEdges"][0]["topoKey"], json!("e:4"));
        // An absent `range` means "the kernel's own body-derived bracket". A
        // `{min:0,max:0}` here would search nothing.
        assert!(bare.get("range").is_none());
        assert!(bare.get("probeBudget").is_none());

        let full = analyze_edge_op_range_args(
            SnapshotId(7),
            EdgeOpMode::Chamfer,
            &picks(),
            false,
            EdgeOpRangeRequest {
                min: Some(1.0),
                max: Some(6.0),
                probe_budget: Some(32),
            },
        );
        assert_eq!(full["mode"], json!("Chamfer"));
        assert_eq!(full["chainTangentEdges"], json!(false));
        assert_eq!(full["range"], json!({ "min": 1.0, "max": 6.0 }));
        assert_eq!(full["probeBudget"], json!(32));

        let floor_only = analyze_edge_op_range_args(
            SnapshotId(7),
            EdgeOpMode::Fillet,
            &picks(),
            true,
            EdgeOpRangeRequest {
                min: Some(1.0),
                ..EdgeOpRangeRequest::default()
            },
        );
        assert_eq!(floor_only["range"], json!({ "min": 1.0 }));
    }

    #[test]
    fn parses_a_measured_answer() {
        let dto = parse_analyze_edge_op_range(&answer()).expect("measured answer");
        assert_eq!(dto.snapshot_id, 5012);
        assert_eq!(dto.mode, "Fillet");
        assert_eq!(dto.edges, vec!["e:4".to_string(), "e:5".to_string()]);
        assert_eq!(dto.lower_bound, Some(0.001));
        assert_eq!(dto.best_known_max, Some(9.99925));
        assert_eq!(dto.proven_upper_bound, Some(10.0));
        assert_eq!(dto.feasible_intervals.len(), 1);
        assert_eq!(dto.limiting_entities[0].topo_key, "e:4");
        assert_eq!(dto.confidence, "bracketed");
        assert_eq!(dto.stopped_reason, "converged");
        assert_eq!(dto.probes_used, 71);
        assert!(dto.refusal.is_none());
    }

    #[test]
    fn unproven_bounds_stay_none_and_serialize_as_null() {
        let mut result = answer();
        result["lowerBound"] = Value::Null;
        result["bestKnownMax"] = Value::Null;
        result["provenUpperBound"] = Value::Null;
        result["feasibleIntervals"] = json!([]);
        result["confidence"] = json!("none");
        let dto = parse_analyze_edge_op_range(&result).expect("an unproven answer is an answer");
        assert_eq!(dto.lower_bound, None);
        assert_eq!(dto.best_known_max, None);
        assert_eq!(dto.proven_upper_bound, None);
        // The FRONTEND must see the key. An absent key and a `null` read the same
        // in TypeScript, but only one of them survives a `skip_serializing_if`,
        // and the DTO must not be allowed to grow one.
        let wire = serde_json::to_value(&dto).expect("serialize");
        assert_eq!(wire["lowerBound"], Value::Null);
        assert_eq!(wire["bestKnownMax"], Value::Null);
        assert_eq!(wire["provenUpperBound"], Value::Null);
    }

    #[test]
    fn a_refusal_is_an_answer() {
        let mut result = answer();
        result["refusal"] = json!({
            "code": "crossBody", "message": "picks span bodies", "edges": ["e:4"]
        });
        let dto = parse_analyze_edge_op_range(&result).expect("refusal parses");
        assert_eq!(dto.refusal.expect("refusal").code, "crossBody");
    }

    #[test]
    fn rejects_an_unknown_vocabulary_rather_than_guessing() {
        // A confidence rung the frontend cannot interpret means it cannot know
        // what it is allowed to clamp. Failing loudly beats picking a clamp.
        let mut unknown_confidence = answer();
        unknown_confidence["confidence"] = json!("probably");
        assert!(parse_analyze_edge_op_range(&unknown_confidence).is_err());

        let mut unknown_stop = answer();
        unknown_stop["stoppedReason"] = json!("gaveUp");
        assert!(parse_analyze_edge_op_range(&unknown_stop).is_err());

        let mut unknown_mode = answer();
        unknown_mode["mode"] = json!("Draft");
        assert!(parse_analyze_edge_op_range(&unknown_mode).is_err());

        assert!(parse_analyze_edge_op_range(&json!({ "mode": "Fillet" })).is_err());
    }

    #[test]
    fn rejects_a_violated_ordering_invariant() {
        // SCHEMA §7.6: `lowerBound <= bestKnownMax < provenUpperBound`. Every
        // consumer clamps with these three, so a violation must not reach one.
        let mut inverted = answer();
        inverted["lowerBound"] = json!(20.0);
        assert!(parse_analyze_edge_op_range(&inverted).is_err());

        let mut ceiling_at_the_max = answer();
        ceiling_at_the_max["provenUpperBound"] = json!(9.99925);
        assert!(parse_analyze_edge_op_range(&ceiling_at_the_max).is_err());

        let mut inverted_interval = answer();
        inverted_interval["feasibleIntervals"] = json!([{ "lower": 5.0, "upper": 1.0 }]);
        assert!(parse_analyze_edge_op_range(&inverted_interval).is_err());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// PrepareOffsetFace codec (SCHEMA §7.6, 2026-08-06)
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod prepare_offset_face_tests {
    use super::*;

    fn body() -> BodyId {
        BodyId(Uuid::from_u128(0x70))
    }

    #[test]
    fn args_render_both_addressing_rungs_and_the_wire_body_form() {
        let picks = [
            OffsetFacePick {
                body: Some(body()),
                address: FaceAddress::TopoKey("f:22"),
            },
            OffsetFacePick {
                body: None,
                address: FaceAddress::ElementId("el_9c"),
            },
        ];
        let args = prepare_offset_face_args(
            SnapshotId(5012),
            &picks,
            false,
            OffsetDistanceType::Diameter,
        );
        assert_eq!(args["snapshotId"], json!(5012));
        assert_eq!(args["chainTangentFaces"], json!(false));
        assert_eq!(args["distanceType"], json!("Diameter"));

        let picked = args["pickedFaces"].as_array().expect("pickedFaces[]");
        assert_eq!(picked[0]["bodyId"], json!(body_id_wire(body())));
        assert_eq!(picked[0]["topoKey"], json!("f:22"));
        assert!(
            picked[0].get("elementId").is_none(),
            "the two rungs are mutually exclusive — the worker branches on the \
             PRESENCE of elementId"
        );
        assert_eq!(picked[1]["elementId"], json!("el_9c"));
        assert!(picked[1].get("topoKey").is_none());
        assert!(picked[1].get("bodyId").is_none());
    }

    /// Every distance type spells identically on the verb and in the op's own
    /// `distanceType` param — they are the SAME enumeration.
    #[test]
    fn args_distance_type_matches_the_params_spelling() {
        for t in [
            OffsetDistanceType::Offset,
            OffsetDistanceType::Total,
            OffsetDistanceType::Radius,
            OffsetDistanceType::Diameter,
        ] {
            let picks = [OffsetFacePick {
                body: Some(body()),
                address: FaceAddress::TopoKey("f:1"),
            }];
            let args = prepare_offset_face_args(SnapshotId(1), &picks, true, t);
            assert_eq!(args["distanceType"], serde_json::to_value(t).unwrap());
        }
    }

    fn accepted() -> Value {
        json!({
            "snapshotId": 5012,
            "targetBodyId": "body_00000000-0000-0000-0000-000000000070",
            "faces": [
                { "topoKey": "f:22", "picked": true,
                  "anchor": { "worldPoint": [1.0, 2.0, 30.0] },
                  "descriptor": { "surfaceType": "plane" } },
                { "topoKey": "f:23", "picked": false,
                  "anchor": { "worldPoint": [4.0, 2.0, 30.0] },
                  "descriptor": { "surfaceType": "plane" } }
            ],
            "oppositeFace": { "topoKey": "f:04",
                              "anchor": { "worldPoint": [1.0, 2.0, 0.0] },
                              "descriptor": { "surfaceType": "plane" } },
            "currentDims": { "radius": 5.0, "thickness": 10.0 },
            "refusal": null
        })
    }

    #[test]
    fn parses_an_accepted_closure_verbatim() {
        let dto = parse_prepare_offset_face(&accepted()).expect("accepted result");
        assert_eq!(dto.snapshot_id, 5012);
        assert_eq!(
            dto.target_body_id,
            "body_00000000-0000-0000-0000-000000000070"
        );
        assert_eq!(dto.faces.len(), 2);
        assert_eq!(dto.faces[0].topo_key, "f:22");
        assert!(dto.faces[0].picked, "the user's pick is flagged");
        assert!(
            !dto.faces[1].picked,
            "a face the tangent closure added is not"
        );
        assert_eq!(
            dto.faces[0].descriptor,
            Some(json!({ "surfaceType": "plane" })),
            "worker-owned evidence rides through verbatim"
        );
        let opposite = dto.opposite_face.expect("Total opposite candidate");
        assert_eq!(opposite.topo_key, "f:04");
        assert!(
            !opposite.picked,
            "SCHEMA emits no `picked` on the opposite face — it is never operative"
        );
        assert_eq!(dto.current_dims.radius, Some(5.0));
        assert_eq!(dto.current_dims.thickness, Some(10.0));
        assert!(dto.refusal.is_none());
    }

    /// A refusal is an ANSWER (`ok:true`), so it parses cleanly even though it
    /// carries no closure — the tool has to explain WHY it cannot offset.
    #[test]
    fn parses_a_refusal_without_a_closure() {
        let dto = parse_prepare_offset_face(&json!({
            "snapshotId": 5012,
            "targetBodyId": "",
            "faces": [],
            "currentDims": {},
            "refusal": { "code": "chainMismatch",
                         "message": "tangent faces would move too",
                         "faces": ["f:31"] }
        }))
        .expect("a refusal is a successful answer");
        let refusal = dto.refusal.expect("refusal");
        assert_eq!(refusal.code, "chainMismatch");
        assert_eq!(refusal.faces, vec!["f:31".to_string()]);
        assert!(dto.faces.is_empty());
        assert_eq!(dto.current_dims.radius, None);
    }

    /// A structurally broken result is a PROTOCOL break, never a default: this
    /// response is what the record FREEZES.
    #[test]
    fn rejects_a_malformed_result() {
        // No snapshot echo ⇒ nothing to compare the freeze against.
        assert!(parse_prepare_offset_face(&json!({ "targetBodyId": "body_1" })).is_err());
        // Accepted but bodyless ⇒ the op would name no body to modify.
        assert!(parse_prepare_offset_face(&json!({
            "snapshotId": 1, "targetBodyId": "", "faces": [{ "topoKey": "f:1" }]
        }))
        .is_err());
        // Accepted but empty ⇒ an operative set with nothing in it.
        assert!(parse_prepare_offset_face(&json!({
            "snapshotId": 1, "targetBodyId": "body_1", "faces": []
        }))
        .is_err());
        // A face entry with no topoKey has no evidence to promote.
        assert!(parse_prepare_offset_face(&json!({
            "snapshotId": 1, "targetBodyId": "body_1", "faces": [{ "picked": true }]
        }))
        .is_err());
        // A refusal with no code cannot be explained to anyone.
        assert!(parse_prepare_offset_face(&json!({
            "snapshotId": 1, "targetBodyId": "", "faces": [], "refusal": { "message": "no" }
        }))
        .is_err());
    }

    /// A non-finite `currentDims` reading is DROPPED, not surfaced: an absent seed
    /// makes the tool ask for a value, a `NaN` seed would render as one.
    #[test]
    fn drops_a_non_finite_current_dim() {
        let mut r = accepted();
        r["currentDims"] = json!({ "radius": "oops" });
        let dto = parse_prepare_offset_face(&r).expect("accepted");
        assert_eq!(dto.current_dims.radius, None);
        assert_eq!(dto.current_dims.thickness, None);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// ExtractPrismProfile (SCHEMA §7.8; Component Library WP-C)
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod extract_prism_profile_tests {
    use super::*;
    use crate::dto::PrismProfileAnswerDto;

    fn body() -> BodyId {
        BodyId(Uuid::from_u128(0xB0D1))
    }

    fn prism_result() -> Value {
        json!({
            "prism": {
                "axis": [0.0, 0.0, 1.0],
                "endCap": { "topoKey": "f:0" },
                "lengthMm": 500.0,
                "areaMm2": 380.3650459150638,
                "volumeRatio": 1.0,
                "outerEdgeCount": 4,
                "innerWireCount": 1
            },
            "written": true,
            "bytes": 4312,
            "codec": "brep",
            "format": 4,
            "sha256": "a".repeat(64),
            "refusal": Value::Null
        })
    }

    #[test]
    fn args_carry_the_fence_and_omit_the_optional_keys_when_unset() {
        let args = extract_prism_profile_args(SnapshotId(5012), body(), None, None);
        assert_eq!(args["snapshotId"], json!(5012));
        assert_eq!(args["bodyId"], json!(body_id_wire(body())));
        assert!(
            args.get("path").is_none(),
            "no path ⇒ ANALYSE only; an empty string would ask the worker to write to \"\""
        );
        assert!(args.get("axisHint").is_none());

        let args = extract_prism_profile_args(
            SnapshotId(5012),
            body(),
            Some("/tmp/p.brep"),
            Some([0.0, 1.0, 0.0]),
        );
        assert_eq!(args["path"], json!("/tmp/p.brep"));
        assert_eq!(args["axisHint"], json!([0.0, 1.0, 0.0]));
    }

    #[test]
    fn a_prism_answer_parses_with_its_bake() {
        let dto = parse_extract_prism_profile(&prism_result()).expect("prism");
        let PrismProfileAnswerDto::Prism(p) = dto else {
            panic!("expected a prism answer");
        };
        assert_eq!(p.axis, [0.0, 0.0, 1.0]);
        assert_eq!(p.end_cap_topo_key, "f:0");
        assert_eq!(p.length_mm, 500.0);
        assert_eq!(p.area_mm2, 380.3650459150638);
        assert_eq!(p.volume_ratio, 1.0);
        assert_eq!(p.outer_edge_count, 4);
        assert_eq!(p.inner_wire_count, 1);
        let bake = p.bake.expect("written:true ⇒ a bake");
        assert_eq!(bake.bytes, 4312);
        assert_eq!(bake.codec, "brep");
        assert_eq!(bake.format, 4);
        assert_eq!(bake.sha256, "a".repeat(64));
    }

    /// `path` omitted ⇒ measurements without a bake. The answer is still an
    /// answer; there is simply no digest to record.
    #[test]
    fn an_analyse_only_answer_has_no_bake() {
        let mut r = prism_result();
        r["written"] = json!(false);
        r["sha256"] = Value::Null;
        let PrismProfileAnswerDto::Prism(p) = parse_extract_prism_profile(&r).expect("prism")
        else {
            panic!("expected a prism answer");
        };
        assert!(p.bake.is_none());
    }

    #[test]
    fn a_refusal_is_an_answer_carrying_the_number_that_decided_it() {
        let r = json!({
            "prism": Value::Null,
            "written": false,
            "sha256": Value::Null,
            "refusal": {
                "code": "notAPrism",
                "message": "volume is 87% of endCapArea x length",
                "volumeRatio": 0.87
            }
        });
        let PrismProfileAnswerDto::Refused(refusal) =
            parse_extract_prism_profile(&r).expect("refusal")
        else {
            panic!("expected a refusal answer");
        };
        assert_eq!(refusal.code, "notAPrism");
        assert_eq!(refusal.volume_ratio, Some(0.87));
    }

    /// `prism` and `refusal` are mutually exclusive on the wire. Both, or
    /// neither, is a PROTOCOL break — not a state this parser will represent,
    /// because nothing downstream knows how to read it.
    #[test]
    fn both_or_neither_is_a_protocol_break() {
        let mut both = prism_result();
        both["refusal"] = json!({ "code": "notAPrism", "message": "x" });
        assert!(parse_extract_prism_profile(&both).is_err());

        let neither = json!({ "prism": Value::Null, "refusal": Value::Null, "written": false });
        assert!(parse_extract_prism_profile(&neither).is_err());
    }

    /// This response is FROZEN into a package, so a missing digest, area or
    /// length is refused rather than defaulted: a fabricated `sha256` would
    /// author a component whose geometry nobody can reproduce.
    #[test]
    fn a_malformed_prism_is_refused_never_defaulted() {
        for missing in ["sha256", "codec", "format", "bytes"] {
            let mut r = prism_result();
            r.as_object_mut().unwrap().remove(missing);
            assert!(
                parse_extract_prism_profile(&r).is_err(),
                "`{missing}` missing on a written bake must be refused"
            );
        }
        for missing in [
            "axis",
            "lengthMm",
            "areaMm2",
            "volumeRatio",
            "outerEdgeCount",
        ] {
            let mut r = prism_result();
            r["prism"].as_object_mut().unwrap().remove(missing);
            assert!(
                parse_extract_prism_profile(&r).is_err(),
                "`prism.{missing}` missing must be refused"
            );
        }
        let mut nan = prism_result();
        nan["prism"]["lengthMm"] = json!("500");
        assert!(parse_extract_prism_profile(&nan).is_err());

        let mut no_cap = prism_result();
        no_cap["prism"]["endCap"] = json!({ "topoKey": "" });
        assert!(parse_extract_prism_profile(&no_cap).is_err());
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Component-source blob path injection (Component Library WP-3.2)
// ─────────────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod component_blob_path_tests {
    use super::*;
    use onecad_core::document::record::{
        ComponentSourceRef, DetachComponentParams, FrozenPlacement, ImportSourceCodec,
        PlaceComponentParams,
    };
    use onecad_core::document::variables::Scalar;
    use onecad_core::ids::DocumentId;

    fn placement() -> FrozenPlacement {
        FrozenPlacement {
            translate: [Scalar::new(1.0), Scalar::new(2.0), Scalar::new(3.0)],
            rotate: Default::default(),
        }
    }

    fn embedded(sha: &str) -> ComponentSourceRef {
        ComponentSourceRef::Embedded {
            sha256: sha.to_string(),
            codec: ImportSourceCodec::Brep,
            brep_format: Some(4),
            extra: Default::default(),
        }
    }

    fn place(source: ComponentSourceRef) -> Operation {
        Operation::Known(KnownOperation::PlaceComponent(PlaceComponentParams {
            component_id: "acme.bracket".into(),
            component_version: "1.0.0".into(),
            component_revision: format!("sha256:{}", "0".repeat(64)),
            params: Default::default(),
            source,
            mate: None,
            placement: placement(),
            extra: Default::default(),
        }))
    }

    /// The bytes reach the worker as a FILE, exactly like `ImportStep`'s: the
    /// record carries only the content address, and Rust injects the path it
    /// materialized the blob to.
    #[test]
    fn a_materialized_component_blob_lowers_its_path_under_source() {
        let bytes = b"pretend brep bytes";
        let sha = crate::imports::sha256_hex(bytes);
        let mut ws = crate::imports::ImportWorkspace::new(DocumentId(Uuid::from_u128(0xB10B)));
        let written = ws
            .materialize(&sha, ImportSourceCodec::Brep, bytes)
            .expect("materialize");

        let op = place(embedded(&sha));
        let wire = preview_wire_op(&op, "op_1");
        assert_eq!(
            wire["params"]["source"]["path"],
            json!(written.to_string_lossy())
        );
        // …and the record's own fields are untouched: the path is wire-only, so
        // it must never displace the content address the planner hashes.
        assert_eq!(wire["params"]["source"]["sha256"], json!(sha));
        assert_eq!(wire["params"]["source"]["brepFormat"], json!(4));

        // The SAME rule for a detached component: it keeps replaying the blob.
        let detach = Operation::Known(KnownOperation::DetachComponent(DetachComponentParams {
            source: embedded(&sha),
            placement: placement(),
            extra: Default::default(),
        }));
        assert_eq!(
            preview_wire_op(&detach, "op_2")["params"]["source"]["path"],
            json!(written.to_string_lossy())
        );
    }

    /// An unmaterialized blob lowers an EMPTY path on purpose — the worker fails
    /// THAT step with a named `OP_FAILED` while every other feature in the
    /// document still regenerates (the `io::imports` blast-radius rule).
    #[test]
    fn an_unmaterialized_component_blob_lowers_an_empty_path() {
        let wire = preview_wire_op(&place(embedded(&"e".repeat(64))), "op_3");
        assert_eq!(wire["params"]["source"]["path"], json!(""));
    }

    fn profile(sha: &str, length_mm: f64) -> ComponentSourceRef {
        let mut params = std::collections::BTreeMap::new();
        params.insert(
            "length".to_string(),
            onecad_core::document::record::ComponentParamValue::Number(length_mm),
        );
        ComponentSourceRef::Profile {
            sha256: sha.to_string(),
            codec: ImportSourceCodec::Brep,
            brep_format: Some(4),
            params,
            extra: Default::default(),
        }
    }

    /// WP-C's `profile` (the fourth `source.kind`, third blob-backed) rides the SAME `blob_ref()` walk, so it gets the
    /// path injection for free — but "for free" is exactly what silently breaks,
    /// so it is pinned here. Without it the worker reads no face and every
    /// profile placement fails.
    #[test]
    fn a_materialized_profile_blob_lowers_its_path_under_source() {
        let bytes = b"pretend canonical face bytes";
        let sha = crate::imports::sha256_hex(bytes);
        let mut ws = crate::imports::ImportWorkspace::new(DocumentId(Uuid::from_u128(0xFACE)));
        let written = ws
            .materialize(&sha, ImportSourceCodec::Brep, bytes)
            .expect("materialize");

        let wire = preview_wire_op(&place(profile(&sha, 500.0)), "op_p1");
        assert_eq!(
            wire["params"]["source"]["path"],
            json!(written.to_string_lossy())
        );
        assert_eq!(wire["params"]["source"]["kind"], json!("profile"));
        assert_eq!(wire["params"]["source"]["sha256"], json!(sha));
        assert_eq!(wire["params"]["source"]["brepFormat"], json!(4));
        // The regen input the whole kind exists for reaches the worker verbatim.
        assert_eq!(wire["params"]["source"]["params"]["length"], json!(500.0));
    }

    #[test]
    fn an_unmaterialized_profile_blob_lowers_an_empty_path() {
        let wire = preview_wire_op(&place(profile(&"f".repeat(64), 500.0)), "op_p2");
        assert_eq!(wire["params"]["source"]["path"], json!(""));
    }

    /// **`source.path` is wire-only and MUST NOT enter the planner hash.** It is
    /// a per-process scratch location: the same document opened twice, or on two
    /// machines, materializes the same blob to different absolute paths. If the
    /// path were hashed, every reopen would compute a different
    /// `historyPrefixHash`, the `expectedBaseHash` fence would reject a plan that
    /// is in fact identical, and every profile placement would regen from zero
    /// forever.
    ///
    /// The hash is computed over the RECORD (which has no `path` field at all);
    /// this asserts the property end to end by materializing the blob between two
    /// hashes of the same record and checking the number did not move, while the
    /// wire form provably did gain the path.
    #[test]
    fn a_profile_records_hash_does_not_depend_on_the_injected_path() {
        use onecad_core::document::record::OperationRecord;
        use onecad_core::ids::RecordId;
        use onecad_core::regen::planner::history_prefix_hash;

        let bytes = b"hash-independence face bytes";
        let sha = crate::imports::sha256_hex(bytes);
        let record = OperationRecord::new(
            RecordId(Uuid::from_u128(0x9F17)),
            0,
            "Place Component",
            place(profile(&sha, 500.0)),
        );

        let before = history_prefix_hash(std::slice::from_ref(&record));
        assert_eq!(
            preview_wire_op(&record.op, "op_p3")["params"]["source"]["path"],
            json!(""),
            "precondition: the blob is not materialized yet"
        );

        let mut ws = crate::imports::ImportWorkspace::new(DocumentId(Uuid::from_u128(0x9F17)));
        let written = ws
            .materialize(&sha, ImportSourceCodec::Brep, bytes)
            .expect("materialize");
        assert_eq!(
            preview_wire_op(&record.op, "op_p3")["params"]["source"]["path"],
            json!(written.to_string_lossy()),
            "the wire form really did change"
        );

        assert_eq!(
            history_prefix_hash(std::slice::from_ref(&record)),
            before,
            "materializing the blob must not move the planner hash — `source.path` is \
             wire-only and per-process"
        );

        // And the LENGTH, which is a genuine regen input, must move it.
        let mut longer = record.clone();
        longer.op = place(profile(&sha, 300.0));
        assert_ne!(
            history_prefix_hash(std::slice::from_ref(&longer)),
            before,
            "`source.params.length` IS a regen input and must be covered by the hash"
        );
    }

    /// A generator source depends on no bytes, so nothing is injected — a `path`
    /// key there would be meaningless noise the worker would have to ignore.
    #[test]
    fn a_generator_source_gets_no_path() {
        let wire = preview_wire_op(
            &place(ComponentSourceRef::Generator {
                generator_id: "iso4762".into(),
                generator_version: 1,
                params: Default::default(),
                extra: Default::default(),
            }),
            "op_4",
        );
        assert!(wire["params"]["source"].get("path").is_none());
    }
}

/// SCHEMA §7.6 `ProjectToSketchPlane` (WP-P) — the request shape and the parse
/// refusals. Its own module because the verb's fixtures share a body / source
/// helper that nothing else here wants.
#[cfg(test)]
mod project_to_sketch_plane_tests {
    use super::*;

    fn wpp_body() -> BodyId {
        BodyId(Uuid::from_u128(0xB0D1))
    }

    fn wpp_sources<'a>(element: &'a str, kind: ProjectionSourceKind) -> Vec<ProjectionSource<'a>> {
        vec![ProjectionSource {
            body: wpp_body(),
            address: FaceAddress::ElementId(element),
            kind,
        }]
    }

    /// The request carries the plane VERBATIM and `sketchId` as an opaque echo:
    /// the worker's solver-lane sketch store can lag the document, so resolving
    /// the id to a basis there would express the answer in a stale frame.
    #[test]
    fn project_to_sketch_plane_args_send_the_plane_and_echo_the_sketch_id() {
        let plane = SketchPlane::xz();
        let sketch = SketchId(Uuid::from_u128(0x5C01));
        let args = project_to_sketch_plane_args(
            SnapshotId(5012),
            sketch,
            &plane,
            ProjectionMode::FaceOutline,
            &wpp_sources("el_a", ProjectionSourceKind::Face),
        );
        assert_eq!(args["snapshotId"], json!(5012));
        assert_eq!(args["sketchId"], json!(sketch.to_string()));
        assert_eq!(args["mode"], json!("faceOutline"));
        assert_eq!(
            args["plane"]["normal"],
            json!([plane.normal.x, plane.normal.y, plane.normal.z]),
            "the plane is INPUT and carried verbatim — the worker must not derive one"
        );
        assert_eq!(
            args["plane"]["xAxis"],
            json!([plane.x_axis.x, plane.x_axis.y, plane.x_axis.z])
        );
        assert_eq!(
            args["sources"][0]["bodyId"],
            json!(body_id_wire(wpp_body()))
        );
        assert_eq!(args["sources"][0]["elementId"], json!("el_a"));
        assert_eq!(args["sources"][0]["kind"], json!("face"));
        assert!(
            args["sources"][0].get("topoKey").is_none(),
            "the two addressing rungs are mutually exclusive on the wire"
        );
    }

    /// A face source's entities carry a RUNNING ordinal within that source's
    /// emission run — that pair is what re-associates a re-projection with the
    /// entity already committed from it.
    #[test]
    fn parse_project_to_sketch_plane_numbers_each_source_run() {
        let body = body_id_wire(wpp_body());
        let result = json!({
            "points": [{"ref": "p0", "at": [0.0, 0.0]}, {"ref": "p1", "at": [20.0, 0.0]}],
            "entities": [
                {"type": "Line", "p0Ref": "p0", "p1Ref": "p1",
                 "sourceRef": {"bodyId": body, "elementId": "el_a", "topoKey": ""},
                 "projectedHash": "9f2c4d1e77a0b355"},
                {"type": "Line", "p0Ref": "p1", "p1Ref": "p0",
                 "sourceRef": {"bodyId": body, "elementId": "el_a", "topoKey": ""},
                 "projectedHash": "0123456789abcdef"}
            ],
            "refusals": []
        });
        let parsed = parse_project_to_sketch_plane(
            &result,
            &wpp_sources("el_a", ProjectionSourceKind::Face),
        )
        .expect("a well-formed faceOutline response parses");
        assert_eq!(parsed.geometry.points.len(), 2);
        assert_eq!(parsed.geometry.entity_sources[0].source_ordinal, 0);
        assert_eq!(parsed.geometry.entity_sources[1].source_ordinal, 1);
        assert_eq!(
            parsed.geometry.entity_sources[0].source_kind,
            ElementKind::Face,
            "the KIND comes from the request; the wire sourceRef does not carry one"
        );
    }

    /// An `Ellipse` is a WP-P-only entity type — `ProjectFaceBoundary` never
    /// emits one — and its four scalars are carried verbatim.
    #[test]
    fn parse_project_to_sketch_plane_reads_an_ellipse() {
        let body = body_id_wire(wpp_body());
        let result = json!({
            "points": [{"ref": "p0", "at": [5.0, 5.0]}],
            "entities": [{
                "type": "Ellipse", "centerRef": "p0",
                "majorR": 10.0, "minorR": 7.5, "rotation": 0.25,
                "sourceRef": {"bodyId": body, "elementId": "el_a", "topoKey": ""},
                "projectedHash": "9f2c4d1e77a0b355"
            }],
            "refusals": []
        });
        let parsed = parse_project_to_sketch_plane(
            &result,
            &wpp_sources("el_a", ProjectionSourceKind::Edge),
        )
        .expect("an Ellipse parses");
        assert_eq!(
            parsed.geometry.entities[0],
            ProjectedEntity::Ellipse {
                center: 0,
                major_r: 10.0,
                minor_r: 7.5,
                rotation: 0.25
            }
        );
    }

    /// A refusal is an ANSWER, per source, on an `ok:true` response — one dead
    /// pick must not void the rest of the batch.
    #[test]
    fn parse_project_to_sketch_plane_keeps_entities_and_refusals_together() {
        let body = body_id_wire(wpp_body());
        let result = json!({
            "points": [{"ref": "p0", "at": [0.0, 0.0]}, {"ref": "p1", "at": [1.0, 0.0]}],
            "entities": [{
                "type": "Line", "p0Ref": "p0", "p1Ref": "p1",
                "sourceRef": {"bodyId": body, "elementId": "el_a", "topoKey": ""},
                "projectedHash": "9f2c4d1e77a0b355"
            }],
            "refusals": [{
                "bodyId": body, "elementId": "el_b", "topoKey": "",
                "code": "trimmedTiltedArc", "message": "no angular extent"
            }]
        });
        let mut sources = wpp_sources("el_a", ProjectionSourceKind::Edge);
        sources.push(ProjectionSource {
            body: wpp_body(),
            address: FaceAddress::ElementId("el_b"),
            kind: ProjectionSourceKind::Edge,
        });
        let parsed = parse_project_to_sketch_plane(&result, &sources).expect("batch parses");
        assert_eq!(parsed.geometry.entities.len(), 1);
        assert_eq!(parsed.refusals.len(), 1);
        assert_eq!(parsed.refusals[0].code, "trimmedTiltedArc");
        assert_eq!(parsed.refusals[0].element_id, "el_b");
    }

    /// A curve with no `projectedHash` is a PROTOCOL break, never a default: it
    /// would install a staleness baseline the check can never match.
    #[test]
    fn a_curve_without_a_projected_hash_is_a_protocol_error() {
        let body = body_id_wire(wpp_body());
        let result = json!({
            "points": [{"ref": "p0", "at": [0.0, 0.0]}, {"ref": "p1", "at": [1.0, 0.0]}],
            "entities": [{
                "type": "Line", "p0Ref": "p0", "p1Ref": "p1",
                "sourceRef": {"bodyId": body, "elementId": "el_a", "topoKey": ""}
            }],
            "refusals": []
        });
        let err = parse_project_to_sketch_plane(
            &result,
            &wpp_sources("el_a", ProjectionSourceKind::Edge),
        )
        .expect_err("a missing projectedHash must be loud");
        assert!(err.contains("projectedHash"), "got {err}");
    }

    /// An echoed `sourceRef` naming a source we never sent means the answer is
    /// not about our picks — refused rather than defaulted.
    #[test]
    fn an_unrequested_source_ref_is_a_protocol_error() {
        let body = body_id_wire(wpp_body());
        let result = json!({
            "points": [{"ref": "p0", "at": [0.0, 0.0]}, {"ref": "p1", "at": [1.0, 0.0]}],
            "entities": [{
                "type": "Line", "p0Ref": "p0", "p1Ref": "p1",
                "sourceRef": {"bodyId": body, "elementId": "el_ZZZ", "topoKey": ""},
                "projectedHash": "9f2c4d1e77a0b355"
            }],
            "refusals": []
        });
        let err = parse_project_to_sketch_plane(
            &result,
            &wpp_sources("el_a", ProjectionSourceKind::Edge),
        )
        .expect_err("an unrequested sourceRef must be loud");
        assert!(
            err.contains("not one of the requested sources"),
            "got {err}"
        );
    }

    /// A `p<N>` ref out of range is a protocol break, not a dropped curve: a
    /// silently missing boundary line fails as an open profile far from the cause.
    #[test]
    fn an_out_of_range_point_ref_is_a_protocol_error() {
        let body = body_id_wire(wpp_body());
        let result = json!({
            "points": [{"ref": "p0", "at": [0.0, 0.0]}],
            "entities": [{
                "type": "Line", "p0Ref": "p0", "p1Ref": "p9",
                "sourceRef": {"bodyId": body, "elementId": "el_a", "topoKey": ""},
                "projectedHash": "9f2c4d1e77a0b355"
            }],
            "refusals": []
        });
        assert!(parse_project_to_sketch_plane(
            &result,
            &wpp_sources("el_a", ProjectionSourceKind::Edge)
        )
        .is_err());
    }

    /// WP-P F13: an ABSENT array field is an empty list, but a field that is
    /// present in some other shape is a protocol break. Reading zero entities out
    /// of `"entities": {}` would commit an empty projection as if the kernel had
    /// answered it, and the `projectedHash` baseline would never be written.
    #[test]
    fn a_non_array_points_entities_or_refusals_field_is_a_protocol_error() {
        let sources = || wpp_sources("el_a", ProjectionSourceKind::Edge);
        // Absent is fine: an empty answer with nothing refused.
        let parsed = parse_project_to_sketch_plane(&json!({}), &sources())
            .expect("an omitted array field is an empty list");
        assert!(parsed.geometry.points.is_empty() && parsed.refusals.is_empty());

        for (field, value) in [
            ("points", json!({})),
            ("points", json!(null)),
            ("entities", json!("nope")),
            ("refusals", json!(3)),
        ] {
            let mut result = json!({});
            result[field] = value.clone();
            let err = parse_project_to_sketch_plane(&result, &sources())
                .expect_err("a non-array array field must not parse");
            assert!(
                err.contains(field) && err.contains("must be an array"),
                "{field} = {value} produced the wrong error: {err}"
            );
        }
    }

    /// WP-P F14: `projectedHash` is the staleness baseline, compared for equality
    /// forever after, so a hash in any other shape is refused rather than stored.
    #[test]
    fn a_malformed_projected_hash_is_refused() {
        let body = body_id_wire(wpp_body());
        let with_hash = |hash: Value| {
            json!({
                "points": [{"ref": "p0", "at": [0.0, 0.0]}, {"ref": "p1", "at": [1.0, 0.0]}],
                "entities": [{
                    "type": "Line", "p0Ref": "p0", "p1Ref": "p1",
                    "sourceRef": {"bodyId": body, "elementId": "el_a", "topoKey": ""},
                    "projectedHash": hash
                }],
                "refusals": []
            })
        };
        let sources = || wpp_sources("el_a", ProjectionSourceKind::Edge);
        assert!(
            parse_project_to_sketch_plane(&with_hash(json!("9f2c4d1e77a0b355")), &sources())
                .is_ok(),
            "16 lowercase hex chars is the contract"
        );
        for bad in [
            json!("9F2C4D1E77A0B355"),  // upper case
            json!("9f2c4d1e77a0b35"),   // 15 chars
            json!("9f2c4d1e77a0b3555"), // 17 chars
            json!("9f2c4d1e77a0b35z"),  // not hex
            json!(""),                  // empty
        ] {
            let err = parse_project_to_sketch_plane(&with_hash(bad.clone()), &sources())
                .expect_err("a malformed projectedHash must not parse");
            assert!(
                err.contains("projectedHash"),
                "{bad} produced the wrong error: {err}"
            );
        }
    }

    /// An unknown `mode` token is refused at the command boundary, never
    /// defaulted to `edges` — a typo must not project the wrong thing.
    #[test]
    fn an_unknown_projection_mode_does_not_parse() {
        assert_eq!(ProjectionMode::parse("edges"), Some(ProjectionMode::Edges));
        assert_eq!(
            ProjectionMode::parse("faceOutline"),
            Some(ProjectionMode::FaceOutline)
        );
        assert_eq!(ProjectionMode::parse("FaceOutline"), None);
        assert_eq!(ProjectionMode::parse(""), None);
    }
}
