//! ONECAD-372: renaming a variable rewrites sketch-dimension bindings in the same
//! all-or-nothing, single-undo pass as the variable table and the op parameters.

use onecad_core::{
    document::{
        record::{
            BooleanMode, ExtrudeMode, ExtrudeParams, KnownOperation, Operation, OperationRecord,
        },
        variables::{Scalar, Unit, Variable},
        Document,
    },
    edit::{DocumentSession, EditCommand},
    ids::{ConstraintId, DocumentId, EntityId, RecordId, SketchId, VariableId},
    math::Vec2,
    sketch::{Constraint, CurvePosition, Sketch, SketchEntity, WorldPlane},
};
use uuid::Uuid;

const AT: CurvePosition = CurvePosition::Arbitrary;

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}
fn entity(n: u128) -> EntityId {
    EntityId(id(n))
}

/// Two joined lines and a circle, enough to hang all six dimensional kinds on.
fn sketch(n: u128, constraints: Vec<Constraint>) -> Sketch {
    let mut sketch = Sketch::on_world_plane(SketchId(id(n)), format!("S{n}"), WorldPlane::XY);
    for (point, x, y) in [(1, 0.0, 0.0), (2, 20.0, 0.0), (3, 20.0, 20.0)] {
        let at = Vec2::new_unchecked(x, y);
        sketch
            .add_entity(SketchEntity::point(entity(point), at, false, false))
            .unwrap();
    }
    for (line, from, to) in [(4, 1, 2), (5, 2, 3)] {
        sketch
            .add_entity(SketchEntity::line(
                entity(line),
                entity(from),
                entity(to),
                false,
            ))
            .unwrap();
    }
    sketch
        .add_entity(SketchEntity::circle(entity(6), entity(1), 5.0, false).unwrap())
        .unwrap();
    for constraint in constraints {
        sketch.add_constraint(constraint).unwrap();
    }
    sketch
}

fn distance(value: Scalar) -> Constraint {
    Constraint::Distance {
        id: ConstraintId(id(100)),
        entity1: entity(1),
        entity1_position: AT,
        entity2: entity(2),
        entity2_position: AT,
        value,
    }
}

/// Every dimensional kind; the angle's cached value is in radians.
fn six_kinds() -> Vec<Constraint> {
    let (point1, point2) = (entity(1), entity(2));
    let cid = |n| ConstraintId(id(n));
    vec![
        distance(Scalar::with_expr(20.0, "width * 2")),
        Constraint::HorizontalDistance {
            id: cid(101),
            point1,
            point1_position: AT,
            point2,
            point2_position: AT,
            value: Scalar::with_expr(20.0, "width + width"),
        },
        Constraint::VerticalDistance {
            id: cid(102),
            point1: entity(2),
            point1_position: AT,
            point2: entity(3),
            point2_position: AT,
            value: Scalar::with_expr(20.0, "width2 + width"),
        },
        Constraint::Angle {
            id: cid(103),
            line1: entity(4),
            line2: entity(5),
            value: Scalar::with_expr(std::f64::consts::FRAC_PI_2, "width * 9"),
        },
        Constraint::Radius {
            id: cid(104),
            entity: entity(6),
            value: Scalar::with_expr(5.0, "width / 2"),
        },
        Constraint::Diameter {
            id: cid(105),
            entity: entity(6),
            value: Scalar::with_expr(10.0, "width"),
        },
    ]
}

fn extrude(distance: Scalar) -> OperationRecord {
    let params = ExtrudeParams {
        profile: None,
        distance,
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
    };
    let op = Operation::Known(KnownOperation::Extrude(params));
    OperationRecord::new(RecordId(id(0xE1)), 0, "Extrude", op)
}

fn session(sketches: Vec<Sketch>) -> DocumentSession {
    let mut document = Document::new(DocumentId(id(0xD0)));
    for (n, name, value) in [(1, "width", 10.0), (2, "width2", 10.0)] {
        document.variables.upsert(Variable {
            id: VariableId(id(n)),
            name: name.into(),
            value: Scalar::new(value),
            unit: Unit::Mm,
        });
    }
    for sketch in sketches {
        document.sketches.insert(sketch.id, sketch);
    }
    let mut session = DocumentSession::new(document);
    session
        .apply(EditCommand::AddOperation {
            record: extrude(Scalar::with_expr(10.0, "width")),
            at_cursor: true,
        })
        .unwrap();
    session
}

fn rename(session: &mut DocumentSession) -> Result<Vec<SketchId>, String> {
    session
        .apply(EditCommand::RenameVariable {
            variable: VariableId(id(1)),
            name: "w".into(),
        })
        .map(|outcome| outcome.projection_delta.sketches)
        .map_err(|error| error.to_string())
}

fn texts(document: &Document, sketch: u128) -> Vec<Option<String>> {
    let constraints = document.sketches[&SketchId(id(sketch))].constraints();
    let values = constraints.iter().filter_map(Constraint::value);
    values.map(|value| value.expr.clone()).collect()
}

/// The document without its binding texts: what a rename may not touch.
fn numbers(document: &Document) -> Vec<(Vec<f64>, Vec<SketchEntity>)> {
    let sketches = document.sketches.values();
    sketches
        .map(|sketch| {
            let values = sketch.constraints().iter().filter_map(Constraint::value);
            (
                values.map(|value| value.value).collect(),
                sketch.entities().to_vec(),
            )
        })
        .collect()
}

#[test]
fn a_rename_rewrites_the_table_op_and_every_sketch_dimension_kind_as_one_step() {
    let mut session = session(vec![
        sketch(0x51, six_kinds()),
        sketch(0x52, vec![distance(Scalar::with_expr(20.0, "width2 * 2"))]),
    ]);
    let before = session.document().clone();
    let depth = session.undo_depth();

    let changed = rename(&mut session).unwrap();
    let after = session.document().clone();
    let expected = ["w * 2", "w + w", "width2 + w", "w * 9", "w / 2", "w"];
    assert_eq!(texts(&after, 0x51), expected.map(|t| Some(t.to_string())));
    assert_eq!(
        changed,
        vec![SketchId(id(0x51))],
        "only the bound sketch changed"
    );
    assert_eq!(numbers(&after), numbers(&before));
    assert_eq!(
        after.sketches[&SketchId(id(0x52))],
        before.sketches[&SketchId(id(0x52))]
    );
    assert!(after.variables.get("w").is_some() && after.variables.get("width").is_none());
    let Operation::Known(KnownOperation::Extrude(op)) = &after.timeline.records()[0].op else {
        unreachable!()
    };
    assert_eq!(op.distance, Scalar::with_expr(10.0, "w"));
    assert_eq!(session.undo_depth(), depth + 1);

    session.undo().unwrap();
    assert_eq!(session.document().sketches, before.sketches);
    assert_eq!(session.document().variables, before.variables);
    session.redo().unwrap().unwrap();
    assert_eq!(session.document().sketches, after.sketches);
    assert_eq!(session.document().variables, after.variables);
}

#[test]
fn an_unparseable_sketch_expression_refuses_the_rename_and_changes_nothing() {
    // The bad text sits in the LAST sketch, after every rewritable site.
    let mut session = session(vec![
        sketch(0x51, six_kinds()),
        sketch(0x52, vec![distance(Scalar::with_expr(20.0, "width *"))]),
    ]);
    let before = session.document().clone();
    let depth = session.undo_depth();
    let error = rename(&mut session).unwrap_err();
    assert!(
        error.contains("sketch `S82`") && error.contains("width"),
        "{error}"
    );
    let json = |document: &Document| serde_json::to_value(document).unwrap();
    assert_eq!(json(session.document()), json(&before));
    assert_eq!(session.undo_depth(), depth);
}
