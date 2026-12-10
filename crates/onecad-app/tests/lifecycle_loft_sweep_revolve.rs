//! Real-worker LIFECYCLE coverage for Loft, Sweep and boolean-mode Revolve through
//! the shared application services (`api::*` over the real OCCT worker).
//!
//! `loft_ops.rs`, `sweep_ops.rs`, `revolve_ops.rs` and `preview_revolve.rs` pin each
//! op's first build and selected edits; this suite walks one record per op through
//! its whole life:
//!
//! 1. create (with a kernel preview first: preview == commit on Fine meshes), checked
//!    against an INDEPENDENT analytic BRep volume;
//! 2. an upstream sketch-dimension edit;
//! 3. an edit of the op's own parameters (Revolve: angle, then Cut → Add);
//! 4. Undo → Redo;
//! 5. save → close → fresh process + fresh worker → reopen → the same oracle;
//! 6. one unsupported input → a NAMED refusal on both the edit-preview lane (head
//!    untouched, body intact) and the commit lane (failed step, then Undo restores).
//!
//! Every stage lands on a DIFFERENT analytic number, so a stage that silently did
//! nothing cannot pass. Oracles are platform-stable: BRep volumes against closed-form
//! prismatoid / Pappus / annulus volumes, worker refusal messages and reason codes —
//! never raw face/edge/vertex counts.
//!
//! * Loft: three axis-parallel squares sharing a corner on parallel XY datums, ruled,
//!   so each span is a prismatoid with `V = h/3·(a² + b² + ab)`.
//! * Sweep: a circle of radius `r` around a circular path of radius `R` (closed: the
//!   torus `2π²Rr²`; a `pathRange` of span `θ`: `θ·R·πr²`).
//! * Revolve: a rectangle `u∈[7,14] × v∈[8,12]` on XZ revolved about world Z into an
//!   extruded cylinder (radius `Rc`, height 20). Cut removes the annulus inside the
//!   cylinder, Add fuses the annulus outside it, both scaled by `angle/360`.
//!
//! Requires `ONECAD_WORKER_PATH`; never skips.
#[allow(dead_code)]
#[path = "native_plate_support/host.rs"]
mod host;

use std::f64::consts::PI;
use std::future::Future;
use std::path::{Path, PathBuf};

use host::Harness;
use onecad_app::{
    api,
    dto::{DocumentProjection, FeatureStatus},
    worker::wire::body_id_wire,
};
use onecad_core::{
    document::{
        datum::DatumPlane,
        record::{
            BooleanMode, ExtrudeMode, ExtrudeParams, KnownOperation, LoftParams, Operation,
            OperationRecord, RevolveParams, SweepParams, SweepPathRange,
        },
        refs::{AxisRef, SketchRegionRef},
        variables::Scalar,
    },
    edit::{EditCommand, SketchEditOp},
    ids::{BodyId, ConstraintId, DatumPlaneId, EntityId, RecordId, RegionId, SketchId},
    math::Vec2,
    regen::Lod,
    sketch::{Constraint, CurvePosition, Sketch, SketchAttachment, SketchEntity, WorldPlane},
};
use onecad_protocol::mesh::{MeshLimits, MeshView};
use uuid::Uuid;

/// Precedent from `loft_ops.rs` / `sweep_ops.rs`: BRep mass properties of these
/// analytic solids agree with the closed form far below this bound.
const VOLUME_TOL: f64 = 1e-5;
/// Preview and commit are tessellated from the same shape at the SAME Fine LOD,
/// so this is an equality bound, not a faceting allowance. Relative, so it is as
/// strict for the 20 mm³ torus as for the 5600 mm³ cylinder (`preview_revolve.rs`
/// uses an absolute 1.0 mm³ that would be 5% of the torus).
const PREVIEW_COMMIT_REL: f64 = 1e-6;
/// Precedent from `sweep_ops.rs`: the source-bounds tessellation envelope.
const MESH_BOUNDS_TOL: f64 = 0.15;

// ─────────────────────────────────────────────────────────────────────────────
// Phase runner: author and reopen run in separate processes with separate hosts
// ─────────────────────────────────────────────────────────────────────────────

/// Runs `test` once per phase in a fresh process; inside a child, returns its phase.
fn phase_of(test: &str, phases: [&str; 2]) -> Option<(String, PathBuf)> {
    host::required_worker();
    let phase = std::env::var("ONECAD_NATIVE_PLATE_TEST_PHASE").ok();
    if let Some(phase) = phase.filter(|p| phases.contains(&p.as_str())) {
        let root = std::env::var_os("ONECAD_NATIVE_PLATE_TEST_ROOT").unwrap();
        return Some((phase, PathBuf::from(root)));
    }
    let root = tempfile::tempdir().unwrap();
    for phase in phases {
        host::run_isolated_phase(root.path(), phase, test);
    }
    None
}

fn block_on(future: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future);
}

async fn new_document(root: &Path) -> Harness {
    let h = Harness::new(&root.join("author")).await;
    api::new_document(&h.state, h.host.clone()).await.unwrap();
    let worker = h.state.live_worker().unwrap();
    assert!(worker.wait_ready(std::time::Duration::from_secs(15)).await);
    h
}

async fn save(h: &Harness, file: &Path) {
    let outcome = api::save_document(
        &h.state,
        h.host.clone(),
        Some(file.to_string_lossy().into_owned()),
        None,
    )
    .await
    .unwrap();
    assert!(outcome.clean, "save must leave the document clean");
}

/// A fresh host + worker process opens `file`; every feature must replay `Ok`.
async fn reopen(root: &Path, file: &Path) -> Harness {
    let h = Harness::new(&root.join("reopen")).await;
    api::open_document(
        &h.state,
        h.host.clone(),
        file.to_string_lossy().into_owned(),
        None,
    )
    .await
    .unwrap();
    h.settled(&h.projection().await).await;
    h
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared edit / oracle helpers
// ─────────────────────────────────────────────────────────────────────────────

fn body_of(record: RecordId) -> BodyId {
    BodyId(record.0)
}

async fn apply(h: &Harness, command: EditCommand) -> DocumentProjection {
    let response = api::apply_operation(&h.state, h.host.clone(), vec![command], None)
        .await
        .unwrap();
    h.settled(&response.projection).await
}

async fn add_op(h: &Harness, record: RecordId, step: u32, name: &str, op: Operation) {
    let record = OperationRecord::new(record, step, name, op);
    apply(
        h,
        EditCommand::AddOperation {
            record,
            at_cursor: true,
        },
    )
    .await;
}

/// The exact BRep volume (`BRepGProp`) of `body` at the head.
async fn brep_volume(h: &Harness, body: BodyId) -> f64 {
    api::query_mass_properties(&h.state, body_id_wire(body), None)
        .await
        .unwrap()
        .volume
}

async fn assert_volume(h: &Harness, body: BodyId, expected: f64, label: &str) {
    let actual = brep_volume(h, body).await;
    eprintln!("{label}: BRep volume {actual:.6}, analytic {expected:.6}");
    assert!(
        (actual - expected).abs() < VOLUME_TOL,
        "{label}: BRep volume {actual} vs analytic {expected}"
    );
}

/// Divergence-theorem volume and bbox of a closed MESH1 triangle soup.
fn mesh_volume_bbox(bytes: &[u8]) -> (f64, [f64; 3], [f64; 3]) {
    let mesh = MeshView::decode(bytes, MeshLimits::default()).unwrap();
    assert!(mesh.header().triangle_count > 0);
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    let mut vol6 = 0.0;
    for t in 0..mesh.header().triangle_count as usize {
        let [a, b, c] = mesh.triangle(t).unwrap().map(|v| {
            let p = mesh.position(v as usize).unwrap();
            [f64::from(p[0]), f64::from(p[1]), f64::from(p[2])]
        });
        for p in [a, b, c] {
            for i in 0..3 {
                lo[i] = lo[i].min(p[i]);
                hi[i] = hi[i].max(p[i]);
            }
        }
        vol6 += a[0] * (b[1] * c[2] - b[2] * c[1])
            + a[1] * (b[2] * c[0] - b[0] * c[2])
            + a[2] * (b[0] * c[1] - b[1] * c[0]);
    }
    ((vol6 / 6.0).abs(), lo, hi)
}

async fn committed_mesh(h: &Harness, body: BodyId) -> Vec<u8> {
    api::get_mesh(&h.state, body.to_string(), "fine".into(), None, None)
        .await
        .unwrap()
}

/// Previews `op` as the NEW record `record` against the head; the head must not
/// move. Returns the Fine MESH1 of the previewed `body`.
async fn preview_new(h: &Harness, op: Operation, record: RecordId, body: BodyId) -> Vec<u8> {
    let before = h.projection().await;
    let scope = api::preview_context(&h.state).await.unwrap();
    let result = api::preview_operation(
        &h.state,
        op,
        record,
        None,
        Some(scope.snapshot_id),
        Lod::Fine,
    )
    .await
    .unwrap();
    let after = h.projection().await;
    assert_eq!(before.revision, after.revision, "preview moved the head");
    assert_eq!(before.features, after.features, "preview changed features");
    assert!(result.needs_repair.is_empty(), "{:?}", result.needs_repair);
    let key = body.0.to_string();
    let found = result.bodies.iter().find(|b| b.body_id.contains(&key));
    let ids: Vec<_> = result.bodies.iter().map(|b| &b.body_id).collect();
    found
        .unwrap_or_else(|| panic!("preview lacks {key}: {ids:?}"))
        .mesh
        .clone()
}

/// The committed Fine mesh of `body` encloses the volume the preview promised.
async fn assert_preview_is_commit(h: &Harness, body: BodyId, preview: &[u8]) {
    let (pv, _, _) = mesh_volume_bbox(preview);
    let (cv, _, _) = mesh_volume_bbox(&committed_mesh(h, body).await);
    eprintln!("preview mesh volume {pv:.4} vs commit {cv:.4}");
    assert!(
        (pv - cv).abs() <= PREVIEW_COMMIT_REL * cv,
        "preview {pv} and commit {cv} must agree"
    );
}

/// An op-parameter edit: the edit preview is Ready and the commit regenerates.
async fn update(h: &Harness, record: RecordId, op: Operation) {
    let scope = api::preview_context(&h.state).await.unwrap();
    let result = api::preview_existing_edit(&h.state, scope, record, op.clone(), Lod::Fine)
        .await
        .unwrap();
    assert_eq!(result.outcome, api::EditPreviewOutcome::Ready);
    apply(h, EditCommand::UpdateOperationParams { record, op }).await;
}

async fn undo(h: &Harness) {
    let projection = api::undo(&h.state, h.host.clone()).await.unwrap();
    h.settled(&projection).await;
}

async fn redo(h: &Harness) {
    let projection = api::redo(&h.state, h.host.clone()).await.unwrap();
    h.settled(&projection).await;
}

/// A worker refusal is named when a diagnostic carries `code` (the §8 code, or
/// the op's §7.3 diagnostic code) and the step message carries `text`.
fn names(
    message: &str,
    diagnostics: &[onecad_core::regen::Diagnostic],
    (code, text): (&str, &str),
) -> bool {
    message.contains(text) && diagnostics.iter().any(|d| d.code == code)
}

/// `bad` is refused by name on the edit-preview lane (head and body untouched),
/// then on the commit lane (failed step, `Error` row); Undo restores `intact`.
async fn refuse_by_name(
    h: &Harness,
    record: RecordId,
    bad: Operation,
    needle: (&str, &str),
    (body, intact): (BodyId, f64),
) {
    let before = h.projection().await;
    let scope = api::preview_context(&h.state).await.unwrap();
    let preview = api::preview_existing_edit(&h.state, scope, record, bad.clone(), Lod::Fine)
        .await
        .unwrap();
    eprintln!("refusal preview: {:?}", preview.outcome);
    match &preview.outcome {
        api::EditPreviewOutcome::EditedFailed {
            message,
            diagnostics,
            needs_repair: false,
        } => assert!(
            names(message, diagnostics, needle),
            "{message} / {diagnostics:?}"
        ),
        other => panic!("expected a named EditedFailed, got {other:?}"),
    }
    assert_eq!(h.projection().await.revision, before.revision);
    assert_volume(h, body, intact, "body intact after refused preview").await;

    let response = api::apply_operation(
        &h.state,
        h.host.clone(),
        vec![EditCommand::UpdateOperationParams { record, op: bad }],
        None,
    )
    .await
    .unwrap();
    let report = h.terminal(&response.projection).await;
    eprintln!("refusal commit: {report:?}");
    let failed = report
        .failed_steps
        .iter()
        .find(|f| f.record_id == record.to_string())
        .unwrap_or_else(|| panic!("the edited step must fail: {report:?}"));
    assert!(
        names(&failed.message, &failed.diagnostics, needle),
        "{failed:?}"
    );
    let row = h.projection().await.features;
    let row = row.iter().find(|f| f.id == record.to_string()).unwrap();
    assert_eq!(row.status, FeatureStatus::Error, "{row:?}");
    undo(h).await;
    assert_volume(h, body, intact, "undo of the refused edit").await;
}

// ─────────────────────────────────────────────────────────────────────────────
// Sketch authoring through the production enter / upsert / finish flow
// ─────────────────────────────────────────────────────────────────────────────

/// An empty sketch on a datum offset `offset` from the named world plane `base`.
async fn datum_sketch(h: &Harness, id: Uuid, base: &str, offset: f64) -> Sketch {
    let datum = DatumPlaneId(id);
    let plane = DatumPlane::offset_from_plane(datum, format!("{base}+{offset}"), base, offset);
    api::apply_edit_command(
        &h.state,
        h.host.clone(),
        EditCommand::AddDatumPlane { datum: plane },
    )
    .await
    .unwrap();
    Sketch::new(
        SketchId(id),
        format!("Sketch on {base}+{offset}"),
        SketchAttachment::Datum { datum },
    )
}

/// Adds `sketch`, draws `ops` and finishes it; the sketch must have one region,
/// bound by exact id with `anchor` as its containing-cell witness.
async fn sketch_region(
    h: &Harness,
    sketch: Sketch,
    ops: Vec<SketchEditOp>,
    anchor: [f64; 2],
) -> SketchRegionRef {
    let id = sketch.id;
    api::apply_edit_command(&h.state, h.host.clone(), EditCommand::AddSketch { sketch })
        .await
        .unwrap();
    api::enter_sketch(&h.state, h.host.clone(), id.to_string(), Some(true))
        .await
        .unwrap();
    api::sketch_upsert(&h.state, h.host.clone(), id.to_string(), ops)
        .await
        .unwrap();
    let finish = api::finish_sketch(&h.state, h.host.clone(), id.to_string())
        .await
        .unwrap();
    h.settled(&h.projection().await).await;
    assert_eq!(finish.regions.len(), 1, "one closed region in {id}");
    SketchRegionRef {
        sketch: id,
        region: RegionId::new(&finish.regions[0].region_id),
        region_identity_version: Some(finish.region_identity_version),
        region_anchor: Some(anchor),
        extra: Default::default(),
    }
}

/// An upstream edit: re-enter `sketch`, set the dimensions, finish; every
/// dependent feature must regenerate `Ok`.
async fn set_dimensions(h: &Harness, sketch: SketchId, dims: &[(ConstraintId, f64)]) {
    let enter = api::enter_sketch_with_completion(
        &h.state,
        h.host.clone(),
        sketch.to_string(),
        Some(false),
    )
    .await
    .unwrap();
    enter.result.unwrap();
    if enter.regen_expected {
        h.settled(&enter.projection).await;
    }
    let ops = dims
        .iter()
        .map(|&(constraint, value)| SketchEditOp::SetDimension {
            constraint,
            value: Scalar::new(value),
        })
        .collect();
    let update =
        api::sketch_upsert_with_completion(&h.state, h.host.clone(), sketch.to_string(), ops)
            .await
            .unwrap();
    update.result.unwrap();
    if update.regen_expected {
        h.settled(&update.projection).await;
    }
    let finish = api::finish_sketch_with_completion(&h.state, h.host.clone(), sketch.to_string())
        .await
        .unwrap();
    finish.result.unwrap();
    if finish.regen_expected {
        h.settled(&finish.projection).await;
    }
}

fn entity(base: u128, n: u128) -> EntityId {
    EntityId(Uuid::from_u128(base + n))
}

fn constraint(base: u128, n: u128) -> ConstraintId {
    ConstraintId(Uuid::from_u128(base + 0x40 + n))
}

/// The two dimensions of [`rect_ops`]: width (u) and height (v).
fn rect_dims(base: u128) -> (ConstraintId, ConstraintId) {
    (constraint(base, 10), constraint(base, 11))
}

fn upsert_ops(scratch: &Sketch) -> Vec<SketchEditOp> {
    let entities = scratch.entities().iter().cloned();
    let constraints = scratch.constraints().iter().cloned();
    entities
        .map(|entity| SketchEditOp::AddEntity { entity })
        .chain(constraints.map(|constraint| SketchEditOp::AddConstraint { constraint }))
        .collect()
}

/// A fully constrained axis-aligned `w × h` rectangle with its corner fixed at
/// `(u0, v0)`, dimensioned by [`rect_dims`] (shape of `revolve_ops.rs::rect_sketch`).
fn rect_sketch(base: u128, (u0, v0): (f64, f64), w: f64, h: f64) -> Sketch {
    let any = CurvePosition::Arbitrary;
    let mut sk = Sketch::on_world_plane(SketchId(Uuid::nil()), "scratch", WorldPlane::XY);
    let corners = [(u0, v0), (u0 + w, v0), (u0 + w, v0 + h), (u0, v0 + h)];
    for side in 0..4u128 {
        let (s, e) = (corners[side as usize], corners[(side as usize + 1) % 4]);
        for (k, (u, v)) in [(0, s), (1, e)] {
            let at = Vec2::new_unchecked(u, v);
            sk.add_entity(SketchEntity::point(
                entity(base, 2 * side + k),
                at,
                false,
                false,
            ))
            .unwrap();
        }
        let (start, end) = (entity(base, 2 * side), entity(base, 2 * side + 1));
        sk.add_entity(SketchEntity::line(
            entity(base, 0x10 + side),
            start,
            end,
            false,
        ))
        .unwrap();
    }
    // Side k ends where side k+1 starts; added once every point exists.
    for side in 0..4u128 {
        sk.add_constraint(Constraint::Coincident {
            id: constraint(base, 1 + side),
            point1: entity(base, 2 * side + 1),
            point2: entity(base, (2 * side + 2) % 8),
            point1_position: any,
            point2_position: any,
        })
        .unwrap();
    }
    for (n, line) in [(5, 0), (6, 2)] {
        let line = entity(base, 0x10 + line);
        sk.add_constraint(Constraint::Horizontal {
            id: constraint(base, n),
            line,
        })
        .unwrap();
    }
    for (n, line) in [(7, 1), (8, 3)] {
        let line = entity(base, 0x10 + line);
        sk.add_constraint(Constraint::Vertical {
            id: constraint(base, n),
            line,
        })
        .unwrap();
    }
    dimension_rect(&mut sk, base, (u0, v0), w, h);
    sk
}

/// Pins corner 0 and adds the width/height dimensions an upstream edit changes.
fn dimension_rect(sk: &mut Sketch, base: u128, (u0, v0): (f64, f64), w: f64, h: f64) {
    let any = CurvePosition::Arbitrary;
    let at = Vec2::new_unchecked(u0, v0);
    let fixed = Constraint::Fixed {
        id: constraint(base, 9),
        point: entity(base, 0),
        point_position: any,
        at,
    };
    sk.add_constraint(fixed).unwrap();
    let (width, height) = rect_dims(base);
    sk.add_constraint(Constraint::HorizontalDistance {
        id: width,
        point1: entity(base, 0),
        point1_position: any,
        point2: entity(base, 1),
        point2_position: any,
        value: Scalar::new(w),
    })
    .unwrap();
    sk.add_constraint(Constraint::VerticalDistance {
        id: height,
        point1: entity(base, 2),
        point1_position: any,
        point2: entity(base, 3),
        point2_position: any,
        value: Scalar::new(h),
    })
    .unwrap();
}

/// Adds a fixed CONSTRUCTION line at constant `u` spanning `v0..v1` to `sk`.
/// Construction geometry joins no region (LoopDetector excludes it), yet it is a
/// resolvable `SketchLine` for a revolve axis. Returns the line id.
fn add_axis_line(sk: &mut Sketch, base: u128, u: f64, (v0, v1): (f64, f64)) -> EntityId {
    let (start, end, line) = (entity(base, 0), entity(base, 1), entity(base, 2));
    for (n, (point, v)) in [(0, (start, v0)), (1, (end, v1))] {
        let at = Vec2::new_unchecked(u, v);
        sk.add_entity(SketchEntity::point(point, at, true, false))
            .unwrap();
        let fixed = Constraint::Fixed {
            id: constraint(base, n),
            point,
            point_position: CurvePosition::Arbitrary,
            at,
        };
        sk.add_constraint(fixed).unwrap();
    }
    sk.add_entity(SketchEntity::line(line, start, end, true))
        .unwrap();
    line
}

/// A fixed-centre circle with a radius dimension `constraint(base, 1)`.
fn circle_ops(base: u128, center: [f64; 2], radius: f64) -> Vec<SketchEditOp> {
    let (point, circle) = (entity(base, 0), entity(base, 1));
    let at = Vec2::new_unchecked(center[0], center[1]);
    vec![
        SketchEditOp::AddEntity {
            entity: SketchEntity::point(point, at, false, false),
        },
        SketchEditOp::AddEntity {
            entity: SketchEntity::circle(circle, point, radius, false).unwrap(),
        },
        SketchEditOp::AddConstraint {
            constraint: Constraint::Fixed {
                id: constraint(base, 0),
                point,
                point_position: CurvePosition::Arbitrary,
                at,
            },
        },
        SketchEditOp::AddConstraint {
            constraint: Constraint::Radius {
                id: constraint(base, 1),
                entity: circle,
                value: Scalar::new(radius),
            },
        },
    ]
}

// ─────────────────────────────────────────────────────────────────────────────
// Loft: ruled squares on parallel datums
// ─────────────────────────────────────────────────────────────────────────────

const LOFT_SIDES: [f64; 3] = [10.0, 8.0, 4.0];
const LOFT_Z: [f64; 3] = [0.0, 6.0, 12.0];
const LOFT_EDITED_MIDDLE: f64 = 9.0;

fn loft_id(n: u128) -> Uuid {
    Uuid::from_u128(0x1f70_0000 + n)
}

fn loft_record() -> RecordId {
    RecordId(loft_id(0x10))
}

fn loft_section_base(n: u128) -> u128 {
    0x1f70_1000 + n * 0x100
}

/// Volume of a ruled loft between parallel squares sharing a corner and edge
/// directions: each span is a prismatoid with square mid-section `((a+b)/2)²`, so
/// `V = h/6·(a² + b² + (a+b)²) = h/3·(a² + b² + ab)`.
fn loft_volume(sections: &[(f64, f64)]) -> f64 {
    sections
        .windows(2)
        .map(|w| {
            let ((z0, a), (z1, b)) = (w[0], w[1]);
            (z1 - z0) / 3.0 * (a * a + b * b + a * b)
        })
        .sum()
}

fn loft_op(profiles: Vec<SketchRegionRef>, mode: BooleanMode) -> Operation {
    Operation::Known(KnownOperation::Loft(LoftParams {
        profiles,
        is_solid: true,
        is_ruled: true,
        boolean_mode: mode,
        extra: Default::default(),
    }))
}

async fn loft_sections(h: &Harness) -> Vec<SketchRegionRef> {
    let mut profiles = Vec::new();
    for n in 0..3u128 {
        let sketch = datum_sketch(h, loft_id(n + 1), "XY", LOFT_Z[n as usize]).await;
        let side = LOFT_SIDES[n as usize];
        let ops = upsert_ops(&rect_sketch(loft_section_base(n), (0.0, 0.0), side, side));
        // A corner-anchored square always contains (0.5, 0.5) at every size used.
        profiles.push(sketch_region(h, sketch, ops, [0.5, 0.5]).await);
    }
    profiles
}

/// A square on a YZ datum, authored BEFORE the Loft so a candidate may use it;
/// its plane is perpendicular to every XY section.
async fn skew_section(h: &Harness) -> SketchRegionRef {
    let side = LOFT_SIDES[2];
    let sketch = datum_sketch(h, loft_id(4), "YZ", 20.0).await;
    let ops = upsert_ops(&rect_sketch(loft_section_base(3), (0.0, 0.0), side, side));
    sketch_region(h, sketch, ops, [0.5, 0.5]).await
}

async fn set_loft_middle(h: &Harness, side: f64) {
    let (w, hgt) = rect_dims(loft_section_base(1));
    set_dimensions(h, SketchId(loft_id(2)), &[(w, side), (hgt, side)]).await;
}

fn three(middle: f64) -> f64 {
    let s = LOFT_SIDES;
    loft_volume(&[(LOFT_Z[0], s[0]), (LOFT_Z[1], middle), (LOFT_Z[2], s[2])])
}

fn two_outer() -> f64 {
    loft_volume(&[(LOFT_Z[0], LOFT_SIDES[0]), (LOFT_Z[2], LOFT_SIDES[2])])
}

async fn loft_author(root: &Path) {
    let h = new_document(root).await;
    let profiles = loft_sections(&h).await;
    let skew = skew_section(&h).await;
    let body = body_of(loft_record());
    let op = loft_op(profiles.clone(), BooleanMode::NewBody);
    let preview = preview_new(&h, op.clone(), loft_record(), body).await;
    add_op(&h, loft_record(), 3, "Loft", op).await;
    assert_volume(&h, body, three(LOFT_SIDES[1]), "loft create").await;
    assert_preview_is_commit(&h, body, &preview).await;

    set_loft_middle(&h, LOFT_EDITED_MIDDLE).await;
    assert_volume(&h, body, three(LOFT_EDITED_MIDDLE), "loft upstream edit").await;

    let outer = vec![profiles[0].clone(), profiles[2].clone()];
    update(&h, loft_record(), loft_op(outer, BooleanMode::NewBody)).await;
    assert_volume(&h, body, two_outer(), "loft drops its middle section").await;

    undo(&h).await;
    assert_volume(&h, body, three(LOFT_EDITED_MIDDLE), "loft undo").await;
    redo(&h).await;
    assert_volume(&h, body, two_outer(), "loft redo").await;
    // A section on a perpendicular plane passes Rust validation; the worker
    // refuses it UNSUPPORTED by name (§7.3: nonparallel planes).
    let bad = loft_op(
        vec![profiles[0].clone(), profiles[2].clone(), skew],
        BooleanMode::NewBody,
    );
    let needle = ("UNSUPPORTED", "Loft: section planes must be parallel");
    refuse_by_name(&h, loft_record(), bad, needle, (body, two_outer())).await;
    save(&h, &root.join("loft.onecad")).await;
    h.close().await;
}

async fn loft_reopen(root: &Path) {
    let h = reopen(root, &root.join("loft.onecad")).await;
    let body = body_of(loft_record());
    assert_volume(&h, body, two_outer(), "loft reopen").await;
    let record = api::get_operation_record(&h.state, loft_record())
        .await
        .unwrap();
    let Operation::Known(KnownOperation::Loft(params)) = record.op else {
        panic!("stored Loft");
    };
    assert_eq!(params.profiles.len(), 2);
    // §7.3: only solid NewBody is supported. Rust's record validation refuses an
    // Add before the worker could, so neither lane ever stores it.
    let add = loft_op(params.profiles, BooleanMode::Add);
    let needle = "Loft supports solid NewBody results only";
    rust_refuses(&h, loft_record(), add, needle, (body, two_outer())).await;
    h.close().await;
}

/// Rust record validation rejects `bad` by name on both the edit-preview and the
/// commit lane; the head never moves and `body` keeps its volume.
async fn rust_refuses(
    h: &Harness,
    record: RecordId,
    bad: Operation,
    needle: &str,
    (body, intact): (BodyId, f64),
) {
    let before = h.projection().await;
    let scope = api::preview_context(&h.state).await.unwrap();
    let preview = api::preview_existing_edit(&h.state, scope, record, bad.clone(), Lod::Fine).await;
    let error = format!("{:?}", preview.expect_err("the edit preview must refuse"));
    assert!(error.contains(needle), "{error}");
    let command = EditCommand::UpdateOperationParams { record, op: bad };
    let commit = api::apply_operation(&h.state, h.host.clone(), vec![command], None).await;
    let error = format!("{:?}", commit.expect_err("the commit must refuse"));
    assert!(error.contains(needle), "{error}");
    assert_eq!(h.projection().await.revision, before.revision);
    assert_volume(h, body, intact, "body intact after Rust refusal").await;
}

#[test]
fn loft_lifecycle_create_upstream_param_history_reopen_refusal() {
    let test = "loft_lifecycle_create_upstream_param_history_reopen_refusal";
    if let Some((phase, root)) = phase_of(test, ["loft-author", "loft-reopen"]) {
        block_on(async move {
            match phase.as_str() {
                "loft-author" => loft_author(&root).await,
                _ => loft_reopen(&root).await,
            }
        });
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Sweep: circle along a circular path (closed torus, then a bounded interval)
// ─────────────────────────────────────────────────────────────────────────────

const PATH_R: f64 = 4.0;
const SECTION_R: f64 = 0.5;
const SECTION_EDITED_R: f64 = 0.6;
/// Path sketch on XY: parameter θ sits at `R·(cosθ·x̂ + sinθ·ŷ)` with x̂ = world +Y
/// and ŷ = world −X (SCHEMA §7.3 path basis; `sketch/plane.rs`). The section
/// centre is world +X (θ = −π/2), so the half interval starts there.
const HALF_RANGE: (f64, f64) = (-PI / 2.0, PI / 2.0);

fn sweep_id(n: u128) -> Uuid {
    Uuid::from_u128(0x5e70_0000 + n)
}

fn sweep_record() -> RecordId {
    RecordId(sweep_id(0x10))
}

/// Pappus: a disc of radius `r` swept `span` radians around radius `PATH_R`.
fn sweep_volume(r: f64, span: f64) -> f64 {
    span * PATH_R * PI * r * r
}

fn sweep_op(
    path: SketchId,
    profile: SketchRegionRef,
    range: Option<(f64, f64)>,
    mode: BooleanMode,
) -> Operation {
    Operation::Known(KnownOperation::Sweep(SweepParams {
        profile: Some(profile),
        path_sketch: Some(path),
        path_edge: None,
        path_range: range.map(|(start_radians, end_radians)| SweepPathRange {
            start_radians,
            end_radians,
        }),
        boolean_mode: mode,
        extra: Default::default(),
    }))
}

/// The path circle on XY and the section circle on the YZ datum, as in
/// `sweep_ops.rs`: YZ local +X is world −X, so local `(−R, 0)` is world `(R,0,0)`.
async fn sweep_sketches(h: &Harness) -> (SketchId, SketchRegionRef) {
    let path = SketchId(sweep_id(1));
    let path_sketch = Sketch::on_world_plane(path, "Path", WorldPlane::XY);
    let ops = circle_ops(0x5e70_1000, [0.0, 0.0], PATH_R);
    sketch_region(h, path_sketch, ops, [0.0, 0.0]).await;
    let section = datum_sketch(h, sweep_id(2), "YZ", 0.0).await;
    let ops = circle_ops(0x5e70_2000, [-PATH_R, 0.0], SECTION_R);
    (path, sketch_region(h, section, ops, [-PATH_R, 0.0]).await)
}

/// A unit square around the section centre on its own YZ datum, authored BEFORE
/// the Sweep so a candidate may reference it.
async fn square_section(h: &Harness) -> SketchRegionRef {
    let sketch = datum_sketch(h, sweep_id(3), "YZ", 0.0).await;
    let square = rect_sketch(0x5e70_3000, (-PATH_R - 0.5, -0.5), 1.0, 1.0);
    sketch_region(h, sketch, upsert_ops(&square), [-PATH_R, 0.0]).await
}

async fn assert_section_bounds(h: &Harness, body: BodyId, r: f64) {
    let (_, lo, hi) = mesh_volume_bbox(&committed_mesh(h, body).await);
    let expected = [PATH_R + r, PATH_R + r, r];
    for i in 0..3 {
        assert!(
            (lo[i] + expected[i]).abs() <= MESH_BOUNDS_TOL,
            "axis {i}: {lo:?}"
        );
        assert!(
            (hi[i] - expected[i]).abs() <= MESH_BOUNDS_TOL,
            "axis {i}: {hi:?}"
        );
    }
}

async fn sweep_author(root: &Path) {
    let h = new_document(root).await;
    let (path, profile) = sweep_sketches(&h).await;
    let square = square_section(&h).await;
    let body = body_of(sweep_record());
    let op = sweep_op(path, profile.clone(), None, BooleanMode::NewBody);
    let preview = preview_new(&h, op.clone(), sweep_record(), body).await;
    add_op(&h, sweep_record(), 2, "Sweep", op).await;
    assert_volume(&h, body, sweep_volume(SECTION_R, 2.0 * PI), "sweep create").await;
    assert_section_bounds(&h, body, SECTION_R).await;
    assert_preview_is_commit(&h, body, &preview).await;

    let section = SketchId(sweep_id(2));
    set_dimensions(
        &h,
        section,
        &[(constraint(0x5e70_2000, 1), SECTION_EDITED_R)],
    )
    .await;
    let torus = sweep_volume(SECTION_EDITED_R, 2.0 * PI);
    assert_volume(&h, body, torus, "sweep upstream edit").await;

    let half = sweep_op(path, profile, Some(HALF_RANGE), BooleanMode::NewBody);
    update(&h, sweep_record(), half).await;
    let half = sweep_volume(SECTION_EDITED_R, PI);
    assert_volume(&h, body, half, "sweep bounded interval").await;

    undo(&h).await;
    assert_volume(&h, body, torus, "sweep undo").await;
    redo(&h).await;
    assert_volume(&h, body, half, "sweep redo").await;
    // §7.3: the section must be one closed circular edge; a square refuses
    // UNSUPPORTED by name before any kernel construction.
    let bad = sweep_op(path, square, Some(HALF_RANGE), BooleanMode::NewBody);
    let needle = ("UNSUPPORTED", "Sweep: exactly one analytic edge required");
    refuse_by_name(&h, sweep_record(), bad, needle, (body, half)).await;
    save(&h, &root.join("sweep.onecad")).await;
    h.close().await;
}

async fn sweep_reopen(root: &Path) {
    let h = reopen(root, &root.join("sweep.onecad")).await;
    let body = body_of(sweep_record());
    let half = sweep_volume(SECTION_EDITED_R, PI);
    assert_volume(&h, body, half, "sweep reopen").await;
    let record = api::get_operation_record(&h.state, sweep_record())
        .await
        .unwrap();
    let Operation::Known(KnownOperation::Sweep(params)) = record.op else {
        panic!("stored Sweep");
    };
    let range = params.path_range.expect("pathRange persists");
    assert_eq!((range.start_radians, range.end_radians), HALF_RANGE);
    // §7.3: Boolean modes other than NewBody are refused UNSUPPORTED by name.
    let (path, profile) = (params.path_sketch.unwrap(), params.profile.unwrap());
    let bad = sweep_op(path, profile, Some(HALF_RANGE), BooleanMode::Add);
    let needle = ("UNSUPPORTED", "Sweep: only NewBody is supported");
    refuse_by_name(&h, sweep_record(), bad, needle, (body, half)).await;
    h.close().await;
}

#[test]
fn sweep_lifecycle_create_upstream_param_history_reopen_refusal() {
    let test = "sweep_lifecycle_create_upstream_param_history_reopen_refusal";
    if let Some((phase, root)) = phase_of(test, ["sweep-author", "sweep-reopen"]) {
        block_on(async move {
            match phase.as_str() {
                "sweep-author" => sweep_author(&root).await,
                _ => sweep_reopen(&root).await,
            }
        });
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Revolve Cut / Add into an extruded cylinder
// ─────────────────────────────────────────────────────────────────────────────

const CYL_R: f64 = 10.0;
const CYL_EDITED_R: f64 = 11.0;
const CYL_H: f64 = 20.0;
/// Profile on XZ (local u → world +Y, local v → world +Z): `u ∈ [7, 14]`,
/// `v ∈ [8, 12]`, revolved about the world Z axis (`u = 0`).
const RING: (f64, f64) = (7.0, 14.0);
const RING_Z: (f64, f64) = (8.0, 12.0);

fn rev_id(n: u128) -> Uuid {
    Uuid::from_u128(0x7e70_0000 + n)
}

fn extrude_record() -> RecordId {
    RecordId(rev_id(0x10))
}

fn revolve_record() -> RecordId {
    RecordId(rev_id(0x11))
}

const PROFILE_BASE: u128 = 0x7e70_2000;
const AXIS_BASE: u128 = 0x7e70_3000;
/// A second construction line at `u = 10.5`, inside the profile: as an axis it
/// crosses the profile and must be refused by reason code.
const CROSSING_BASE: u128 = 0x7e70_4000;

fn cylinder(r: f64) -> f64 {
    PI * r * r * CYL_H
}

/// `angle/360` of the annulus between radii `a < b` over the ring's height.
fn annulus(a: f64, b: f64, angle: f64) -> f64 {
    angle / 360.0 * PI * (b * b - a * a) * (RING_Z.1 - RING_Z.0)
}

/// Cut removes the ring inside the cylinder; Add fuses the ring outside it.
fn revolved(r: f64, angle: f64, mode: BooleanMode) -> f64 {
    match mode {
        BooleanMode::Cut => cylinder(r) - annulus(RING.0, r, angle),
        BooleanMode::Add => cylinder(r) + annulus(r, RING.1, angle),
        other => panic!("no oracle for {other:?}"),
    }
}

fn extrude_op(profile: SketchRegionRef) -> Operation {
    Operation::Known(KnownOperation::Extrude(ExtrudeParams {
        profile: Some(profile),
        distance: Scalar::new(CYL_H),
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

fn revolve_op(
    profile: SketchRegionRef,
    axis: EntityId,
    angle: f64,
    mode: BooleanMode,
) -> Operation {
    let sketch = profile.sketch;
    Operation::Known(KnownOperation::Revolve(RevolveParams {
        profile: Some(profile),
        angle_deg: Scalar::new(angle),
        axis: Some(AxisRef::SketchLine {
            sketch,
            line: axis,
            extra: Default::default(),
        }),
        boolean_mode: mode,
        target_body: Some(body_of(extrude_record())),
        extra: Default::default(),
    }))
}

/// The cylinder (circle on XY, extruded) and the revolve profile sketch on XZ.
async fn revolve_inputs(h: &Harness) -> SketchRegionRef {
    let base = SketchId(rev_id(1));
    let sketch = Sketch::on_world_plane(base, "Cylinder", WorldPlane::XY);
    let disc = sketch_region(
        h,
        sketch,
        circle_ops(0x7e70_1000, [0.0, 0.0], CYL_R),
        [0.0, 0.0],
    )
    .await;
    add_op(h, extrude_record(), 1, "Cylinder", extrude_op(disc)).await;
    assert_volume(h, body_of(extrude_record()), cylinder(CYL_R), "cylinder").await;

    let mut scratch = rect_sketch(
        PROFILE_BASE,
        (RING.0, RING_Z.0),
        RING.1 - RING.0,
        RING_Z.1 - RING_Z.0,
    );
    add_axis_line(&mut scratch, AXIS_BASE, 0.0, (-5.0, 30.0));
    add_axis_line(&mut scratch, CROSSING_BASE, 10.5, (-5.0, 30.0));
    let profile = Sketch::on_world_plane(SketchId(rev_id(2)), "Ring", WorldPlane::XZ);
    let anchor = [(RING.0 + RING.1) / 2.0, (RING_Z.0 + RING_Z.1) / 2.0];
    sketch_region(h, profile, upsert_ops(&scratch), anchor).await
}

fn axis() -> EntityId {
    entity(AXIS_BASE, 2)
}

async fn revolve_author(root: &Path) {
    let h = new_document(root).await;
    let profile = revolve_inputs(&h).await;
    let body = body_of(extrude_record());
    let op = revolve_op(profile.clone(), axis(), 360.0, BooleanMode::Cut);
    let preview = preview_new(&h, op.clone(), revolve_record(), body).await;
    add_op(&h, revolve_record(), 3, "Revolve", op).await;
    let cut = revolved(CYL_R, 360.0, BooleanMode::Cut);
    assert_volume(&h, body, cut, "revolve cut create").await;
    assert_preview_is_commit(&h, body, &preview).await;

    let radius = constraint(0x7e70_1000, 1);
    set_dimensions(&h, SketchId(rev_id(1)), &[(radius, CYL_EDITED_R)]).await;
    let cut = revolved(CYL_EDITED_R, 360.0, BooleanMode::Cut);
    assert_volume(&h, body, cut, "revolve upstream radius").await;

    update(
        &h,
        revolve_record(),
        revolve_op(profile.clone(), axis(), 180.0, BooleanMode::Cut),
    )
    .await;
    let half_cut = revolved(CYL_EDITED_R, 180.0, BooleanMode::Cut);
    assert_volume(&h, body, half_cut, "revolve angle edit").await;

    update(
        &h,
        revolve_record(),
        revolve_op(profile, axis(), 180.0, BooleanMode::Add),
    )
    .await;
    let half_add = revolved(CYL_EDITED_R, 180.0, BooleanMode::Add);
    assert_volume(&h, body, half_add, "revolve Cut → Add").await;
    // Frame check: the half ring starts and ends on the XZ sketch plane (world
    // x = 0) at world y = ±14, so the fused body spans exactly y ∈ [−14, 14].
    let (_, lo, hi) = mesh_volume_bbox(&committed_mesh(&h, body).await);
    assert!((lo[1] + RING.1).abs() <= MESH_BOUNDS_TOL && (hi[1] - RING.1).abs() <= MESH_BOUNDS_TOL);

    undo(&h).await;
    assert_volume(&h, body, half_cut, "revolve undo").await;
    redo(&h).await;
    assert_volume(&h, body, half_add, "revolve redo").await;
    save(&h, &root.join("revolve.onecad")).await;
    h.close().await;
}

async fn revolve_reopen(root: &Path) {
    let h = reopen(root, &root.join("revolve.onecad")).await;
    let body = body_of(extrude_record());
    let half_add = revolved(CYL_EDITED_R, 180.0, BooleanMode::Add);
    assert_volume(&h, body, half_add, "revolve reopen").await;
    let record = api::get_operation_record(&h.state, revolve_record())
        .await
        .unwrap();
    let Operation::Known(KnownOperation::Revolve(params)) = record.op else {
        panic!("stored Revolve");
    };
    assert_eq!(params.boolean_mode, BooleanMode::Add);
    // An axis through the profile is refused before any kernel work (§7.3 Revolve).
    let crossing = entity(CROSSING_BASE, 2);
    let bad = revolve_op(params.profile.unwrap(), crossing, 180.0, BooleanMode::Add);
    let needle = (
        "REVOLVE_PROFILE_CROSSES_AXIS",
        "Revolve profile crosses its axis",
    );
    refuse_by_name(&h, revolve_record(), bad, needle, (body, half_add)).await;
    h.close().await;
}

#[test]
fn revolve_add_cut_lifecycle_create_upstream_param_history_reopen_refusal() {
    let test = "revolve_add_cut_lifecycle_create_upstream_param_history_reopen_refusal";
    if let Some((phase, root)) = phase_of(test, ["revolve-author", "revolve-reopen"]) {
        block_on(async move {
            match phase.as_str() {
                "revolve-author" => revolve_author(&root).await,
                _ => revolve_reopen(&root).await,
            }
        });
    }
}
