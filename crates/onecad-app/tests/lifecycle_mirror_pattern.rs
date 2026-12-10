//! Real-worker LIFECYCLE coverage for MirrorBody and V2 Linear/CircularPattern,
//! fused and unfused, driven through the app's [`DocumentRuntime`].
//!
//! `breadth_ops.rs` pins each op's first build; this suite walks one record through
//! its whole life against the real OCCT worker:
//!
//! 1. dimensioned sketch → extrude → op, checked against an INDEPENDENT analytic
//!    oracle (volume + axis-aligned bbox of every head body, and the exact head
//!    body set, which is the instance count);
//! 2. an upstream edit (sketch dimension or extrude depth) — the op must follow and
//!    match the recomputed oracle;
//! 3. an edit of the op's own parameters;
//! 4. Undo → Redo, each regenerated and re-measured;
//! 5. save → close the worker → fresh worker + reopen → the same oracle, with no
//!    NeedsRepair and no failed step in the history;
//! 6. one deliberately invalid parameter → a named refusal, with the prior body
//!    intact, then Undo back to the clean result.
//!
//! Every oracle is platform-stable: volumes and bboxes of planar boxes and their
//! rigid images, computed here from the authored dimensions — never raw
//! face/edge/vertex counts of a Boolean result.
//!
//! Gated on `ONECAD_WORKER_PATH` (else dev-tree fallback); a missing binary skips
//! cleanly unless `ONECAD_REQUIRE_WORKER=1`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use onecad_core::document::body::split_child_uuid;
use onecad_core::document::record::{
    BooleanMode, CircularPatternParams, ExtrudeMode, ExtrudeParams, KnownOperation,
    LinearPatternParams, MirrorBodyParams, Operation, OperationRecord, PlaneKind, SketchOpParams,
    SketchPlaneRef,
};
use onecad_core::document::refs::SketchRegionRef;
use onecad_core::document::variables::Scalar;
use onecad_core::edit::EditCommand;
use onecad_core::ids::{BodyId, ConstraintId, EntityId, RecordId, RegionId, SketchId};
use onecad_core::io::container::SaveMeta;
use onecad_core::math::{Vec2, Vec3};
use onecad_core::regen::{CancelToken, GeometryEngine, Lod, Outcome, RegenRequest};
use onecad_core::sketch::{Constraint, CurvePosition, Sketch, SketchEntity, WorldPlane};

use onecad_app::document_runtime::{DocumentRuntime, RegenReport};
use onecad_app::dto::FeatureStatus;
use onecad_app::worker::manager::SupervisorConfig;
use onecad_app::worker::wire::sketch_wire;
use onecad_app::worker::{resolve_worker_path, MeshProvider, SolverEngine, WorkerManager};

use onecad_protocol::mesh::{f32_le, u32_le, validate_mesh_blob, MeshHeaderView};

const SKETCH: u128 = 0xD00;
const EXTRUDE: u128 = 0xD01;
const OP: u128 = 0xD02;
/// Timeline steps: 0 sketch, 1 extrude, 2 the op under test.
const STEP_SKETCH: usize = 0;
const STEP_EXTRUDE: usize = 1;
const STEP_OP: usize = 2;

/// Planar boxes and their rigid images mesh exactly; the only error is f32
/// vertex rounding, far below these bounds (precedent: `breadth_ops.rs`).
const VOLUME_TOL: f64 = 1.0;
const BBOX_TOL: f64 = 1e-3;

// ─────────────────────────────────────────────────────────────────────────────
// Worker + runtime harness (mirrors breadth_ops.rs)
// ─────────────────────────────────────────────────────────────────────────────

fn real_worker() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ONECAD_WORKER_PATH") {
        let path = PathBuf::from(&p);
        assert!(path.is_file(), "ONECAD_WORKER_PATH={p:?} has no worker");
        return Some(path);
    }
    if let Some(path) = resolve_worker_path() {
        return Some(path);
    }
    assert!(
        std::env::var("ONECAD_REQUIRE_WORKER").as_deref() != Ok("1"),
        "ONECAD_REQUIRE_WORKER=1 but no worker binary resolved"
    );
    None
}

async fn spawn_worker(bin: &Path) -> WorkerManager {
    let wm = WorkerManager::spawn(SupervisorConfig::production(bin.to_path_buf()));
    assert!(wm.wait_ready(Duration::from_secs(10)).await, "worker ready");
    wm
}

fn engines(
    wm: &WorkerManager,
) -> (
    Arc<dyn GeometryEngine>,
    Arc<dyn MeshProvider>,
    Arc<dyn SolverEngine>,
) {
    (
        Arc::new(wm.clone()),
        Arc::new(wm.clone()),
        Arc::new(wm.clone()),
    )
}

fn rid(value: u128) -> RecordId {
    RecordId(Uuid::from_u128(value))
}

fn source_body() -> BodyId {
    BodyId(Uuid::from_u128(EXTRUDE))
}

fn op_body() -> BodyId {
    BodyId(Uuid::from_u128(OP))
}

fn child(k: usize) -> BodyId {
    BodyId(split_child_uuid(Uuid::from_u128(OP), k))
}

/// A CLEAN replay (first build, undo/redo, reopen): no `editedFrom` claim.
async fn clean_regen(rt: &mut DocumentRuntime) -> RegenReport {
    rt.run_regen(RegenRequest::RevertToEnd { from: 0 }, CancelToken::new())
        .await
}

/// The EDIT lane: a content edit landed at step `from` (SCHEMA §7.2 `editedFrom`).
async fn regen_from(rt: &mut DocumentRuntime, from: usize) -> RegenReport {
    rt.run_regen(RegenRequest::ToEnd { from }, CancelToken::new())
        .await
}

fn save_meta() -> SaveMeta {
    SaveMeta {
        app_version: "lifecycle-mirror-pattern".into(),
        occt_fingerprint: None,
        created: "2026-12-10T00:00:00Z".into(),
        modified: "2026-12-10T00:00:00Z".into(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Sketch + op records
// ─────────────────────────────────────────────────────────────────────────────

/// Sketch x maps to world +Y and sketch y to world −X on this plane, so a
/// `w × h` rectangle at the sketch origin extrudes to world
/// `x ∈ [−h, 0], y ∈ [0, w], z ∈ [0, depth]` (see [`Aabb::source`]).
fn xy_plane_ref() -> SketchPlaneRef {
    SketchPlaneRef {
        kind: PlaneKind::Xy,
        origin: Vec3::new_unchecked(0.0, 0.0, 0.0),
        x_axis: Vec3::new_unchecked(0.0, 1.0, 0.0),
        y_axis: Vec3::new_unchecked(-1.0, 0.0, 0.0),
        normal: Vec3::new_unchecked(0.0, 0.0, 1.0),
        extra: Default::default(),
    }
}

fn rect_points(sk: &mut Sketch, w: f64, h: f64) -> [EntityId; 8] {
    let e = |n: u128| EntityId(Uuid::from_u128(0x1000 + n));
    let corners = [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)];
    let ids = [e(0), e(1), e(2), e(3), e(4), e(5), e(6), e(7)];
    for (k, id) in ids.iter().enumerate() {
        // Side k runs from corner k to corner k+1: points 2k (start), 2k+1 (end).
        let (x, y) = corners[(k / 2 + k % 2) % 4];
        sk.add_entity(SketchEntity::point(
            *id,
            Vec2::new_unchecked(x, y),
            false,
            false,
        ))
        .unwrap();
    }
    for side in 0..4u128 {
        let i = side as usize * 2;
        sk.add_entity(SketchEntity::line(
            e(0x10 + side),
            ids[i],
            ids[i + 1],
            false,
        ))
        .unwrap();
    }
    ids
}

/// A fully dimensioned `w × h` rectangle: the dimensions are what an upstream
/// sketch edit changes, with the points moved consistently.
fn rect_sketch(w: f64, h: f64) -> Sketch {
    let c = |n: u128| ConstraintId(Uuid::from_u128(0x1040 + n));
    let l = |n: u128| EntityId(Uuid::from_u128(0x1010 + n));
    let any = CurvePosition::Arbitrary;
    let mut sk = Sketch::on_world_plane(SketchId(Uuid::from_u128(0xD)), "Rect", WorldPlane::XY);
    let p = rect_points(&mut sk, w, h);
    for (n, (a, b)) in [(p[1], p[2]), (p[3], p[4]), (p[5], p[6]), (p[7], p[0])]
        .into_iter()
        .enumerate()
    {
        sk.add_constraint(Constraint::Coincident {
            id: c(1 + n as u128),
            point1: a,
            point2: b,
            point1_position: any,
            point2_position: any,
        })
        .unwrap();
    }
    for (n, line, horizontal) in [(5, 0, true), (6, 2, true), (7, 1, false), (8, 3, false)] {
        let constraint = if horizontal {
            Constraint::Horizontal {
                id: c(n),
                line: l(line),
            }
        } else {
            Constraint::Vertical {
                id: c(n),
                line: l(line),
            }
        };
        sk.add_constraint(constraint).unwrap();
    }
    let fixed = Constraint::Fixed {
        id: c(9),
        point: p[0],
        point_position: any,
        at: Vec2::new_unchecked(0.0, 0.0),
    };
    sk.add_constraint(fixed).unwrap();
    sk.add_constraint(Constraint::HorizontalDistance {
        id: c(10),
        point1: p[0],
        point1_position: any,
        point2: p[1],
        point2_position: any,
        value: Scalar::new(w),
    })
    .unwrap();
    sk.add_constraint(Constraint::VerticalDistance {
        id: c(11),
        point1: p[2],
        point1_position: any,
        point2: p[3],
        point2_position: any,
        value: Scalar::new(h),
    })
    .unwrap();
    sk
}

fn sketch_op(w: f64, h: f64) -> Operation {
    let sk = rect_sketch(w, h);
    let (_plane, entities, constraints) = sketch_wire(&sk);
    Operation::Known(KnownOperation::Sketch(SketchOpParams {
        sketch: sk.id,
        plane: xy_plane_ref(),
        entities: entities.as_array().cloned().unwrap_or_default(),
        constraints: constraints.as_array().cloned().unwrap_or_default(),
        host_face: None,
        extra: Default::default(),
    }))
}

fn extrude_op(depth: f64) -> Operation {
    Operation::Known(KnownOperation::Extrude(ExtrudeParams {
        profile: Some(SketchRegionRef {
            sketch: SketchId(Uuid::from_u128(0xD)),
            region: RegionId::new(""), // first-region fallback: one region only
            region_identity_version: None,
            region_anchor: None,
            extra: Default::default(),
        }),
        distance: Scalar::new(depth),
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
}

fn mirror_op(point_x: f64, normal: [f64; 3], fuse: bool) -> Operation {
    Operation::Known(KnownOperation::MirrorBody(MirrorBodyParams {
        source_body: Some(source_body()),
        plane_point: Vec3::new_unchecked(point_x, 0.0, 0.0),
        plane_normal: Vec3::new_unchecked(normal[0], normal[1], normal[2]),
        fuse_with_original: fuse,
        extra: Default::default(),
    }))
}

/// A V2 linear pattern along world +Y.
fn linear_op(spacing: f64, count: u32, fuse: bool) -> Operation {
    Operation::Known(KnownOperation::LinearPattern(LinearPatternParams {
        source_body: Some(source_body()),
        direction: Vec3::new_unchecked(0.0, 1.0, 0.0),
        spacing: Scalar::new(spacing),
        count,
        fuse_result: fuse,
        result_policy_version: Some(2),
        extra: Default::default(),
    }))
}

/// A V2 circular pattern about a world-Z axis through `(ox, oy)`.
fn circular_op(ox: f64, oy: f64, angle_deg: f64, count: u32, fuse: bool) -> Operation {
    Operation::Known(KnownOperation::CircularPattern(CircularPatternParams {
        source_body: Some(source_body()),
        axis_origin: Vec3::new_unchecked(ox, oy, 0.0),
        axis_direction: Vec3::new_unchecked(0.0, 0.0, 1.0),
        angle_deg: Scalar::new(angle_deg),
        count,
        fuse_result: fuse,
        result_policy_version: Some(2),
        extra: Default::default(),
    }))
}

// ─────────────────────────────────────────────────────────────────────────────
// Analytic oracle
// ─────────────────────────────────────────────────────────────────────────────

/// An axis-aligned box. Every body in this suite is a box, a rigid image of one,
/// or a union of those, so its bbox is computed exactly from the authored
/// dimensions, independently of the worker.
#[derive(Debug, Clone, Copy)]
struct Aabb {
    min: [f64; 3],
    max: [f64; 3],
}

impl Aabb {
    /// The extruded `w × h × depth` source (see [`xy_plane_ref`]).
    fn source(w: f64, h: f64, depth: f64) -> Self {
        Self {
            min: [-h, 0.0, 0.0],
            max: [0.0, w, depth],
        }
    }

    fn translated_y(self, dy: f64) -> Self {
        Self {
            min: [self.min[0], self.min[1] + dy, self.min[2]],
            max: [self.max[0], self.max[1] + dy, self.max[2]],
        }
    }

    /// Reflection across the plane `x = px`.
    fn mirrored_x(self, px: f64) -> Self {
        Self {
            min: [2.0 * px - self.max[0], self.min[1], self.min[2]],
            max: [2.0 * px - self.min[0], self.max[1], self.max[2]],
        }
    }

    /// Bbox of this box rotated `deg` about the world-Z axis through `(ox, oy)`:
    /// the bbox of its four rotated plan corners.
    fn rotated_z(self, ox: f64, oy: f64, deg: f64) -> Self {
        let (s, c) = deg.to_radians().sin_cos();
        let mut out = Self {
            min: [f64::INFINITY, f64::INFINITY, self.min[2]],
            max: [f64::NEG_INFINITY, f64::NEG_INFINITY, self.max[2]],
        };
        for x in [self.min[0], self.max[0]] {
            for y in [self.min[1], self.max[1]] {
                let (dx, dy) = (x - ox, y - oy);
                let (rx, ry) = (ox + c * dx - s * dy, oy + s * dx + c * dy);
                out.min = [out.min[0].min(rx), out.min[1].min(ry), out.min[2]];
                out.max = [out.max[0].max(rx), out.max[1].max(ry), out.max[2]];
            }
        }
        out
    }

    fn union(self, other: Self) -> Self {
        let mut out = self;
        for i in 0..3 {
            out.min[i] = out.min[i].min(other.min[i]);
            out.max[i] = out.max[i].max(other.max[i]);
        }
        out
    }
}

/// One head body's expected volume and bbox.
#[derive(Debug, Clone, Copy)]
struct Expect {
    body: BodyId,
    volume: f64,
    bbox: Aabb,
}

const SEC_POSITIONS: u32 = 1;
const SEC_INDICES: u32 = 3;

fn vertex(blob: &[u8], base: usize, i: usize) -> [f64; 3] {
    let o = base + i * 12;
    [
        f32_le(blob, o) as f64,
        f32_le(blob, o + 4) as f64,
        f32_le(blob, o + 8) as f64,
    ]
}

/// Divergence-theorem volume of the closed MESH1 triangle soup.
fn mesh_volume(view: &MeshHeaderView, blob: &[u8]) -> f64 {
    let pbase = view.section(SEC_POSITIONS).expect("POSITIONS").offset as usize;
    let ibase = view.section(SEC_INDICES).expect("INDICES").offset as usize;
    let mut vol6 = 0.0f64;
    for t in 0..view.triangle_count as usize {
        let o = ibase + t * 12;
        let a = vertex(blob, pbase, u32_le(blob, o) as usize);
        let b = vertex(blob, pbase, u32_le(blob, o + 4) as usize);
        let c = vertex(blob, pbase, u32_le(blob, o + 8) as usize);
        vol6 += a[0] * (b[1] * c[2] - b[2] * c[1])
            + a[1] * (b[2] * c[0] - b[0] * c[2])
            + a[2] * (b[0] * c[1] - b[1] * c[0]);
    }
    (vol6 / 6.0).abs()
}

/// Asserts the head holds EXACTLY `expected`'s bodies (the instance count), and
/// that each body's mesh matches its analytic volume and bbox.
async fn assert_head(rt: &mut DocumentRuntime, expected: &[Expect], label: &str) {
    let head: BTreeSet<BodyId> = rt.head_body_ids().into_iter().collect();
    let want: BTreeSet<BodyId> = expected.iter().map(|e| e.body).collect();
    assert_eq!(head, want, "{label}: head body set");
    for e in expected {
        let blob = rt
            .get_mesh(e.body, Lod::Coarse, None)
            .await
            .unwrap_or_else(|| panic!("{label}: mesh of {} unavailable", e.body));
        let view = validate_mesh_blob(&blob).expect("MESH1 validates");
        let volume = mesh_volume(&view, &blob);
        assert!(
            (volume - e.volume).abs() < VOLUME_TOL,
            "{label}: {} volume {volume}, analytic {}",
            e.body,
            e.volume
        );
        for i in 0..3 {
            let (lo, hi) = (f64::from(view.bbox_min[i]), f64::from(view.bbox_max[i]));
            assert!(
                (lo - e.bbox.min[i]).abs() < BBOX_TOL && (hi - e.bbox.max[i]).abs() < BBOX_TOL,
                "{label}: {} bbox axis {i} [{lo}, {hi}], analytic {:?}",
                e.body,
                e.bbox
            );
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Lifecycle steps
// ─────────────────────────────────────────────────────────────────────────────

fn assert_clean(rt: &DocumentRuntime, report: &RegenReport, label: &str) {
    assert!(
        matches!(report.outcome, Outcome::Published(_)),
        "{label}: expected Published, got {:?}",
        report.outcome
    );
    assert!(
        report.needs_repair.is_empty(),
        "{label}: {:?}",
        report.needs_repair
    );
    assert!(
        report.failed_steps.is_empty(),
        "{label}: {:?}",
        report.failed_steps
    );
    for record in [SKETCH, EXTRUDE, OP] {
        let row = rt
            .projection()
            .features
            .into_iter()
            .find(|f| f.id == rid(record).to_string())
            .unwrap_or_else(|| panic!("{label}: no feature row {record:#x}"));
        assert_eq!(
            row.status,
            FeatureStatus::Ok,
            "{label}: {} {:?}",
            row.op_type,
            row.diagnostics
        );
    }
}

/// Builds the dimensioned sketch, its extrude and the op under test.
async fn build(rt: &mut DocumentRuntime, w: f64, h: f64, depth: f64, op: Operation) {
    for (id, name, operation) in [
        (SKETCH, "Sketch", sketch_op(w, h)),
        (EXTRUDE, "Extrude", extrude_op(depth)),
        (OP, "Op", op),
    ] {
        rt.apply(EditCommand::AddOperation {
            record: OperationRecord::new(rid(id), 0, name, operation),
            at_cursor: true,
        })
        .expect("AddOperation");
    }
    let report = clean_regen(rt).await;
    assert_clean(rt, &report, "first build");
}

/// Replaces `record`'s params and regenerates on the edit lane from `step`.
async fn edit(rt: &mut DocumentRuntime, record: u128, step: usize, op: Operation) -> RegenReport {
    rt.apply(EditCommand::UpdateOperationParams {
        record: rid(record),
        op,
    })
    .expect("UpdateOperationParams");
    regen_from(rt, step).await
}

/// Undo restores `before`, Redo restores `after`, each through a real regen.
async fn undo_redo(rt: &mut DocumentRuntime, before: &[Expect], after: &[Expect]) {
    rt.undo().expect("undo the op edit");
    let report = clean_regen(rt).await;
    assert_clean(rt, &report, "undo");
    assert_head(rt, before, "undo").await;
    rt.redo().expect("redo is legal").expect("redo the op edit");
    let report = clean_regen(rt).await;
    assert_clean(rt, &report, "redo");
    assert_head(rt, after, "redo").await;
}

/// Saves, closes the worker, then reopens on a FRESH worker process so no cache
/// can stand in for the persisted history.
async fn save_reopen(
    mut rt: DocumentRuntime,
    wm: WorkerManager,
    bin: &Path,
    dir: &Path,
) -> (DocumentRuntime, WorkerManager) {
    let path = dir.join("lifecycle.onecad");
    rt.save(&path, save_meta()).expect("save");
    drop(rt);
    wm.shutdown().await;
    let cold = spawn_worker(bin).await;
    let (geometry, meshes, solver) = engines(&cold);
    let mut reopened = DocumentRuntime::open(&path, geometry, meshes, solver).expect("reopen");
    let report = clean_regen(&mut reopened).await;
    assert_clean(&reopened, &report, "reopen");
    (reopened, cold)
}

fn assert_policy_v2(rt: &DocumentRuntime) {
    let params = rt
        .operation_params(rid(OP))
        .expect("pattern params persist");
    assert_eq!(
        params.get("resultPolicyVersion"),
        Some(&serde_json::json!(2))
    );
}

/// The op's step failed with `code` (top-level or diagnostic) and the prior
/// valid prefix stayed published.
fn assert_refused(report: &RegenReport, code: &str, message: &str) {
    eprintln!(
        "refusal report: failed={:?} diagnostics={:?}",
        report.failed_steps, report.diagnostics
    );
    assert!(
        matches!(report.outcome, Outcome::Published(_)),
        "a refused op keeps the valid prefix published, got {:?}",
        report.outcome
    );
    let failed = report
        .failed_steps
        .iter()
        .find(|f| f.record_id == rid(OP).to_string())
        .unwrap_or_else(|| panic!("op step must fail: {:?}", report.failed_steps));
    if code.ends_with("_DISJOINT_RESULT") {
        // SCHEMA §7.2: a disjoint fused result is a publication refusal. The
        // top-level code stays the §8 `OP_FAILED`; the name rides a step
        // diagnostic with the publication stage, reason and shape evidence.
        let diag = failed
            .diagnostics
            .iter()
            .find(|d| d.code == code)
            .unwrap_or_else(|| panic!("step diagnostic {code}: {failed:?}"));
        assert_eq!(diag.stage.as_deref(), Some("publication"), "{diag:?}");
        assert_eq!(
            diag.reason_code.as_deref(),
            Some("PUBLICATION_TOO_MANY_SOLIDS"),
            "{diag:?}"
        );
        assert!(
            diag.evidence.as_ref().is_some_and(|e| e.is_object()),
            "publication evidence: {diag:?}"
        );
    } else {
        // Validation refusals fail before any build: the only diagnostic is the
        // build-stage placeholder the plan executor attaches to a step failure
        // that carries none (`fail_diagnostic`), with no reason or evidence.
        assert_eq!(code, "OP_FAILED", "unexpected refusal code under test");
        match failed.diagnostics.as_slice() {
            [d] => {
                assert_eq!(d.code, "OP_FAILED", "{d:?}");
                assert_eq!(d.stage.as_deref(), Some("build"), "{d:?}");
                assert!(d.reason_code.is_none() && d.evidence.is_none(), "{d:?}");
            }
            other => panic!("one build-stage diagnostic expected: {other:?}"),
        }
    }
    assert!(
        failed.message.contains(message),
        "refusal message: {}",
        failed.message
    );
}

/// Applies an invalid op edit, requires the named refusal with only the intact
/// source at the head, then undoes back to the clean `restored` result.
async fn refuse_and_restore(
    rt: &mut DocumentRuntime,
    bad: Operation,
    (code, message): (&str, &str),
    source: Expect,
    restored: &[Expect],
) {
    let report = edit(rt, OP, STEP_OP, bad).await;
    assert_refused(&report, code, message);
    assert_head(rt, &[source], "refused op leaves the source intact").await;
    rt.undo().expect("undo the invalid edit");
    let report = clean_regen(rt).await;
    assert_clean(rt, &report, "undo invalid edit");
    assert_head(rt, restored, "undo invalid edit").await;
}

fn boxed(body: BodyId, bbox: Aabb) -> Expect {
    let volume = (0..3).map(|i| bbox.max[i] - bbox.min[i]).product();
    Expect { body, volume, bbox }
}

// ─────────────────────────────────────────────────────────────────────────────
// MirrorBody
// ─────────────────────────────────────────────────────────────────────────────

/// Unfused: the mirror image alone is minted as `body_<opId>`; the source stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mirror_unfused_lifecycle() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary");
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let wm = spawn_worker(&bin).await;
    let (g, m, s) = engines(&wm);
    let mut rt = DocumentRuntime::new_blank(g, m, s);
    let expect = |w: f64, px: f64| {
        let src = Aabb::source(w, 20.0, 10.0);
        [
            boxed(source_body(), src),
            boxed(op_body(), src.mirrored_x(px)),
        ]
    };
    build(
        &mut rt,
        30.0,
        20.0,
        10.0,
        mirror_op(0.0, [1.0, 0.0, 0.0], false),
    )
    .await;
    assert_head(&mut rt, &expect(30.0, 0.0), "mirror x=0").await;

    // Upstream SKETCH dimension: width 30 → 40 (world Y extent).
    let report = edit(&mut rt, SKETCH, STEP_SKETCH, sketch_op(40.0, 20.0)).await;
    assert_clean(&rt, &report, "sketch width edit");
    assert_head(&mut rt, &expect(40.0, 0.0), "mirror follows sketch width").await;

    // Own parameter: move the plane to x = 5 ⇒ image x ∈ [10, 30].
    let report = edit(&mut rt, OP, STEP_OP, mirror_op(5.0, [1.0, 0.0, 0.0], false)).await;
    assert_clean(&rt, &report, "plane edit");
    assert_head(&mut rt, &expect(40.0, 5.0), "mirror x=5").await;
    undo_redo(&mut rt, &expect(40.0, 0.0), &expect(40.0, 5.0)).await;

    let (mut rt, wm) = save_reopen(rt, wm, &bin, dir.path()).await;
    assert_head(&mut rt, &expect(40.0, 5.0), "reopen").await;

    // A zero plane normal defines no plane.
    let bad = mirror_op(5.0, [0.0, 0.0, 0.0], false);
    let source = expect(40.0, 5.0)[0];
    let refusal = ("OP_FAILED", "plane normal is zero");
    refuse_and_restore(&mut rt, bad, refusal, source, &expect(40.0, 5.0)).await;
    wm.shutdown().await;
}

/// Fused: source ∪ image is minted as `body_<opId>`; the source stays. The plane
/// cuts THROUGH the source so the two overlap (a volume, not a face contact).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mirror_fused_lifecycle() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary");
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let wm = spawn_worker(&bin).await;
    let (g, m, s) = engines(&wm);
    let mut rt = DocumentRuntime::new_blank(g, m, s);
    // Source x ∈ [−20, 0]; the image across x = px is x ∈ [2px, 2px + 20], and
    // for px ∈ (−10, 0) the union is the single box x ∈ [−20, 2px + 20].
    let expect = |depth: f64, px: f64| {
        let src = Aabb::source(30.0, 20.0, depth);
        [
            boxed(source_body(), src),
            boxed(op_body(), src.union(src.mirrored_x(px))),
        ]
    };
    build(
        &mut rt,
        30.0,
        20.0,
        10.0,
        mirror_op(-5.0, [1.0, 0.0, 0.0], true),
    )
    .await;
    assert_head(&mut rt, &expect(10.0, -5.0), "fused mirror x=-5").await;

    // Upstream EXTRUDE depth: 10 → 15.
    let report = edit(&mut rt, EXTRUDE, STEP_EXTRUDE, extrude_op(15.0)).await;
    assert_clean(&rt, &report, "depth edit");
    assert_head(&mut rt, &expect(15.0, -5.0), "fused mirror follows depth").await;

    let report = edit(&mut rt, OP, STEP_OP, mirror_op(-8.0, [1.0, 0.0, 0.0], true)).await;
    assert_clean(&rt, &report, "plane edit");
    assert_head(&mut rt, &expect(15.0, -8.0), "fused mirror x=-8").await;
    undo_redo(&mut rt, &expect(15.0, -5.0), &expect(15.0, -8.0)).await;

    let (mut rt, wm) = save_reopen(rt, wm, &bin, dir.path()).await;
    assert_head(&mut rt, &expect(15.0, -8.0), "reopen").await;

    // A plane far from the body: the image never touches its source.
    let bad = mirror_op(50.0, [1.0, 0.0, 0.0], true);
    let source = expect(15.0, -8.0)[0];
    let refusal = ("MIRROR_DISJOINT_RESULT", "disconnected");
    refuse_and_restore(&mut rt, bad, refusal, source, &expect(15.0, -8.0)).await;
    wm.shutdown().await;
}

// ─────────────────────────────────────────────────────────────────────────────
// LinearPattern V2
// ─────────────────────────────────────────────────────────────────────────────

/// Unfused V2: source is instance 0; children `body_<opId>:<k>` are instance k+1.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linear_pattern_v2_unfused_lifecycle() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary");
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let wm = spawn_worker(&bin).await;
    let (g, m, s) = engines(&wm);
    let mut rt = DocumentRuntime::new_blank(g, m, s);
    let expect = |h: f64, spacing: f64, count: usize| {
        let src = Aabb::source(30.0, h, 10.0);
        let children =
            (1..count).map(|i| boxed(child(i - 1), src.translated_y(spacing * i as f64)));
        std::iter::once(boxed(source_body(), src))
            .chain(children)
            .collect::<Vec<_>>()
    };
    build(&mut rt, 30.0, 20.0, 10.0, linear_op(40.0, 3, false)).await;
    assert_head(&mut rt, &expect(20.0, 40.0, 3), "linear 3 @ 40").await;

    // Upstream SKETCH dimension: height 20 → 25 (world X extent).
    let report = edit(&mut rt, SKETCH, STEP_SKETCH, sketch_op(30.0, 25.0)).await;
    assert_clean(&rt, &report, "sketch height edit");
    assert_head(&mut rt, &expect(25.0, 40.0, 3), "pattern follows sketch").await;

    let report = edit(&mut rt, OP, STEP_OP, linear_op(45.0, 4, false)).await;
    assert_clean(&rt, &report, "count/spacing edit");
    assert_head(&mut rt, &expect(25.0, 45.0, 4), "linear 4 @ 45").await;
    undo_redo(&mut rt, &expect(25.0, 40.0, 3), &expect(25.0, 45.0, 4)).await;

    let (mut rt, wm) = save_reopen(rt, wm, &bin, dir.path()).await;
    assert_head(&mut rt, &expect(25.0, 45.0, 4), "reopen").await;
    assert_policy_v2(&rt);

    let source = expect(25.0, 45.0, 4)[0];
    let refusal = ("OP_FAILED", "count must be an integer from 2 to 128");
    refuse_and_restore(
        &mut rt,
        linear_op(45.0, 0, false),
        refusal,
        source,
        &expect(25.0, 45.0, 4),
    )
    .await;
    wm.shutdown().await;
}

/// Fused V2: overlapping instances fuse into the source, modified in place.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linear_pattern_v2_fused_lifecycle() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary");
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let wm = spawn_worker(&bin).await;
    let (g, m, s) = engines(&wm);
    let mut rt = DocumentRuntime::new_blank(g, m, s);
    // spacing < 30 (the Y extent) ⇒ consecutive copies overlap; the union is the
    // box y ∈ [0, 30 + spacing·(count−1)].
    let expect = |depth: f64, spacing: f64, count: usize| {
        let src = Aabb::source(30.0, 20.0, depth);
        let far = src.translated_y(spacing * (count - 1) as f64);
        vec![boxed(source_body(), src.union(far))]
    };
    build(&mut rt, 30.0, 20.0, 10.0, linear_op(20.0, 3, true)).await;
    assert_head(&mut rt, &expect(10.0, 20.0, 3), "fused linear 3 @ 20").await;

    let report = edit(&mut rt, EXTRUDE, STEP_EXTRUDE, extrude_op(12.0)).await;
    assert_clean(&rt, &report, "depth edit");
    assert_head(
        &mut rt,
        &expect(12.0, 20.0, 3),
        "fused pattern follows depth",
    )
    .await;

    let report = edit(&mut rt, OP, STEP_OP, linear_op(25.0, 4, true)).await;
    assert_clean(&rt, &report, "count/spacing edit");
    assert_head(&mut rt, &expect(12.0, 25.0, 4), "fused linear 4 @ 25").await;
    undo_redo(&mut rt, &expect(12.0, 20.0, 3), &expect(12.0, 25.0, 4)).await;

    let (mut rt, wm) = save_reopen(rt, wm, &bin, dir.path()).await;
    assert_head(&mut rt, &expect(12.0, 25.0, 4), "reopen").await;
    assert_policy_v2(&rt);

    // spacing 40 > 30: the copies no longer touch. The source must come back as
    // the bare extrude — no partial fuse may leak into it.
    let source = boxed(source_body(), Aabb::source(30.0, 20.0, 12.0));
    let refusal = ("PATTERN_DISJOINT_RESULT", "disconnected");
    refuse_and_restore(
        &mut rt,
        linear_op(40.0, 4, true),
        refusal,
        source,
        &expect(12.0, 25.0, 4),
    )
    .await;
    wm.shutdown().await;
}

// ─────────────────────────────────────────────────────────────────────────────
// CircularPattern V2
// ─────────────────────────────────────────────────────────────────────────────

/// Unfused V2 about a far Z-axis: every instance is a whole rotated box.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn circular_pattern_v2_unfused_lifecycle() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary");
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let wm = spawn_worker(&bin).await;
    let (g, m, s) = engines(&wm);
    let mut rt = DocumentRuntime::new_blank(g, m, s);
    // Axis at (0, −100): radius ≈ 115, so even a 45° step moves a copy ≈ 88 —
    // more than the box's plan diagonal, keeping every child disjoint.
    let expect = |w: f64, angle: f64, count: usize| {
        let src = Aabb::source(w, 20.0, 10.0);
        let step = angle / count as f64; // SCHEMA §7.3: angleDeg / count
        let volume = w * 20.0 * 10.0;
        let children = (1..count).map(|i| Expect {
            body: child(i - 1),
            volume,
            bbox: src.rotated_z(0.0, -100.0, step * i as f64),
        });
        std::iter::once(boxed(source_body(), src))
            .chain(children)
            .collect::<Vec<_>>()
    };
    build(
        &mut rt,
        30.0,
        20.0,
        10.0,
        circular_op(0.0, -100.0, 360.0, 3, false),
    )
    .await;
    assert_head(&mut rt, &expect(30.0, 360.0, 3), "circular 3 / 360").await;

    let report = edit(&mut rt, SKETCH, STEP_SKETCH, sketch_op(36.0, 20.0)).await;
    assert_clean(&rt, &report, "sketch width edit");
    assert_head(&mut rt, &expect(36.0, 360.0, 3), "pattern follows sketch").await;

    let report = edit(
        &mut rt,
        OP,
        STEP_OP,
        circular_op(0.0, -100.0, 180.0, 4, false),
    )
    .await;
    assert_clean(&rt, &report, "angle/count edit");
    assert_head(&mut rt, &expect(36.0, 180.0, 4), "circular 4 / 180").await;
    undo_redo(&mut rt, &expect(36.0, 360.0, 3), &expect(36.0, 180.0, 4)).await;

    let (mut rt, wm) = save_reopen(rt, wm, &bin, dir.path()).await;
    assert_head(&mut rt, &expect(36.0, 180.0, 4), "reopen").await;
    assert_policy_v2(&rt);

    let source = expect(36.0, 180.0, 4)[0];
    let bad = circular_op(0.0, -100.0, 0.0, 4, false);
    let refusal = ("OP_FAILED", "angleDeg must be non-zero");
    refuse_and_restore(&mut rt, bad, refusal, source, &expect(36.0, 180.0, 4)).await;
    wm.shutdown().await;
}

/// Fused V2: one quarter-turn copy about an axis INSIDE the source, so the
/// union is an L/cross of two overlapping axis-aligned boxes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn circular_pattern_v2_fused_lifecycle() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary");
        return;
    };
    let dir = tempfile::tempdir().expect("tempdir");
    let wm = spawn_worker(&bin).await;
    let (g, m, s) = engines(&wm);
    let mut rt = DocumentRuntime::new_blank(g, m, s);
    // angle 180 / count 2 ⇒ one 90° copy. Its plan rectangle is exact (90°), so
    // union area = 2·(30·20) − overlap, with the overlap computed from the boxes.
    let expect = |depth: f64, ox: f64, oy: f64| {
        let src = Aabb::source(30.0, 20.0, depth);
        let rot = src.rotated_z(ox, oy, 90.0);
        let overlap: f64 = (0..2)
            .map(|i| (src.max[i].min(rot.max[i]) - src.min[i].max(rot.min[i])).max(0.0))
            .product();
        let volume = (2.0 * 30.0 * 20.0 - overlap) * depth;
        vec![Expect {
            body: source_body(),
            volume,
            bbox: src.union(rot),
        }]
    };
    build(
        &mut rt,
        30.0,
        20.0,
        10.0,
        circular_op(-10.0, 15.0, 180.0, 2, true),
    )
    .await;
    assert_head(
        &mut rt,
        &expect(10.0, -10.0, 15.0),
        "fused circular about centre",
    )
    .await;

    let report = edit(&mut rt, EXTRUDE, STEP_EXTRUDE, extrude_op(14.0)).await;
    assert_clean(&rt, &report, "depth edit");
    assert_head(
        &mut rt,
        &expect(14.0, -10.0, 15.0),
        "fused pattern follows depth",
    )
    .await;

    let report = edit(
        &mut rt,
        OP,
        STEP_OP,
        circular_op(-10.0, 5.0, 180.0, 2, true),
    )
    .await;
    assert_clean(&rt, &report, "axis edit");
    assert_head(
        &mut rt,
        &expect(14.0, -10.0, 5.0),
        "fused circular off-centre",
    )
    .await;
    undo_redo(
        &mut rt,
        &expect(14.0, -10.0, 15.0),
        &expect(14.0, -10.0, 5.0),
    )
    .await;

    let (mut rt, wm) = save_reopen(rt, wm, &bin, dir.path()).await;
    assert_head(&mut rt, &expect(14.0, -10.0, 5.0), "reopen").await;
    assert_policy_v2(&rt);

    // A far axis: the quarter-turn copy lands ≈ 160 away and never touches.
    let source = boxed(source_body(), Aabb::source(30.0, 20.0, 14.0));
    let bad = circular_op(0.0, -100.0, 180.0, 2, true);
    let refusal = ("PATTERN_DISJOINT_RESULT", "disconnected");
    refuse_and_restore(&mut rt, bad, refusal, source, &expect(14.0, -10.0, 5.0)).await;
    wm.shutdown().await;
}
