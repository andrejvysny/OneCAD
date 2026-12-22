use super::*;
use crate::document::record::{
    BooleanOp, BooleanParams, ExtrudeMode, ExtrudeParams, FilletParams, OpaqueOperation, PlaneKind,
    SketchOpParams, SketchPlaneRef, TransformBodyParams,
};
use crate::document::refs::SketchRegionRef;
use crate::document::variables::Scalar;
use crate::ids::{ElementId, RegionId};
use crate::math::Vec3;
use uuid::Uuid;

fn rid(n: u128) -> RecordId {
    RecordId(Uuid::from_u128(n))
}

fn bid(n: u128) -> BodyId {
    BodyId(Uuid::from_u128(n))
}

fn sid(n: u128) -> SketchId {
    SketchId(Uuid::from_u128(n))
}

fn record(n: u128, op: KnownOperation) -> OperationRecord {
    OperationRecord::new(rid(n), 0, "op", Operation::Known(op))
}

fn sketch(n: u128, x: f64) -> OperationRecord {
    record(
        n,
        KnownOperation::Sketch(SketchOpParams {
            sketch: sid(n),
            plane: SketchPlaneRef {
                kind: PlaneKind::Xy,
                origin: Vec3::new_unchecked(x, 0.0, 0.0),
                x_axis: Vec3::new_unchecked(1.0, 0.0, 0.0),
                y_axis: Vec3::new_unchecked(0.0, 1.0, 0.0),
                normal: Vec3::new_unchecked(0.0, 0.0, 1.0),
                extra: Default::default(),
            },
            entities: Vec::new(),
            constraints: Vec::new(),
            host_face: None,
            extra: Default::default(),
        }),
    )
}

fn extrude(n: u128, sketch: u128, depth: f64) -> OperationRecord {
    record(
        n,
        KnownOperation::Extrude(ExtrudeParams {
            profile: Some(SketchRegionRef {
                sketch: sid(sketch),
                region: RegionId::new(""),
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
        }),
    )
}

/// A half turn: congruent geometry, equal bounding box and volume.
fn rotate(n: u128, body: BodyId, angle: f64) -> OperationRecord {
    let mut params = TransformBodyParams {
        targets: vec![body],
        translate: [Scalar::new(0.0), Scalar::new(0.0), Scalar::new(0.0)],
        rotate: Default::default(),
        copy: false,
        extra: Default::default(),
    };
    params.rotate.angle_deg = Scalar::new(angle);
    record(n, KnownOperation::TransformBody(params))
}

fn cut(n: u128, target: BodyId, tool: BodyId) -> OperationRecord {
    record(
        n,
        KnownOperation::Boolean(BooleanParams {
            target_body: target,
            tools: vec![tool],
            operation: BooleanOp::Cut,
            keep_tools: false,
            extra: Default::default(),
        }),
    )
}

fn step(n: u128, events: Vec<BodyLifecycleEvent>) -> LineageStep {
    LineageStep {
        record: rid(n),
        events: Some(events),
    }
}

fn created(n: u128) -> BodyLifecycleEvent {
    BodyLifecycleEvent::Created { body: bid(n) }
}

fn modified(n: u128) -> BodyLifecycleEvent {
    BodyLifecycleEvent::Modified { body: bid(n) }
}

/// Bodies 2 and 4, each from its own sketch.
fn two_bodies() -> (Vec<OperationRecord>, Vec<LineageStep>) {
    (
        vec![
            sketch(1, 0.0),
            extrude(2, 1, 5.0),
            sketch(3, 50.0),
            extrude(4, 3, 5.0),
        ],
        vec![
            step(1, vec![]),
            step(2, vec![created(2)]),
            step(3, vec![]),
            step(4, vec![created(4)]),
        ],
    )
}

#[test]
fn a_symmetric_rotation_changes_only_its_own_body() {
    let (mut records, mut steps) = two_bodies();
    let before = body_evidence(&records, &steps);
    assert_eq!(before, body_evidence(&records, &steps), "deterministic");
    records.push(rotate(5, bid(2), 180.0));
    steps.push(step(5, vec![modified(2)]));
    let after = body_evidence(&records, &steps);
    assert_ne!(before[&bid(2)], after[&bid(2)]);
    assert_eq!(before[&bid(4)], after[&bid(4)]);
    records.push(rotate(6, bid(2), 180.0));
    steps.push(step(6, vec![modified(2)]));
    let twice = body_evidence(&records, &steps);
    assert_ne!(
        before[&bid(2)],
        twice[&bid(2)],
        "history, not geometry, is compared"
    );
}

#[test]
fn a_sketch_edit_reaches_the_bodies_built_from_it_and_no_other() {
    let (mut records, steps) = two_bodies();
    let before = body_evidence(&records, &steps);
    records[0] = sketch(1, 1.0);
    let after = body_evidence(&records, &steps);
    assert_ne!(before[&bid(2)], after[&bid(2)]);
    assert_eq!(before[&bid(4)], after[&bid(4)]);
}

#[test]
fn an_edited_tool_reaches_the_target_and_the_consumed_tool_is_gone() {
    let (mut records, mut steps) = two_bodies();
    records.push(cut(5, bid(2), bid(4)));
    steps.push(step(
        5,
        vec![modified(2), BodyLifecycleEvent::Deleted { body: bid(4) }],
    ));
    let before = body_evidence(&records, &steps);
    assert!(!before.contains_key(&bid(4)));
    records[3] = extrude(4, 3, 6.0);
    assert_ne!(before[&bid(2)], body_evidence(&records, &steps)[&bid(2)]);
}

#[test]
fn split_and_merge_touch_every_survivor() {
    let (records, mut steps) = two_bodies();
    let before = body_evidence(&records, &steps);
    let mut split_records = records.clone();
    split_records.push(rotate(5, bid(2), 1.0));
    steps.push(step(
        5,
        vec![BodyLifecycleEvent::Split {
            parent: bid(2),
            children: vec![bid(2), bid(9)],
        }],
    ));
    let split = body_evidence(&split_records, &steps);
    assert_ne!(before[&bid(2)], split[&bid(2)]);
    assert!(split.contains_key(&bid(9)));
    steps[4] = step(
        5,
        vec![BodyLifecycleEvent::Merged {
            inputs: vec![bid(2), bid(4)],
            winner: bid(4),
        }],
    );
    let merged = body_evidence(&split_records, &steps);
    assert!(!merged.contains_key(&bid(2)));
    assert_ne!(before[&bid(4)], merged[&bid(4)]);
}

#[test]
fn renumbering_is_not_a_change_but_a_deleted_producer_is() {
    let (records, steps) = two_bodies();
    let before = body_evidence(&records, &steps);
    let after = body_evidence(&records[2..], &steps);
    assert_eq!(before[&bid(4)], after[&bid(4)], "only its index moved");
    assert!(!after.contains_key(&bid(2)));
    let orphaned = body_evidence(&records[1..], &steps);
    assert_ne!(before[&bid(2)], orphaned[&bid(2)], "its sketch is gone");
}

#[test]
fn an_operation_with_unnamed_inputs_depends_on_the_whole_prefix() {
    let opaque = Operation::Opaque(OpaqueOperation {
        raw: serde_json::Map::from_iter([("opType".into(), serde_json::json!("Future"))]),
    });
    let bare = Operation::Known(KnownOperation::Fillet(FilletParams {
        radius: Scalar::new(1.0),
        edge_ids: vec![ElementId::new("el_bare")],
        edges: Vec::new(),
        chain_tangent_edges: true,
        tangent_closure_version: None,
        overflow: None,
        overflow_version: None,
        extra: Default::default(),
    }));
    for op in [opaque, bare] {
        let (mut records, mut steps) = two_bodies();
        records.push(OperationRecord::new(rid(5), 0, "unbounded", op));
        steps.push(step(5, vec![modified(4)]));
        let before = body_evidence(&records, &steps);
        let mut edited = records.clone();
        edited[1] = extrude(2, 1, 6.0);
        assert_ne!(before[&bid(4)], body_evidence(&edited, &steps)[&bid(4)]);
        // A step the head does not contain still taints it.
        let mut halted = steps.clone();
        halted[1].events = None;
        assert_ne!(before[&bid(4)], body_evidence(&records, &halted)[&bid(4)]);
    }
}
