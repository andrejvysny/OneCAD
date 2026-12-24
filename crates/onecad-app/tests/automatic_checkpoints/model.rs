//! Records of the part both histories build.
//!
//! Named planes use the OneCAD basis: sketch X runs along world +Y, sketch Y along
//! world −X.

use onecad_core::document::record::{
    BooleanMode, BooleanOp, BooleanParams, ExtrudeMode, ExtrudeParams, FilletParams, HoleParams,
    HoleType, KnownOperation, MirrorBodyParams, Operation, OperationRecord, PlaneKind,
    SketchOpParams, SketchPlaneRef, TransformBodyParams, TransformRotation,
};
use onecad_core::document::refs::{
    AnchorIntent, ElementKind, ElementRef, PrimaryRef, SketchRegionRef,
};
use onecad_core::document::variables::Scalar;
use onecad_core::ids::{BodyId, ElementId, EntityId, RecordId, RegionId, SketchId};
use onecad_core::math::{Vec2, Vec3};
use onecad_core::sketch::{Sketch, SketchEntity, WorldPlane};
use uuid::Uuid;

/// The U prism with its two congruent prong tips, and everything cut from it.
pub const PRISM: u128 = 0xA01;
pub const PLATE: u128 = 0xB01;
pub const SLAB: u128 = 0xC01;
pub const CUT: u128 = 0xC02;

/// Prong L's tip face, and a point of the top cap.
pub const TIP: [f64; 3] = [-20.0, 5.0, 12.5];
pub const CAP: [f64; 3] = [-10.0, 15.0, 25.0];
pub const CAP_PICK: [f64; 3] = [-5.0, 5.0, 25.0];
/// The vertical edge between prong L's tip and its outer side.
pub const EDGE: [f64; 3] = [-20.0, 0.0, 12.5];

/// The body of [`drilled_plate`], and the edge where its block meets the top of the plate
/// beside the hole.
pub const DRILLED: u128 = 0xE01;
pub const BLOCK_EDGE: [f64; 3] = [-9.0, 7.0, 13.0];

pub fn body(record: u128) -> BodyId {
    BodyId(Uuid::from_u128(record))
}

pub fn id(record: u128) -> RecordId {
    RecordId(Uuid::from_u128(record))
}

fn vec3(v: [f64; 3]) -> Vec3 {
    Vec3::new_unchecked(v[0], v[1], v[2])
}

fn record(record: u128, name: &str, op: KnownOperation) -> OperationRecord {
    OperationRecord::new(id(record), 0, name, Operation::Known(op))
}

/// The sketch of extrude `record`.
fn sketch_id(record: u128) -> SketchId {
    SketchId(Uuid::from_u128(record << 32))
}

fn entity(record: u128, n: usize) -> EntityId {
    EntityId(Uuid::from_u128(
        sketch_id(record).0.as_u128() + n as u128 + 1,
    ))
}

fn outline(record: u128, corners: &[[f64; 2]]) -> OperationRecord {
    let entity = |n: usize| entity(record, n);
    let mut sk = Sketch::on_world_plane(sketch_id(record), "Outline", WorldPlane::XY);
    for (i, [x, y]) in corners.iter().enumerate() {
        let at = Vec2::new_unchecked(*x, *y);
        sk.add_entity(SketchEntity::point(entity(i), at, false, false))
            .unwrap();
    }
    for i in 0..corners.len() {
        let next = entity((i + 1) % corners.len());
        sk.add_entity(SketchEntity::line(entity(0x40 + i), entity(i), next, false))
            .unwrap();
    }
    sketched(record, &sk)
}

fn disc(record: u128, [x, y]: [f64; 2], radius: f64) -> OperationRecord {
    let center = entity(record, 0);
    let mut sk = Sketch::on_world_plane(sketch_id(record), "Disc", WorldPlane::XY);
    let at = Vec2::new_unchecked(x, y);
    sk.add_entity(SketchEntity::point(center, at, false, false))
        .unwrap();
    sk.add_entity(SketchEntity::circle(entity(record, 1), center, radius, false).unwrap())
        .unwrap();
    sketched(record, &sk)
}

fn sketched(record: u128, sk: &Sketch) -> OperationRecord {
    let (_plane, entities, constraints) = onecad_app::worker::wire::sketch_wire(sk);
    let params = SketchOpParams {
        sketch: sketch_id(record),
        plane: SketchPlaneRef {
            kind: PlaneKind::Xy,
            origin: vec3([0.0, 0.0, 0.0]),
            x_axis: vec3([0.0, 1.0, 0.0]),
            y_axis: vec3([-1.0, 0.0, 0.0]),
            normal: vec3([0.0, 0.0, 1.0]),
            extra: Default::default(),
        },
        entities: entities.as_array().cloned().unwrap(),
        constraints: constraints.as_array().cloned().unwrap(),
        host_face: None,
        extra: Default::default(),
    };
    self::record(record + (1 << 64), "Sketch", KnownOperation::Sketch(params))
}

/// Rectangle `[x, x + w] × [y, y + h]` in sketch coordinates.
fn rectangle(record: u128, [x, y, w, h]: [f64; 4]) -> OperationRecord {
    outline(record, &[[x, y], [x + w, y], [x + w, y + h], [x, y + h]])
}

pub fn extrusion(sketched: u128, depth: f64, cut: Option<BodyId>) -> Operation {
    Operation::Known(KnownOperation::Extrude(ExtrudeParams {
        profile: Some(SketchRegionRef {
            sketch: sketch_id(sketched),
            region: RegionId::new(""),
            region_identity_version: None,
            region_anchor: None,
            extra: Default::default(),
        }),
        distance: Scalar::new(depth),
        draft_angle_deg: Scalar::new(0.0),
        mode: ExtrudeMode::Blind,
        boolean_mode: match cut {
            Some(_) => BooleanMode::Cut,
            None => BooleanMode::NewBody,
        },
        target_body: cut,
        target_face: None,
        two_directions: false,
        mode2: ExtrudeMode::Blind,
        distance2: Scalar::new(0.0),
        target_face2: None,
        extra: Default::default(),
    }))
}

fn extrude(record: u128, depth: f64, cut: Option<BodyId>) -> OperationRecord {
    OperationRecord::new(id(record), 0, "Extrude", extrusion(record, depth, cut))
}

/// Sketch and extrude of a new box, out of the way of everything else.
pub fn block(n: usize) -> [OperationRecord; 2] {
    let record = 0x1_0000 + n as u128;
    let at = [100.0 + 12.0 * (n % 10) as f64, 12.0 * (n / 10) as f64];
    [
        rectangle(record, [at[0], at[1], 10.0, 10.0]),
        extrude(record, 5.0, None),
    ]
}

/// Sketch and extrude of a blind pocket in block `n`.
pub fn pocket(n: usize) -> [OperationRecord; 2] {
    let record = 0x2_0000 + n as u128;
    let at = [102.0 + 12.0 * (n % 10) as f64, 12.0 * (n / 10) as f64 + 2.0];
    [
        rectangle(record, [at[0], at[1], 6.0, 6.0]),
        extrude(record, 3.0, Some(body(0x1_0000 + n as u128))),
    ]
}

pub fn prism() -> [OperationRecord; 2] {
    let corners = [
        [0.0, 0.0],
        [30.0, 0.0],
        [30.0, 20.0],
        [20.0, 20.0],
        [20.0, 10.0],
        [10.0, 10.0],
        [10.0, 20.0],
        [0.0, 20.0],
    ];
    [outline(PRISM, &corners), extrude(PRISM, 25.0, None)]
}

/// A plate with a hole and a taller block fused over it. OCCT refuses a 3 mm fillet of
/// [`BLOCK_EDGE`], and leaves a vertex tolerance of 4 mm on the body it was given.
pub fn drilled_plate() -> [OperationRecord; 6] {
    let mut block = extrude(0xE03, 26.0, Some(body(DRILLED)));
    let Operation::Known(KnownOperation::Extrude(params)) = &mut block.op else {
        unreachable!()
    };
    params.boolean_mode = BooleanMode::Add;
    [
        rectangle(DRILLED, [0.0, 0.0, 39.0, 37.0]),
        extrude(DRILLED, 13.0, None),
        disc(0xE02, [7.0, 9.0], 2.0),
        extrude(0xE02, 13.0, Some(body(DRILLED))),
        rectangle(0xE03, [7.0, 12.0, 6.0, 9.0]),
        block,
    ]
}

/// A slot across the block and the plate under it.
pub fn slot() -> [OperationRecord; 2] {
    [
        rectangle(0xE04, [5.0, 10.0, 25.0, 5.0]),
        extrude(0xE04, 20.0, Some(body(DRILLED))),
    ]
}

/// A box whose profile names a region that no longer exists: the worker rebinds it by
/// its anchor and says so with a warning on the step, on every replay.
pub fn rebound_block() -> [OperationRecord; 2] {
    let mut rebound = extrude(0xD01, 5.0, None);
    let Operation::Known(KnownOperation::Extrude(params)) = &mut rebound.op else {
        unreachable!()
    };
    let profile = params.profile.as_mut().unwrap();
    profile.region = RegionId::new("region_gone");
    profile.region_anchor = Some([5.0, -45.0]);
    [rectangle(0xD01, [0.0, -50.0, 10.0, 10.0]), rebound]
}

/// The slab that cuts the plate in two; its position decides which half is smaller, and
/// so which half is split child `:0`.
pub fn slab_sketch(position: f64) -> OperationRecord {
    rectangle(SLAB, [position, 90.0, 4.0, 40.0])
}

/// Plate, slab, the cut that splits it, and a mirror of split child `:0`.
pub fn split_plate() -> Vec<OperationRecord> {
    let child = onecad_app::worker::wire::intern_split_child(Uuid::from_u128(CUT), 0);
    let cut = BooleanParams::single(BooleanOp::Cut, body(PLATE), body(SLAB));
    let mirror = MirrorBodyParams {
        source_body: Some(child),
        plane_point: vec3([0.0, -50.0, 0.0]),
        plane_normal: vec3([0.0, 1.0, 0.0]),
        fuse_with_original: false,
        extra: Default::default(),
    };
    vec![
        rectangle(PLATE, [0.0, 100.0, 40.0, 20.0]),
        extrude(PLATE, 25.0, None),
        slab_sketch(17.0),
        extrude(SLAB, 100.0, None),
        record(CUT, "Boolean", KnownOperation::Boolean(cut)),
        record(0xC03, "Mirror", KnownOperation::MirrorBody(mirror)),
    ]
}

/// Cuts the prism in two between its prongs, so each tip moves to a new body whole.
pub fn split_prism() -> [OperationRecord; 3] {
    let cut = BooleanParams::single(BooleanOp::Cut, body(PRISM), body(0xA05));
    [
        rectangle(0xA05, [14.0, -10.0, 2.0, 40.0]),
        extrude(0xA05, 100.0, None),
        record(0xA06, "Boolean", KnownOperation::Boolean(cut)),
    ]
}

pub fn anchor(at: [f64; 3]) -> AnchorIntent {
    AnchorIntent {
        world_point: vec3(at),
        surface_uv: None,
        local_frame: None,
        adjacency_hint: None,
        extra: Default::default(),
    }
}

fn reference(on: u128, element: &ElementId, kind: ElementKind, at: [f64; 3]) -> ElementRef {
    ElementRef {
        import_source_identity: None,
        primary: Some(PrimaryRef {
            body: body(on),
            element: element.clone(),
            kind,
            extra: Default::default(),
        }),
        intent: None,
        anchor: Some(anchor(at)),
        extra: Default::default(),
    }
}

pub fn fillet(edge: &ElementId, radius: f64) -> OperationRecord {
    fillet_on(PRISM, edge, EDGE, radius)
}

pub fn fillet_on(on: u128, edge: &ElementId, at: [f64; 3], radius: f64) -> OperationRecord {
    let params = FilletParams {
        radius: Scalar::new(radius),
        edge_ids: vec![edge.clone()],
        edges: vec![reference(on, edge, ElementKind::Edge, at)],
        chain_tangent_edges: false,
        tangent_closure_version: None,
        overflow: None,
        overflow_version: None,
        extra: Default::default(),
    };
    record(0xA02, "Fillet", KnownOperation::Fillet(params))
}

pub fn hole(face: &ElementId, at: [f64; 3], diameter: f64) -> OperationRecord {
    let params = HoleParams {
        target_body: body(PRISM),
        face: reference(PRISM, face, ElementKind::Face, at),
        point: vec3(at),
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
    record(0xA03, "Hole", KnownOperation::Hole(params))
}

/// Moves the prism along world Y. At −20 prong R's tip lands on prong L's stored anchor.
pub fn shift(by: f64) -> OperationRecord {
    let params = TransformBodyParams {
        targets: vec![body(PRISM)],
        translate: [Scalar::new(0.0), Scalar::new(by), Scalar::new(0.0)],
        rotate: TransformRotation {
            center: vec3([0.0, 0.0, 0.0]),
            axis: vec3([0.0, 0.0, 1.0]),
            angle_deg: Scalar::new(0.0),
        },
        copy: false,
        extra: Default::default(),
    };
    record(0xA04, "Move", KnownOperation::TransformBody(params))
}
