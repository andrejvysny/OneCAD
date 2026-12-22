use super::{App, Candidate, WorldPlane};
use onecad_scene::{DVec2, DVec3, SceneSnapshot, ViewSnapshot};

pub(super) fn candidate_at(
    painter: &egui::Painter,
    rect: egui::Rect,
    view: &ViewSnapshot,
    display: &crate::bridge::Display,
    logical: Option<DVec2>,
    app: &App,
) -> Option<Candidate> {
    let extent = patch_extent(view);
    for (name, plane) in PATCHES {
        let color = normal_color(app, plane);
        paint_patch(painter, rect, view, (name, plane, color), extent);
    }
    logical.and_then(|point| nearest(view, &display.scene, point))
}

const PATCHES: [(&str, WorldPlane); 3] = [
    ("XY", WorldPlane::XY),
    ("XZ", WorldPlane::XZ),
    ("YZ", WorldPlane::YZ),
];

pub(super) fn patch_extent(view: &ViewSnapshot) -> f64 {
    (view.camera().offset.length() * 0.22).clamp(1.0, 1.0e6)
}

/// The nearest support under the pointer. A body hides the patches behind it even where
/// only its edge is under the pointer, and an edge itself is never a support.
pub(super) fn nearest(
    view: &ViewSnapshot,
    scene: &SceneSnapshot,
    point: DVec2,
) -> Option<Candidate> {
    let extent = patch_extent(view);
    let (mut depth, mut candidate) = body_hit(view, scene, point).unwrap_or((f64::INFINITY, None));
    for (_, plane) in PATCHES {
        if let Some(distance) = patch_distance(view, point, plane, extent)
            && distance < depth
        {
            (depth, candidate) = (distance, Some(Candidate::Named(plane)));
        }
    }
    candidate
}

/// The distance at which bodies start to hide patches, with the face visible under the pointer.
fn body_hit(
    view: &ViewSnapshot,
    scene: &SceneSnapshot,
    point: DVec2,
) -> Option<(f64, Option<Candidate>)> {
    use onecad_scene::PickPolicy::{FacesAndEdges, FacesOnly};
    let pick = |policy| {
        onecad_scene::pick_with_policy(scene, view, view.identity(), point, policy)
            .ok()
            .flatten()
    };
    let hit = pick(FacesAndEdges)?;
    let face = if hit.kind == onecad_render::HighlightKind::Face {
        Some(hit)
    } else {
        pick(FacesOnly)
    };
    let depth = face.map_or(hit.ray_distance, |face| {
        face.ray_distance.min(hit.ray_distance)
    });
    Some((
        depth,
        face.map(|face| Candidate::Face(face.body_id, face.topology_id.to_owned())),
    ))
}

fn paint_patch(
    painter: &egui::Painter,
    rect: egui::Rect,
    view: &ViewSnapshot,
    patch: (&str, WorldPlane, egui::Color32),
    extent: f64,
) {
    let (name, plane, color) = patch;
    let (sx, sy) = facing(view, plane);
    let points: Option<Vec<_>> = [(0.15, 0.15), (1.0, 0.15), (1.0, 1.0), (0.15, 1.0)]
        .into_iter()
        .map(|(x, y)| {
            let point = plane
                .plane()
                .to_world(onecad_core::math::Vec2::new_unchecked(
                    sx * x * extent,
                    sy * y * extent,
                ));
            view.project(vector(point))
                .map(|point| rect.min + egui::vec2(point.logical.x as f32, point.logical.y as f32))
        })
        .collect();
    let Some(points) = points else {
        return;
    };
    let center = points
        .iter()
        .fold(egui::Vec2::ZERO, |sum, point| sum + point.to_vec2())
        / 4.0;
    painter.add(egui::Shape::convex_polygon(
        points,
        color.linear_multiply(0.12),
        egui::Stroke::new(1.0, color),
    ));
    painter.text(
        center.to_pos2(),
        egui::Align2::CENTER_CENTER,
        name,
        egui::FontId::proportional(14.0),
        color,
    );
}

pub(super) fn patch_distance(
    view: &ViewSnapshot,
    point: DVec2,
    plane: WorldPlane,
    extent: f64,
) -> Option<f64> {
    let ray = view.ray(point).ok()?;
    let frame = plane.plane();
    let denominator = ray.direction.dot(vector(frame.normal));
    if denominator.abs() < 1e-8 {
        return None;
    }
    let distance = (vector(frame.origin) - ray.origin).dot(vector(frame.normal)) / denominator;
    let world = ray.origin + ray.direction * distance;
    let local = frame.to_sketch(onecad_core::math::Vec3::new_unchecked(
        world.x, world.y, world.z,
    ));
    let (sx, sy) = facing(view, plane);
    (distance > 0.0
        && (0.15 * extent..=extent).contains(&(sx * local.x))
        && (0.15 * extent..=extent).contains(&(sy * local.y)))
    .then_some(distance)
}

/// Quadrant signs that put a plane patch on the side of each axis facing the viewer, so the
/// patches open toward the camera instead of hiding behind the origin.
pub(super) fn facing(view: &ViewSnapshot, plane: WorldPlane) -> (f64, f64) {
    let frame = plane.plane();
    let toward = view.camera().offset;
    let sign = |axis: onecad_core::math::Vec3| {
        if vector(axis).dot(toward) < 0.0 {
            -1.0
        } else {
            1.0
        }
    };
    (sign(frame.x_axis), sign(frame.y_axis))
}

fn vector(value: onecad_core::math::Vec3) -> DVec3 {
    DVec3::new(value.x, value.y, value.z)
}

/// Patches take the color of the world axis perpendicular to them, matching the viewport axes.
fn normal_color(app: &App, plane: WorldPlane) -> egui::Color32 {
    let normal = vector(plane.plane().normal);
    [
        (DVec3::X, app.theme.axis_x),
        (DVec3::Y, app.theme.axis_y),
        (DVec3::Z, app.theme.axis_z),
    ]
    .into_iter()
    .max_by(|a, b| normal.dot(a.0).abs().total_cmp(&normal.dot(b.0).abs()))
    .map_or(app.theme.axis_z, |(_, color)| color)
}
