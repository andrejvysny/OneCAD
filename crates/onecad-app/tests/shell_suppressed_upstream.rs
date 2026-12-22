//! ONECAD-243 gate: a Shell downstream of a SUPPRESSED Hole must never report
//! success while leaving the body unchanged. Driven against the REAL C++ OCCT
//! worker through the app's [`DocumentRuntime`], like `hole_ops.rs` and
//! `suppression.rs`; every volume is kernel-exact (`QueryMassProperties`).
//!
//! The historical QA run (a83005aa) recorded "Shelled" with the volume unchanged at
//! 14957.08 mm³ after the upstream Hole was suppressed. Only that figure survives,
//! so the fixture is RECONSTRUCTED from it: 15000 − (1 − π/4)·r²·L = 14957.0796 for
//! a 50 × 30 × 10 box whose 50 mm top edge carries an r = 2 fillet — the open top
//! face is then tangent-continuous to the fillet, the configuration ShellOp's
//! volume guard cites. The history is the UI's: Sketch → Extrude → Fillet → Hole
//! (Ø6 through the top) → Shell (top face open, picked on the drilled body), then
//! the Hole is suppressed without cascade. The drilled top face already carries the
//! persistent ElementId the Hole minted for its host face, so the Shell reuses that
//! id: after suppression it resolves on the lineage it was minted on. The kernel
//! no-op therefore comes from the fillet-tangent opening, not from a stale ref.
//!
//! * `shell_after_suppressed_hole_t{1,2,3}` — t < r, t == r (the fillet's inward
//!   offset degenerates to radius 0) and t > r. Each Shell outcome, with the Hole
//!   active and after suppressing it, must be EITHER a real cavity matching an
//!   independent analytic volume (bracketed for t > r) OR a named refusal with the
//!   predecessor intact. Ok on an unchanged body is the defect.
//! * `shell_with_two_opposite_openings_is_a_tube` — the reviewer hypothesis that a
//!   "faces must grow" rule wrongly refuses multi-opening shells: top + bottom open
//!   on a 40 × 20 × 25 box must publish the exact tube volume.
//! * `onecad_243_exact_fixture_shell_t2` / `onecad_243_cause_matrix` — the EXACT
//!   Plane fixture (40 × 20 sketch, Extrude 10, fillet, then Extrude → 15 and width
//!   → 50, Ø6.6 hole) with NeedsRepair and pre-build refusals as failures, and the
//!   t × (no hole / hole active / hole suppressed) cause-isolation matrix.
//!
//! Gated on `ONECAD_WORKER_PATH` (else the dev-tree fallback); a missing binary
//! skips cleanly (CI sets `ONECAD_REQUIRE_WORKER=1` to make that a hard failure).

use std::f64::consts::PI;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use onecad_core::document::record::{
    BooleanMode, ExtrudeMode, ExtrudeParams, FilletParams, HoleParams, HoleType, KnownOperation,
    Operation, OperationRecord, PlaneKind, ShellParams, SketchOpParams, SketchPlaneRef,
};
use onecad_core::document::refs::{
    AnchorIntent, ElementKind, ElementRef, PrimaryRef, SketchRegionRef,
};
use onecad_core::document::variables::Scalar;
use onecad_core::edit::EditCommand;
use onecad_core::history::timeline::StepState;
use onecad_core::ids::{
    BodyId, ConstraintId, ElementId, EntityId, RecordId, RegionId, SketchId, SnapshotId, TopoKey,
};
use onecad_core::io::container::SaveMeta;
use onecad_core::math::{Vec2, Vec3};
use onecad_core::regen::{CancelToken, GeometryEngine, Lod, ModelSnapshot, Outcome, RegenRequest};
use onecad_core::sketch::{Constraint, CurvePosition, Sketch, SketchEntity, WorldPlane};

use onecad_app::document_runtime::{DocumentRuntime, RegenReport};
use onecad_app::dto::FeatureStatus;
use onecad_app::worker::manager::SupervisorConfig;
use onecad_app::worker::wire::sketch_wire;
use onecad_app::worker::{
    resolve_worker_path, ElementQuery, MeshProvider, SolverEngine, WorkerManager,
};

use onecad_protocol::mesh::{f32_le, u32_le, validate_mesh_blob, MeshHeaderView};

// ─────────────────────────────────────────────────────────────────────────────
// Harness (mirrors hole_ops.rs)
// ─────────────────────────────────────────────────────────────────────────────

fn real_worker() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ONECAD_WORKER_PATH") {
        let path = PathBuf::from(&p);
        assert!(
            path.is_file(),
            "ONECAD_WORKER_PATH={p:?} is set but no worker binary exists there \
             (misconfiguration — refusing to skip as green)"
        );
        return Some(path);
    }
    if let Some(path) = resolve_worker_path() {
        return Some(path);
    }
    assert!(
        std::env::var("ONECAD_REQUIRE_WORKER").as_deref() != Ok("1"),
        "ONECAD_REQUIRE_WORKER=1 but no worker binary resolved (CI must hard-fail here)"
    );
    None
}

async fn spawn_worker(bin: PathBuf) -> WorkerManager {
    let wm = WorkerManager::spawn(SupervisorConfig::production(bin));
    assert!(
        wm.wait_ready(Duration::from_secs(10)).await,
        "real worker must connect + handshake + OpenSession"
    );
    wm
}

fn runtime_over(wm: &WorkerManager) -> DocumentRuntime {
    let engine: Arc<dyn GeometryEngine> = Arc::new(wm.clone());
    let meshes: Arc<dyn MeshProvider> = Arc::new(wm.clone());
    let solver: Arc<dyn SolverEngine> = Arc::new(wm.clone());
    DocumentRuntime::new_blank(engine, meshes, solver)
}
fn add_op(rt: &mut DocumentRuntime, record: OperationRecord) {
    rt.apply(EditCommand::AddOperation {
        record,
        at_cursor: true,
    })
    .expect("AddOperation");
}
fn published<'a>(report: &'a RegenReport, what: &str) -> &'a Arc<ModelSnapshot> {
    match &report.outcome {
        Outcome::Published(s) => s,
        other => panic!("{what}: expected Published, got {other:?}"),
    }
}

/// The snapshot id of a report that must have published.
fn published_snap(report: &RegenReport, what: &str) -> SnapshotId {
    let _ = published(report, what);
    SnapshotId(report.snapshot_id)
}

/// A CLEAN replay (no record edit preceded it) — see `hole_ops.rs`.
async fn clean_regen(rt: &mut DocumentRuntime) -> RegenReport {
    rt.run_regen(RegenRequest::RevertToEnd { from: 0 }, CancelToken::new())
        .await
}

/// History replay after an edit at `from` (suppression is a timeline edit).
async fn regen_from(rt: &mut DocumentRuntime, from: usize) -> RegenReport {
    rt.run_regen(RegenRequest::ToEnd { from }, CancelToken::new())
        .await
}

/// Exact kernel volume of a body (`QueryMassProperties`, SCHEMA §7.5).
async fn exact_volume(wm: &WorkerManager, body: BodyId) -> f64 {
    ElementQuery::query_mass_properties(wm, body, "b".into())
        .await
        .expect("QueryMassProperties")
        .volume
}

fn rid(rec: u128) -> RecordId {
    RecordId(Uuid::from_u128(rec))
}

fn row_status(rt: &DocumentRuntime, rec: u128) -> (FeatureStatus, bool) {
    let id = rid(rec).to_string();
    let row = rt
        .projection()
        .features
        .into_iter()
        .find(|f| f.id == id)
        .unwrap_or_else(|| panic!("no feature row for record {id}"));
    (row.status, row.suppressed)
}

// ─────────────────────────────────────────────────────────────────────────────
// Sketch + op record builders (verbatim shapes from hole_ops.rs)
// ─────────────────────────────────────────────────────────────────────────────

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

fn rect_sketch(sid: SketchId, base: u128, x0: f64, y0: f64, w: f64, h: f64) -> Sketch {
    let e = |n: u128| EntityId(Uuid::from_u128(base + n));
    let c = |n: u128| ConstraintId(Uuid::from_u128(base + 0x40 + n));
    let (p0s, p0e) = (e(0), e(1));
    let (p1s, p1e) = (e(2), e(3));
    let (p2s, p2e) = (e(4), e(5));
    let (p3s, p3e) = (e(6), e(7));
    let (l0, l1, l2, l3) = (e(0x10), e(0x11), e(0x12), e(0x13));

    let mut sk = Sketch::on_world_plane(sid, "Rect", WorldPlane::XY);
    let pt = |sk: &mut Sketch, id: EntityId, x: f64, y: f64| {
        sk.add_entity(SketchEntity::point(
            id,
            Vec2::new_unchecked(x, y),
            false,
            false,
        ))
        .unwrap();
    };
    pt(&mut sk, p0s, x0, y0);
    pt(&mut sk, p0e, x0 + w, y0);
    pt(&mut sk, p1s, x0 + w, y0);
    pt(&mut sk, p1e, x0 + w, y0 + h);
    pt(&mut sk, p2s, x0 + w, y0 + h);
    pt(&mut sk, p2e, x0, y0 + h);
    pt(&mut sk, p3s, x0, y0 + h);
    pt(&mut sk, p3e, x0, y0);
    sk.add_entity(SketchEntity::line(l0, p0s, p0e, false))
        .unwrap();
    sk.add_entity(SketchEntity::line(l1, p1s, p1e, false))
        .unwrap();
    sk.add_entity(SketchEntity::line(l2, p2s, p2e, false))
        .unwrap();
    sk.add_entity(SketchEntity::line(l3, p3s, p3e, false))
        .unwrap();

    let coincident = |sk: &mut Sketch, id, a, b| {
        sk.add_constraint(Constraint::Coincident {
            id,
            point1: a,
            point2: b,
            point1_position: CurvePosition::Arbitrary,
            point2_position: CurvePosition::Arbitrary,
        })
        .unwrap();
    };
    coincident(&mut sk, c(1), p0e, p1s);
    coincident(&mut sk, c(2), p1e, p2s);
    coincident(&mut sk, c(3), p2e, p3s);
    coincident(&mut sk, c(4), p3e, p0s);
    sk.add_constraint(Constraint::Horizontal { id: c(5), line: l0 })
        .unwrap();
    sk.add_constraint(Constraint::Horizontal { id: c(6), line: l2 })
        .unwrap();
    sk.add_constraint(Constraint::Vertical { id: c(7), line: l1 })
        .unwrap();
    sk.add_constraint(Constraint::Vertical { id: c(8), line: l3 })
        .unwrap();
    sk.add_constraint(Constraint::Fixed {
        id: c(9),
        point: p0s,
        point_position: CurvePosition::Arbitrary,
        at: Vec2::new_unchecked(x0, y0),
    })
    .unwrap();
    sk.add_constraint(Constraint::HorizontalDistance {
        id: c(10),
        point1: p0s,
        point1_position: CurvePosition::Arbitrary,
        point2: p0e,
        point2_position: CurvePosition::Arbitrary,
        value: Scalar::new(w),
    })
    .unwrap();
    sk.add_constraint(Constraint::VerticalDistance {
        id: c(11),
        point1: p1s,
        point1_position: CurvePosition::Arbitrary,
        point2: p1e,
        point2_position: CurvePosition::Arbitrary,
        value: Scalar::new(h),
    })
    .unwrap();
    sk
}

fn sketch_record(rec: u128, sk: &Sketch) -> OperationRecord {
    let (_plane, entities, constraints) = sketch_wire(sk);
    let params = SketchOpParams {
        sketch: sk.id,
        plane: xy_plane_ref(),
        entities: entities.as_array().cloned().unwrap_or_default(),
        constraints: constraints.as_array().cloned().unwrap_or_default(),
        host_face: None,
        extra: Default::default(),
    };
    OperationRecord::new(
        RecordId(Uuid::from_u128(rec)),
        0,
        "Sketch",
        Operation::Known(KnownOperation::Sketch(params)),
    )
}

fn extrude_record(rec: u128, sketch: SketchId, dist: f64) -> OperationRecord {
    OperationRecord::new(
        RecordId(Uuid::from_u128(rec)),
        0,
        "Extrude",
        Operation::Known(KnownOperation::Extrude(ExtrudeParams {
            profile: Some(SketchRegionRef {
                sketch,
                region: RegionId::new(""), // empty ⇒ V1 first-region fallback
                region_identity_version: None,
                region_anchor: None,
                extra: Default::default(),
            }),
            distance: Scalar::new(dist),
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
        })),
    )
}

/// A typed element ref carrying the operated body + a world-point anchor — the
/// shape a real UI pick lowers to.
fn anchored_ref(body: BodyId, element: &ElementId, kind: ElementKind, at: Vec3) -> ElementRef {
    ElementRef {
        import_source_identity: None,
        primary: Some(PrimaryRef {
            body,
            element: element.clone(),
            kind,
            extra: Default::default(),
        }),
        intent: None,
        anchor: Some(anchor(at)),
        extra: Default::default(),
    }
}

fn anchor(at: Vec3) -> AnchorIntent {
    AnchorIntent {
        world_point: at,
        surface_uv: None,
        local_frame: None,
        adjacency_hint: None,
        extra: Default::default(),
    }
}

fn fillet_record(rec: u128, body: BodyId, edge: &ElementId, at: Vec3) -> OperationRecord {
    OperationRecord::new(
        rid(rec),
        0,
        "Fillet",
        Operation::Known(KnownOperation::Fillet(FilletParams {
            radius: Scalar::new(R),
            edge_ids: vec![edge.clone()],
            edges: vec![anchored_ref(body, edge, ElementKind::Edge, at)],
            chain_tangent_edges: false,
            tangent_closure_version: None,
            overflow: None,
            overflow_version: None,
            extra: Default::default(),
        })),
    )
}

/// A simple Ø`diameter` through-all hole drilled from `at` on the picked face.
fn hole_record(
    rec: u128,
    body: BodyId,
    face: &ElementId,
    at: Vec3,
    diameter: f64,
) -> OperationRecord {
    let params = HoleParams {
        target_body: body,
        face: anchored_ref(body, face, ElementKind::Face, at),
        point: at,
        points: None,
        hole_type: HoleType::Simple,
        diameter: Scalar::new(diameter),
        depth: None,
        cb_diameter: None,
        cb_depth: None,
        cs_diameter: None,
        cs_angle_deg: None,
        thread: None,
        result_policy_version: Some(2),
        extra: Default::default(),
    };
    OperationRecord::new(
        rid(rec),
        0,
        "Hole",
        Operation::Known(KnownOperation::Hole(params)),
    )
}

fn shell_record(rec: u128, body: BodyId, faces: Vec<ElementRef>, t: f64) -> OperationRecord {
    let open_faces = faces
        .iter()
        .map(|f| f.primary.as_ref().expect("face primary").element.clone())
        .collect();
    OperationRecord::new(
        rid(rec),
        0,
        "Shell",
        Operation::Known(KnownOperation::Shell(ShellParams {
            thickness: Scalar::new(t),
            open_faces,
            faces,
            target_body: Some(body),
            extra: Default::default(),
        })),
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// MESH1 pick helpers (only to LOCATE topology — every number is kernel-exact)
// ─────────────────────────────────────────────────────────────────────────────

const SEC_POSITIONS: u32 = 1;
const SEC_INDICES: u32 = 3;
const SEC_FACE_RANGES: u32 = 4;
const SEC_FACE_ID_OFFS: u32 = 5;
const SEC_FACE_ID_CHARS: u32 = 6;
const SEC_EDGE_RANGES: u32 = 7;
const SEC_EDGE_POSITIONS: u32 = 8;
const SEC_EDGE_ID_OFFS: u32 = 9;
const SEC_EDGE_ID_CHARS: u32 = 10;

fn vertex(blob: &[u8], base: usize, i: usize) -> Vec3 {
    let o = base + i * 12;
    Vec3::new_unchecked(
        f32_le(blob, o) as f64,
        f32_le(blob, o + 4) as f64,
        f32_le(blob, o + 8) as f64,
    )
}

fn id_table(view: &MeshHeaderView, blob: &[u8], offs: u32, chars: u32, n: usize) -> Vec<String> {
    let offs = view.section(offs).expect("id-offs").offset as usize;
    let chars = view.section(chars).expect("id-chars").offset as usize;
    (0..n)
        .map(|i| {
            let lo = u32_le(blob, offs + i * 4) as usize;
            let hi = u32_le(blob, offs + (i + 1) * 4) as usize;
            String::from_utf8_lossy(&blob[chars + lo..chars + hi]).into_owned()
        })
        .collect()
}

/// The TopoKey of the face whose mean vertex Z is the greatest (`top`) or least.
fn cap_face_key(view: &MeshHeaderView, blob: &[u8], top: bool) -> String {
    let fr = view.section(SEC_FACE_RANGES).expect("FACE_RANGES").offset as usize;
    let idx = view.section(SEC_INDICES).expect("INDICES").offset as usize;
    let pos = view.section(SEC_POSITIONS).expect("POSITIONS").offset as usize;
    let n = view.face_count as usize;
    let keys = id_table(view, blob, SEC_FACE_ID_OFFS, SEC_FACE_ID_CHARS, n);
    let sign = if top { 1.0 } else { -1.0 };
    let mut best: Option<(usize, f64)> = None;
    for f in 0..n {
        let first = u32_le(blob, fr + f * 8) as usize;
        let count = u32_le(blob, fr + f * 8 + 4) as usize;
        let corners = (first..first + count)
            .flat_map(|t| (0..3).map(move |k| idx + t * 12 + k * 4))
            .map(|o| vertex(blob, pos, u32_le(blob, o) as usize).z);
        let (sum, m) = corners.fold((0.0, 0.0), |(s, m), z| (s + z, m + 1.0));
        if m > 0.0 && best.is_none_or(|(_, z)| sign * sum / m > sign * z) {
            best = Some((f, sum / m));
        }
    }
    keys[best.expect("at least one face").0].clone()
}

/// The TopoKey + polyline centroid of the mesh edge whose centroid is nearest `at`.
fn edge_near(view: &MeshHeaderView, blob: &[u8], at: Vec3) -> (String, Vec3) {
    let ranges = view.section(SEC_EDGE_RANGES).expect("EDGE_RANGES").offset as usize;
    let pos = view
        .section(SEC_EDGE_POSITIONS)
        .expect("EDGE_POSITIONS")
        .offset as usize;
    let n = view.edge_count as usize;
    let keys = id_table(view, blob, SEC_EDGE_ID_OFFS, SEC_EDGE_ID_CHARS, n);
    let mut best: Option<(usize, f64, Vec3)> = None;
    for e in 0..n {
        let first = u32_le(blob, ranges + e * 8) as usize;
        let count = u32_le(blob, ranges + e * 8 + 4) as usize;
        if count == 0 {
            continue;
        }
        let (mut c, k) = ([0.0; 3], count as f64);
        for p in first..first + count {
            let v = vertex(blob, pos, p);
            c = [c[0] + v.x / k, c[1] + v.y / k, c[2] + v.z / k];
        }
        let d = (c[0] - at.x).powi(2) + (c[1] - at.y).powi(2) + (c[2] - at.z).powi(2);
        if best.as_ref().is_none_or(|(_, bd, _)| d < *bd) {
            best = Some((e, d, Vec3::new_unchecked(c[0], c[1], c[2])));
        }
    }
    let (e, _, c) = best.expect("at least one mesh edge");
    (keys[e].clone(), c)
}

/// Midpoint of the top edge `len` long on the far side of the block's other axis.
/// The sketch's world mapping is the plane's business: find the long axis.
fn top_long_edge(view: &MeshHeaderView, len: f64, h: f64) -> Vec3 {
    let (lo, hi) = (view.bbox_min, view.bbox_max);
    let long_x = (f64::from(hi[0] - lo[0]) - len).abs() < 1e-3;
    let mid = |a: usize| f64::from(lo[a] + hi[a]) / 2.0;
    if long_x {
        Vec3::new_unchecked(mid(0), f64::from(hi[1]), h)
    } else {
        Vec3::new_unchecked(f64::from(hi[0]), mid(1), h)
    }
}

async fn mesh_of(rt: &mut DocumentRuntime, body: BodyId) -> (Arc<Vec<u8>>, MeshHeaderView) {
    let blob = rt
        .get_mesh(body, Lod::Coarse, None)
        .await
        .expect("fetch body mesh");
    let view = validate_mesh_blob(&blob).expect("MESH1 validates");
    (blob, view)
}

/// Promotes one pick on `snapshot` and returns its Rust-minted ElementId. A face
/// an earlier op already referenced carries its persistent ElementId in MESH1, and
/// the UI reuses that id as-is (promotion refuses it).
async fn promote(
    rt: &mut DocumentRuntime,
    snapshot: SnapshotId,
    body: BodyId,
    key: String,
    at: Vec3,
) -> ElementId {
    if key.starts_with("el_") {
        return ElementId::new(&key);
    }
    let promoted = rt
        .promote_selection(snapshot, body, vec![(TopoKey::new(&key), Some(anchor(at)))])
        .await
        .unwrap_or_else(|e| panic!("promote {key}: {e}"));
    assert_eq!(promoted.len(), 1, "one promoted element");
    ElementId::new(&promoted[0].element_id)
}

// ─────────────────────────────────────────────────────────────────────────────
// Fixture + oracle
// ─────────────────────────────────────────────────────────────────────────────

/// Reconstructed QA fixture: 50 × 30 × 10 box, r = 2 fillet on one 50 mm top edge.
const L: f64 = 50.0;
const W: f64 = 30.0;
const H: f64 = 10.0;
const R: f64 = 2.0;
const HOLE_D: f64 = 6.0;
/// The historical "unchanged" volume: 15000 − (1 − π/4)·r²·L.
const FILLETED: f64 = L * W * H - (1.0 - PI / 4.0) * R * R * L;

const SKETCH: u128 = 0xA00;
const EXTRUDE: u128 = 0xA01;
const FILLET: u128 = 0xF01;
const HOLE: u128 = 0xF02;
const SHELL: u128 = 0xF03;
const SHELL_STEP: usize = 4;

/// Independent cavity volume of an inward Shell of the filleted box, top open.
/// The cross-section normal to the 50 mm axis is the inner rectangle plus the
/// fillet's inward offset (a quarter disc of radius r − t), prismatic over L − 2t.
/// Exact for t ≤ r; for t > r the offset arc inverts, so return the bracket from
/// "fillet strip lost entirely" to "sharp cup".
fn cavity_bounds(t: f64) -> (f64, f64) {
    cavity_bounds_of(L, W, H, t)
}

/// [`cavity_bounds`] for a block `len` along the fillet, `wid` across it, `h` tall.
fn cavity_bounds_of(len: f64, wid: f64, h: f64, t: f64) -> (f64, f64) {
    let len = len - 2.0 * t;
    if t <= R {
        let rho = R - t;
        let area = (wid - R - t) * (h - t) + rho * (h - R - t) + PI * rho * rho / 4.0;
        (len * area, len * area)
    } else {
        (
            len * (wid - 2.0 * t - R) * (h - t),
            len * (wid - 2.0 * t) * (h - t),
        )
    }
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-6 * b.abs().max(1.0)
}

/// Sketch → Extrude → Fillet → Hole → Shell(top open, `t`); returns the body.
async fn build_history(rt: &mut DocumentRuntime, wm: &WorkerManager, t: f64) -> BodyId {
    let sid = SketchId(Uuid::from_u128(0xA));
    add_op(
        rt,
        sketch_record(SKETCH, &rect_sketch(sid, 0x1000, 0.0, 0.0, L, W)),
    );
    add_op(rt, extrude_record(EXTRUDE, sid, H));
    let rep = clean_regen(rt).await;
    let body = BodyId(Uuid::from_u128(EXTRUDE));
    let snap = SnapshotId(rep.snapshot_id);
    let (blob, view) = mesh_of(rt, body).await;
    let (lo, hi) = (view.bbox_min, view.bbox_max);
    let mid = |a: usize| f64::from(lo[a] + hi[a]) / 2.0;
    let (edge_key, edge_at) = edge_near(&view, &blob, top_long_edge(&view, L, H));
    let edge = promote(rt, snap, body, edge_key, edge_at).await;
    add_op(rt, fillet_record(FILLET, body, &edge, edge_at));
    let rep = clean_regen(rt).await;
    let snap = {
        let _ = published(&rep, "fillet");
        SnapshotId(rep.snapshot_id)
    };
    let filleted = exact_volume(wm, body).await;
    assert!(
        close(filleted, FILLETED),
        "fixture anchor 14957.08, got {filleted}"
    );

    // Hole at the top-face centre, ≥ 10 mm from the fillet strip.
    let (blob, view) = mesh_of(rt, body).await;
    let centre = Vec3::new_unchecked(mid(0), mid(1), H);
    let top = promote(rt, snap, body, cap_face_key(&view, &blob, true), centre).await;
    add_op(rt, hole_record(HOLE, body, &top, centre, HOLE_D));
    let rep = clean_regen(rt).await;
    let snap = {
        let _ = published(&rep, "hole");
        SnapshotId(rep.snapshot_id)
    };
    let drilled = exact_volume(wm, body).await;
    let want = FILLETED - PI * (HOLE_D / 2.0).powi(2) * H;
    assert!(
        close(drilled, want),
        "Ø6 through-all: want {want}, got {drilled}"
    );

    // The open face is picked on the DRILLED body (MESH1 already names it by the
    // Hole's host-face ElementId), anchored on the flat top at the corner opposite
    // the fillet — away from both the hole and the strip.
    let (blob, view) = mesh_of(rt, body).await;
    let corner = Vec3::new_unchecked(f64::from(lo[0]) + 5.0, f64::from(lo[1]) + 5.0, H);
    let open = promote(rt, snap, body, cap_face_key(&view, &blob, true), corner).await;
    let face = anchored_ref(body, &open, ElementKind::Face, corner);
    add_op(rt, shell_record(SHELL, body, vec![face], t));
    body
}

/// The ONECAD-243 invariant for the Shell step of `rep`: Ok ⇒ the cavity matches
/// the oracle; otherwise a NAMED refusal with the predecessor (`before`) intact.
async fn assert_shell_honest(
    phase: &str,
    rt: &DocumentRuntime,
    wm: &WorkerManager,
    rep: &RegenReport,
    body: BodyId,
    before: f64,
    cavity: (f64, f64),
) {
    let snap = published(rep, phase);
    let (status, _) = row_status(rt, SHELL);
    let step = snap
        .step_states
        .iter()
        .find(|(i, _)| *i == SHELL_STEP)
        .map(|(_, s)| s.clone());
    let after = exact_volume(wm, body).await;
    let removed = before - after;
    eprintln!("{phase}: shell row {status:?}, step {step:?}, before {before}, after {after}");
    if status == FeatureStatus::Ok {
        assert!(
            matches!(step, Some(StepState::Valid)),
            "{phase}: an Ok row must come from an executed step, got {step:?}"
        );
        assert!(
            removed >= cavity.0 * (1.0 - 1e-6) && removed <= cavity.1 * (1.0 + 1e-6),
            "{phase}: reported Ok but removed {removed} (before {before}, after {after}); \
             the cavity oracle is [{}, {}] — an unchanged body must never be 'Shelled'",
            cavity.0,
            cavity.1
        );
        return;
    }
    match &step {
        Some(StepState::Error { reason }) => assert!(
            !reason.trim().is_empty(),
            "{phase}: a refused Shell must name its reason"
        ),
        Some(StepState::NeedsRepair) => {}
        other => panic!("{phase}: shell row {status:?} with step {other:?}"),
    }
    assert!(
        close(after, before),
        "{phase}: a refused Shell must leave the predecessor intact ({before}), got {after}"
    );
}

async fn shell_after_suppressed_hole(t: f64) {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let wm = spawn_worker(bin).await;
    let mut rt = runtime_over(&wm);
    let body = build_history(&mut rt, &wm, t).await;
    let drilled = FILLETED - PI * (HOLE_D / 2.0).powi(2) * H;

    // Hole active: a through hole is a recorded Shell capability limitation
    // (ONECAD-244), so only honesty is asserted — never success.
    let rep = clean_regen(&mut rt).await;
    let tag = format!("t={t} hole active");
    // A hole-pierced cavity is not prismatic: only "removes material" is bounded.
    let loose = (1.0, drilled);
    assert_reached_kernel(&tag, &rt, &rep, SHELL_STEP);
    assert_shell_honest(&tag, &rt, &wm, &rep, body, drilled, loose).await;

    // The QA step: suppress the Hole (no cascade) and replay the history.
    rt.apply(EditCommand::SetOperationSuppression {
        record: rid(HOLE),
        suppressed: true,
        cascade: false,
    })
    .expect("SetOperationSuppression");
    let rep = regen_from(&mut rt, 0).await;
    assert!(row_status(&rt, HOLE).1, "the Hole row is suppressed");
    assert!(!row_status(&rt, SHELL).1, "the Shell is NOT cascaded off");
    let tag = format!("t={t} hole suppressed");
    // The open face was picked on the DRILLED body: this is the cross-lineage path,
    // so a NeedsRepair here would hide the guard and is a failure too.
    assert_reached_kernel(&tag, &rt, &rep, SHELL_STEP);
    assert_shell_honest(&tag, &rt, &wm, &rep, body, FILLETED, cavity_bounds(t)).await;
    wm.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_after_suppressed_hole_t1() {
    shell_after_suppressed_hole(1.0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_after_suppressed_hole_t2() {
    shell_after_suppressed_hole(2.0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_after_suppressed_hole_t3() {
    shell_after_suppressed_hole(3.0).await;
}

// ─────────────────────────────────────────────────────────────────────────────
// Multi-opening: a valid shell need not add faces beyond its input's count
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_with_two_opposite_openings_is_a_tube() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let (bl, bw, bh, t) = (40.0, 20.0, 25.0, 2.0);
    let wm = spawn_worker(bin).await;
    let mut rt = runtime_over(&wm);
    let sid = SketchId(Uuid::from_u128(0xB));
    add_op(
        &mut rt,
        sketch_record(SKETCH, &rect_sketch(sid, 0x2000, 0.0, 0.0, bl, bw)),
    );
    add_op(&mut rt, extrude_record(EXTRUDE, sid, bh));
    let rep = clean_regen(&mut rt).await;
    let snap = {
        let _ = published(&rep, "box");
        SnapshotId(rep.snapshot_id)
    };
    let body = BodyId(Uuid::from_u128(EXTRUDE));
    let (blob, view) = mesh_of(&mut rt, body).await;
    let (lo, hi) = (view.bbox_min, view.bbox_max);
    let at = |z: f64| {
        Vec3::new_unchecked(
            f64::from(lo[0] + hi[0]) / 2.0,
            f64::from(lo[1] + hi[1]) / 2.0,
            z,
        )
    };
    let mut faces = Vec::new();
    for (top, z) in [(true, bh), (false, 0.0)] {
        let el = promote(&mut rt, snap, body, cap_face_key(&view, &blob, top), at(z)).await;
        faces.push(anchored_ref(body, &el, ElementKind::Face, at(z)));
    }
    add_op(&mut rt, shell_record(SHELL, body, faces, t));
    let rep = clean_regen(&mut rt).await;
    let _ = published(&rep, "tube");
    let (status, _) = row_status(&rt, SHELL);
    let got = exact_volume(&wm, body).await;
    let want = bl * bw * bh - (bl - 2.0 * t) * (bw - 2.0 * t) * bh;
    eprintln!("tube: shell row {status:?}, volume {got} (want {want})");
    assert_eq!(
        status,
        FeatureStatus::Ok,
        "a top+bottom tube is a valid Shell"
    );
    assert!(close(got, want), "tube volume: want {want}, got {got}");
    let (_, tube) = mesh_of(&mut rt, body).await;
    eprintln!("tube: {} faces (input 6)", tube.face_count);
    wm.shutdown().await;
}

// ─────────────────────────────────────────────────────────────────────────────
// ONECAD-243 EXACT fixture (the Batch A suite above reconstructs it)
// ─────────────────────────────────────────────────────────────────────────────
//
// Plane text: sketch 40 × 20 on XY, Extrude 10, fillet one top long edge r = 2,
// THEN edit the Extrude to 15 and the sketch width to 50 (body 20 × 50 × 15, one
// fillet), Hole Ø6.6 through on the top face, suppress the Hole, select the top
// face, Shell t = 2. The upstream edits run while the fillet already exists, so
// its edge ref must follow them: NeedsRepair anywhere is a FAILURE here, not an
// honest outcome, and the Shell must have reached the kernel.

const EX_LEN: f64 = 50.0;
const EX_WID: f64 = 20.0;
const EX_H: f64 = 15.0;
const EX_HOLE_D: f64 = 6.6;

/// The edited block, r = 2 fillet along its 50 mm top edge: 14957.0796.
fn ex_filleted() -> f64 {
    EX_LEN * EX_WID * EX_H - (1.0 - PI / 4.0) * R * R * EX_LEN
}

fn ex_hole_volume() -> f64 {
    PI * (EX_HOLE_D / 2.0).powi(2) * EX_H
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum HoleCase {
    /// No Hole record ever existed.
    Never,
    /// Hole drilled, the open face picked on the drilled body.
    Active,
    /// Hole drilled, suppressed, the open face picked afterwards (the 243 order).
    Suppressed,
}

/// Every record row up to `upto` must be Ok — a NeedsRepair upstream would mean
/// the lineage broke and the Shell guard below never ran on the real body.
fn assert_rows_ok(rt: &DocumentRuntime, phase: &str, rows: &[u128]) {
    for &rec in rows {
        let (status, suppressed) = row_status(rt, rec);
        assert!(
            suppressed || status == FeatureStatus::Ok,
            "{phase}: record {rec:#x} must stay Ok across the upstream edits, got {status:?}"
        );
    }
}

/// Sketch 40 × 20 → Extrude 10 → Fillet r = 2 → Extrude 15 → width 50. Returns the
/// body and the published snapshot of the edited, filleted block.
async fn build_243_block(rt: &mut DocumentRuntime, wm: &WorkerManager) -> (BodyId, SnapshotId) {
    let sid = SketchId(Uuid::from_u128(0xC));
    add_op(
        rt,
        sketch_record(SKETCH, &rect_sketch(sid, 0x3000, 0.0, 0.0, 40.0, EX_WID)),
    );
    add_op(rt, extrude_record(EXTRUDE, sid, 10.0));
    let rep = clean_regen(rt).await;
    let snap = published_snap(&rep, "40x20x10 block");
    let body = BodyId(Uuid::from_u128(EXTRUDE));
    let (blob, view) = mesh_of(rt, body).await;
    let (edge_key, edge_at) = edge_near(&view, &blob, top_long_edge(&view, 40.0, 10.0));
    let edge = promote(rt, snap, body, edge_key, edge_at).await;
    add_op(rt, fillet_record(FILLET, body, &edge, edge_at));
    let _ = published(&clean_regen(rt).await, "fillet");
    let want = 40.0 * EX_WID * 10.0 - (1.0 - PI / 4.0) * R * R * 40.0;
    let got = exact_volume(wm, body).await;
    assert!(
        close(got, want),
        "40x20x10 + fillet: want {want}, got {got}"
    );

    rt.apply(EditCommand::UpdateOperationParams {
        record: rid(EXTRUDE),
        op: extrude_record(EXTRUDE, sid, EX_H).op,
    })
    .expect("edit Extrude 10 -> 15");
    let _ = published(&regen_from(rt, 0).await, "extrude edited to 15");
    assert_rows_ok(rt, "extrude 15", &[EXTRUDE, FILLET]);
    let want = 40.0 * EX_WID * EX_H - (1.0 - PI / 4.0) * R * R * 40.0;
    let got = exact_volume(wm, body).await;
    assert!(
        close(got, want),
        "40x20x15 + fillet: want {want}, got {got}"
    );

    rt.apply(EditCommand::UpdateOperationParams {
        record: rid(SKETCH),
        op: sketch_record(SKETCH, &rect_sketch(sid, 0x3000, 0.0, 0.0, EX_LEN, EX_WID)).op,
    })
    .expect("edit sketch width 40 -> 50");
    let rep = regen_from(rt, 0).await;
    let snap = published_snap(&rep, "sketch width edited to 50");
    assert_rows_ok(rt, "width 50", &[SKETCH, EXTRUDE, FILLET]);
    let got = exact_volume(wm, body).await;
    assert!(
        close(got, ex_filleted()),
        "243 anchor 14957.0796, got {got}"
    );
    (body, snap)
}

/// Top-face centre and a flat top point away from both the hole and the fillet.
async fn top_points(rt: &mut DocumentRuntime, body: BodyId) -> (Vec3, Vec3) {
    let (_, view) = mesh_of(rt, body).await;
    let (lo, hi) = (view.bbox_min, view.bbox_max);
    let centre = Vec3::new_unchecked(
        f64::from(lo[0] + hi[0]) / 2.0,
        f64::from(lo[1] + hi[1]) / 2.0,
        EX_H,
    );
    let corner = Vec3::new_unchecked(f64::from(lo[0]) + 4.0, f64::from(lo[1]) + 4.0, EX_H);
    (centre, corner)
}

/// Builds the 243 history for `case` up to and including the Shell record, runs
/// it, and returns (report, body, predecessor volume).
async fn run_243(
    rt: &mut DocumentRuntime,
    wm: &WorkerManager,
    case: HoleCase,
    t: f64,
) -> (RegenReport, BodyId, f64) {
    let (body, mut snap) = build_243_block(rt, wm).await;
    let (centre, corner) = top_points(rt, body).await;
    let mut before = ex_filleted();
    if case != HoleCase::Never {
        let (blob, view) = mesh_of(rt, body).await;
        let top = promote(rt, snap, body, cap_face_key(&view, &blob, true), centre).await;
        add_op(rt, hole_record(HOLE, body, &top, centre, EX_HOLE_D));
        let rep = clean_regen(rt).await;
        snap = published_snap(&rep, "hole");
        let got = exact_volume(wm, body).await;
        let want = ex_filleted() - ex_hole_volume();
        assert!(close(got, want), "Ø6.6 through-all: want {want}, got {got}");
        before = want;
    }
    if case == HoleCase::Suppressed {
        rt.apply(EditCommand::SetOperationSuppression {
            record: rid(HOLE),
            suppressed: true,
            cascade: false,
        })
        .expect("SetOperationSuppression");
        let rep = regen_from(rt, 0).await;
        snap = published_snap(&rep, "hole suppressed");
        assert!(row_status(rt, HOLE).1, "the Hole row is suppressed");
        let got = exact_volume(wm, body).await;
        assert!(
            close(got, ex_filleted()),
            "suppressed hole: body back to 14957.08, got {got}"
        );
        before = ex_filleted();
    }
    // The open face is picked on the CURRENT body, as the user does.
    let (blob, view) = mesh_of(rt, body).await;
    let open = promote(rt, snap, body, cap_face_key(&view, &blob, true), corner).await;
    let face = anchored_ref(body, &open, ElementKind::Face, corner);
    add_op(rt, shell_record(SHELL, body, vec![face], t));
    let rep = clean_regen(rt).await;
    let step = if case == HoleCase::Never {
        3
    } else {
        SHELL_STEP
    };
    assert_reached_kernel(&format!("t={t} {case:?}"), rt, &rep, step);
    (rep, body, before)
}

/// The Shell step ran the kernel build: no NeedsRepair, no pre-build refusal.
/// Allowed refusals are exactly the post-build ones of ShellOp.
fn assert_reached_kernel(phase: &str, rt: &DocumentRuntime, rep: &RegenReport, step_index: usize) {
    let snap = published(rep, phase);
    let step = snap
        .step_states
        .iter()
        .find(|(i, _)| *i == step_index)
        .map(|(_, s)| s.clone());
    let (status, _) = row_status(rt, SHELL);
    match &step {
        Some(StepState::Valid) => assert_eq!(status, FeatureStatus::Ok, "{phase}: Valid step"),
        Some(StepState::Error { reason }) => assert!(
            reason.starts_with("Shell left the body unchanged")
                || reason.starts_with("Shell operation failed")
                || reason.contains("Shell does not support this opening"),
            "{phase}: the Shell must reach the kernel build, refused before it: {reason}"
        ),
        other => panic!("{phase}: Shell step must have executed (NeedsRepair is a failure for the 243 reference), got {other:?}"),
    }
}

/// Removed volume oracle for `case`: the open-top cavity of the filleted block;
/// with the hole active, the hole's own wall keeps a tube of outer radius
/// rh + t over the cavity height (h − t), which the cavity no longer removes.
fn removed_bounds(case: HoleCase, t: f64) -> (f64, f64) {
    let (lo, hi) = cavity_bounds_of(EX_LEN, EX_WID, EX_H, t);
    if case != HoleCase::Active {
        return (lo, hi);
    }
    let tube = PI * (EX_HOLE_D / 2.0 + t).powi(2) * (EX_H - t);
    (lo - tube, hi - tube)
}

/// One matrix cell: honest outcome (Ok ⇒ oracle; refusal ⇒ intact + named).
async fn cell_243(case: HoleCase, t: f64) -> String {
    let bin = real_worker().expect("ONECAD-243 matrix needs the real worker");
    let wm = spawn_worker(bin).await;
    let mut rt = runtime_over(&wm);
    let (rep, body, before) = run_243(&mut rt, &wm, case, t).await;
    let tag = format!("t={t} {case:?}");
    let step = if case == HoleCase::Never {
        3
    } else {
        SHELL_STEP
    };
    let state = published(&rep, &tag)
        .step_states
        .iter()
        .find(|(i, _)| *i == step)
        .map(|(_, s)| s.clone());
    let after = exact_volume(&wm, body).await;
    let removed = before - after;
    let (lo, hi) = removed_bounds(case, t);
    let line =
        format!("MATRIX t={t} case={case:?} step={state:?} before={before:.4} after={after:.4}");
    eprintln!("{line}");
    match &state {
        Some(StepState::Valid) => assert!(
            removed >= lo * (1.0 - 1e-6) && removed <= hi * (1.0 + 1e-6),
            "{tag}: Ok removed {removed}, oracle [{lo}, {hi}]"
        ),
        Some(StepState::Error { reason }) => {
            assert!(close(after, before), "{tag}: refusal keeps the predecessor");
            // Every cell carries the tangent fillet; the hole too when active.
            assert!(
                reason.contains("tangent"),
                "{tag}: refusal names the cause: {reason}"
            );
            if case == HoleCase::Active {
                assert!(
                    reason.contains("hole"),
                    "{tag}: refusal names the hole: {reason}"
                );
            }
        }
        other => panic!("{tag}: unexpected step {other:?}"),
    }
    wm.shutdown().await;
    line
}

/// The quoted ONECAD-243 reproduction, t = 2 after the suppressed Hole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onecad_243_exact_fixture_shell_t2() {
    if real_worker().is_none() {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    }
    cell_243(HoleCase::Suppressed, 2.0).await;
}

/// Cause isolation: (t ∈ {1, 1.5, 2, 3}) × (no hole ever, hole active, hole
/// suppressed), each through the real worker. Prints one MATRIX line per cell.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onecad_243_cause_matrix() {
    if real_worker().is_none() {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    }
    let mut lines = Vec::new();
    for case in [HoleCase::Never, HoleCase::Active, HoleCase::Suppressed] {
        for t in [1.0, 1.5, 2.0, 3.0] {
            lines.push(cell_243(case, t).await);
        }
    }
    eprintln!("{}", lines.join("\n"));
}

/// What the user sees of the 243 history once a regen has published.
#[derive(Debug, PartialEq)]
struct Seen {
    /// (Shell step, published volume in 1e-4 mm³).
    shell: (Option<StepState>, i64),
    /// (record, status, suppressed) of every other row, in history order.
    upstream: Vec<(String, FeatureStatus, bool)>,
}

async fn seen(rt: &DocumentRuntime, wm: &WorkerManager, rep: &RegenReport, body: BodyId) -> Seen {
    let state = published(rep, "243 history")
        .step_states
        .iter()
        .find(|(i, _)| *i == SHELL_STEP)
        .map(|(_, s)| s.clone());
    let volume = (exact_volume(wm, body).await * 1e4).round() as i64;
    let shell_id = rid(SHELL).to_string();
    let upstream = rt
        .projection()
        .features
        .into_iter()
        .filter(|f| f.id != shell_id)
        .map(|f| (f.id, f.status, f.suppressed))
        .collect();
    Seen {
        shell: (state, volume),
        upstream,
    }
}

/// Undo and Redo of the Shell, then save and reopen on a FRESH worker, all show the
/// outcome of the first run: the same step verdict, volume and upstream rows.
async fn undo_redo_reopen_243(bin: PathBuf, t: f64) {
    let wm = spawn_worker(bin.clone()).await;
    let mut rt = runtime_over(&wm);
    let (rep, body, before) = run_243(&mut rt, &wm, HoleCase::Suppressed, t).await;
    let first = seen(&rt, &wm, &rep, body).await;
    let after = exact_volume(&wm, body).await;
    match &first.shell.0 {
        Some(StepState::Valid) => {
            let (lo, hi) = removed_bounds(HoleCase::Suppressed, t);
            let removed = before - after;
            assert!(
                removed >= lo * (1.0 - 1e-6) && removed <= hi * (1.0 + 1e-6),
                "t={t}: Ok removed {removed}, oracle [{lo}, {hi}]"
            );
        }
        _ => assert!(close(after, before), "t={t}: predecessor kept"),
    }
    assert_eq!(first.upstream.len(), 4, "t={t}: the history is intact");
    assert!(row_status(&rt, HOLE).1, "t={t}: the Hole stays suppressed");
    assert_rows_ok(&rt, "after Shell", &[SKETCH, EXTRUDE, FILLET]);

    assert!(rt.undo().is_some(), "t={t}: the Shell is undoable");
    let rep = clean_regen(&mut rt).await;
    let undone = seen(&rt, &wm, &rep, body).await;
    assert_eq!(undone.shell.0, None, "t={t}: undo removes the Shell step");
    assert_eq!(undone.upstream, first.upstream, "t={t}: undo keeps history");
    let got = exact_volume(&wm, body).await;
    assert!(
        close(got, before),
        "t={t}: undo restores {before}, got {got}"
    );

    assert!(rt.redo().expect("redo ok").is_some(), "t={t}: redo");
    let rep = clean_regen(&mut rt).await;
    assert_eq!(seen(&rt, &wm, &rep, body).await, first, "t={t}: redo");

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("shell-243.onecad");
    let meta = SaveMeta {
        app_version: "0.1.0-test".into(),
        occt_fingerprint: None,
        created: "2026-12-22T00:00:00Z".into(),
        modified: "2026-12-22T00:00:00Z".into(),
    };
    rt.save(&path, meta).expect("save");
    wm.shutdown().await;

    let cold = spawn_worker(bin).await;
    let engine: Arc<dyn GeometryEngine> = Arc::new(cold.clone());
    let meshes: Arc<dyn MeshProvider> = Arc::new(cold.clone());
    let solver: Arc<dyn SolverEngine> = Arc::new(cold.clone());
    let mut reopened = DocumentRuntime::open(&path, engine, meshes, solver).expect("reopen");
    let rep = clean_regen(&mut reopened).await;
    assert_eq!(
        seen(&reopened, &cold, &rep, body).await,
        first,
        "t={t}: reopen replays the same outcome"
    );
    cold.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onecad_243_undo_redo_and_reopen_agree() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    for t in [1.0, 1.5, 2.0, 3.0] {
        undo_redo_reopen_243(bin.clone(), t).await;
    }
}
