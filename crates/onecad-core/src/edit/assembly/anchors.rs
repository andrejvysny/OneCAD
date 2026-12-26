//! Preserve freshness only when a definition edit proves the pick cannot move.
use super::*;
use crate::{
    document::{
        element_index::ElementIndex,
        record::{
            BooleanMode, ExtrudeMode, ExtrudeParams, KnownOperation, Operation, PlaneKind,
            SketchOpParams,
        },
        refs::ElementKind,
        variables::Scalar,
    },
    history::Timeline,
    ids::BodyId,
    math::Vec3,
};
use onecad_assembly::math::Vec3d;

/// A stored operation input is resolved while building the part, before the
/// element index is rebound. Invalidate those whose earlier history changed,
/// including hidden steps and the step shifted into a deletion's old position.
pub(super) fn mark_downstream_inputs(
    before: &ComponentDef,
    command: &EditCommand,
    after: &mut Timeline,
    first: usize,
) {
    if matches!(command, EditCommand::SetRollback { .. }) {
        return;
    }
    let Some(record) = after.records().get(first) else {
        return;
    };
    let same_step = before
        .timeline
        .records()
        .get(first)
        .is_some_and(|prior| prior.record_id == record.record_id);
    let inserted = matches!(command, EditCommand::AddOperation { record: added, .. }
        if added.record_id == record.record_id);
    for step in (first + usize::from(same_step || inserted))..after.len() {
        // An empty mark covers the entire operation, including references
        // inherited from a pattern source without a typed slot of its own.
        after.replace_refused_inputs(step, Some(Vec::new()));
    }
}

pub(super) fn invalidate(
    before: &ComponentDef,
    command: &EditCommand,
    elements: &mut ElementIndex,
) {
    if let Some(targets) = terminal_transform_targets(before, command) {
        elements.mark_anchors_stale_where(|body| targets.contains(&body));
    } else if let Some(change) = BoreDepth::change(before, command) {
        elements.mark_anchors_stale_if(|entry| {
            entry.body == change.target
                && !(entry.kind == ElementKind::Face
                    && entry
                        .anchor
                        .as_ref()
                        .is_some_and(|a| change.excludes(a.world_point)))
        });
    } else {
        elements.mark_anchors_stale_where(|_| true);
    }
}

/// A final in-place transform has no downstream consumers. Only the bodies
/// it moves (or used to move) can change. Earlier edits can propagate through
/// later operations, so their affected set is unknown until replay.
fn terminal_transform_targets<'a>(
    before: &'a ComponentDef,
    command: &'a EditCommand,
) -> Option<&'a [BodyId]> {
    if before.timeline.cursor() != before.timeline.len() {
        return None;
    }
    let params = match command {
        EditCommand::AddOperation { record, .. } => {
            let Operation::Known(KnownOperation::TransformBody(p)) = &record.op else {
                return None;
            };
            p
        }
        EditCommand::UpdateOperationParams {
            record,
            op: Operation::Known(KnownOperation::TransformBody(p)),
        } => {
            let last = before.timeline.records().last()?;
            let Operation::Known(KnownOperation::TransformBody(old)) = &last.op else {
                return None;
            };
            if last.record_id != *record || old.copy || old.targets != p.targets {
                return None;
            }
            p
        }
        _ => return None,
    };
    (!params.copy).then_some(&params.targets)
}

/// Changing only the depth of a final straight circular cut changes material
/// inside the cylinder between the two end planes. No later feature can move
/// an unaffected patch. Restrict this proof to one fixed, unconstrained circle.
struct BoreDepth {
    target: BodyId,
    origin: Vec3d,
    axis: Vec3d,
    radius: f64,
    near: f64,
    far: f64,
}

fn vector(p: Vec3) -> Vec3d {
    Vec3d::new(p.x, p.y, p.z)
}

impl BoreDepth {
    fn change(before: &ComponentDef, command: &EditCommand) -> Option<Self> {
        let EditCommand::UpdateOperationParams {
            record,
            op: Operation::Known(KnownOperation::Extrude(next)),
        } = command
        else {
            return None;
        };
        let [prefix @ .., sketch, end] = before.timeline.records() else {
            return None;
        };
        let Operation::Known(KnownOperation::Sketch(profile)) = &sketch.op else {
            return None;
        };
        let Operation::Known(KnownOperation::Extrude(old)) = &end.op else {
            return None;
        };
        let region = old.profile.as_ref()?;
        if before.timeline.cursor() != before.timeline.len()
            || *record != end.record_id
            || end.suppressed
            || sketch.suppressed
            || !sketch.extra.is_empty()
            || !end.extra.is_empty()
            || region.sketch != profile.sketch
            || !region.extra.is_empty()
            || before.sketches.contains_key(&profile.sketch)
            || prefix.iter().any(|r| {
                matches!(&r.op, Operation::Known(KnownOperation::Sketch(s)) if s.sketch == profile.sketch)
            })
            || !depth_only(old, next)
        {
            return None;
        }
        let (a, b) = (old.distance.value, next.distance.value);
        let (origin, axis, radius) = fixed_circle(profile)?;
        Some(Self {
            target: old.target_body?,
            origin,
            axis,
            radius,
            near: a.min(b),
            far: a.max(b),
        })
    }

    fn excludes(&self, point: Vec3) -> bool {
        // Keep the entire display mesh deflection band (coarsest LOD, mm)
        // inside the uncertain region. No scoring or binding threshold changes.
        const GUARD: f64 = 0.5;
        let offset = vector(point) - self.origin;
        let axial = offset.dot(self.axis).abs();
        let radial = offset.cross(self.axis).norm();
        axial.is_finite()
            && radial.is_finite()
            && (radial > self.radius + GUARD
                || axial < self.near - GUARD
                || axial > self.far + GUARD)
    }
}

fn depth_only(old: &ExtrudeParams, next: &ExtrudeParams) -> bool {
    let mut expected = old.clone();
    expected.distance = next.distance.clone();
    old.mode == ExtrudeMode::Blind
        && old.boolean_mode == BooleanMode::Cut
        && !old.two_directions
        && old.target_face.is_none()
        && old.target_face2.is_none()
        && old.draft_angle_deg == Scalar::new(0.0)
        && old.extra.is_empty()
        && &expected == next
        && [&old.distance, &next.distance]
            .iter()
            .all(|d| d.expr.is_none() && d.value.is_finite() && d.value > 0.0)
}

fn fixed_circle(profile: &SketchOpParams) -> Option<(Vec3d, Vec3d, f64)> {
    let [center, circle] = profile.entities.as_slice() else {
        return None;
    };
    let plane = &profile.plane;
    let axis = vector(plane.normal).normalized()?;
    let x = vector(plane.x_axis);
    let y = vector(plane.y_axis);
    let radius = circle.get("radius")?.as_f64()?;
    if plane.kind != PlaneKind::Custom
        || profile.host_face.is_some()
        || !profile.constraints.is_empty()
        || !profile.extra.is_empty()
        || !plane.extra.is_empty()
        || center.as_object()?.len() != 4
        || circle.as_object()?.len() != 6
        || center.get("type")? != "Point"
        || center.get("construction")? != false
        || circle.get("type")? != "Circle"
        || circle.get("id")?.as_str()? == center.get("id")?.as_str()?
        || center.get("id")?.as_str()? != circle.get("centerRef")?.as_str()?
        || center.get("at")? != circle.get("center")?
        || circle.get("construction")? != false
        || !radius.is_finite()
        || radius <= 0.0
        || !x.is_finite()
        || !y.is_finite()
        || (vector(plane.normal).norm() - 1.0).abs() > 1e-12
        || x.dot(y).abs() > 1e-12
        || (x.norm() - 1.0).abs() > 1e-12
        || (y.norm() - 1.0).abs() > 1e-12
        || (x.cross(y) - axis).norm() > 1e-12
    {
        return None;
    }
    let [u, v] = center.get("at")?.as_array()?.as_slice() else {
        return None;
    };
    let origin = vector(plane.origin) + x * u.as_f64()? + y * v.as_f64()?;
    origin.is_finite().then_some((origin, axis, radius))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    fn profile() -> SketchOpParams {
        serde_json::from_value(json!({
            "sketchId": Uuid::from_u128(1),
            "plane": {
                "kind":"custom", "origin":[2,1,-1], "normal":[1,0,0],
                "xAxis":[0,1,0], "yAxis":[0,0,1]
            },
            "entities":[
                {"id":"a","type":"Point","at":[1,2],"construction":false},
                {"id":"b","type":"Circle","center":[1,2],"radius":2.0,
                 "construction":false,"centerRef":"a"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn a_possible_cut_or_an_uncertain_mesh_sample_requires_the_veto() {
        let (origin, axis, radius) = fixed_circle(&profile()).unwrap();
        let bore = BoreDepth {
            target: BodyId(Uuid::from_u128(2)),
            origin,
            axis,
            radius,
            near: 4.0,
            far: 9.0,
        };
        let outside = |x, y| bore.excludes(Vec3::new_unchecked(x, y, 1.0));
        assert!(outside(5.4, 2.0));
        assert!(!outside(5.5, 2.0));
        assert!(!outside(6.0, 2.0));
        assert!(!outside(10.0, 4.5));
        assert!(outside(10.0, 4.6));
        assert!(!outside(11.5, 2.0));
        assert!(outside(11.6, 2.0));
    }

    #[test]
    fn a_dynamic_or_unknown_profile_cannot_prove_stationary_faces() {
        for case in 0..6 {
            let mut sketch = profile();
            match case {
                0 => sketch.entities[1]["centerRef"] = json!("c"),
                1 => sketch.entities[1]["radiusExpr"] = json!("r"),
                2 => sketch.entities[1]["radius"] = json!(-1),
                3 => sketch.constraints.push(json!({"type":"Distance"})),
                4 => sketch.plane.x_axis = sketch.plane.normal,
                _ => sketch.plane.kind = PlaneKind::Xy,
            }
            assert!(fixed_circle(&sketch).is_none(), "case {case}");
        }
    }

    #[test]
    fn a_depth_parameter_is_the_only_permitted_difference() {
        let old: ExtrudeParams = serde_json::from_value(json!({
            "distance":9.0, "distance2":0.0, "draftAngleDeg":0.0, "extrudeMode":"Blind",
            "booleanMode":"Cut", "extrudeMode2":"Blind", "twoDirections":false
        }))
        .unwrap();
        let mut next = old.clone();
        next.distance = Scalar::new(4.0);
        assert!(depth_only(&old, &next));
        next.draft_angle_deg = Scalar::new(1.0);
        assert!(!depth_only(&old, &next));
        next.draft_angle_deg = Scalar::new(0.0);
        next.distance = Scalar::with_expr(4.0, "depth");
        assert!(!depth_only(&old, &next));
        next.distance = Scalar::new(-4.0);
        assert!(!depth_only(&old, &next));
    }
}
