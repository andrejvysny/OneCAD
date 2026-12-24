//! A pick may only ignore curves that it could never reach, and each point projects once.
use super::tests::session;
use super::*;
use onecad_scene::{Camera, Projection};

/// Scattered but fixed values in `0..1`.
fn scatter(index: usize) -> f64 {
    (index as f64 * 0.618_033_988_749_895).fract()
}

fn curves(session: &mut SketchSession, count: usize) {
    let sketch = &mut session.authoritative;
    for index in 0..count {
        let value = |slot: usize| scatter(index * 7 + slot);
        let mut point = |x: f64, y: f64| {
            let id = EntityId::new();
            let at = Vec2::new(x, y).unwrap();
            let point = SketchEntity::point(id, at, false, false);
            sketch.add_entity(point).unwrap();
            id
        };
        let (x, y) = (value(0) * 90.0 - 45.0, value(1) * 90.0 - 45.0);
        let (id, center, radius) = (EntityId::new(), point(x, y), 0.1 + value(2) * 20.0);
        let turn = value(3) * 9.0 - 4.5;
        let curve = match index % 4 {
            0 => SketchEntity::line(id, center, point(x + radius, y - turn), false),
            1 => SketchEntity::circle(id, center, radius, false).unwrap(),
            2 => SketchEntity::arc(id, center, radius, turn, turn + value(4) * 6.0, false).unwrap(),
            _ => SketchEntity::ellipse(id, center, radius, radius * 0.3, turn, false).unwrap(),
        };
        sketch.add_entity(curve).unwrap();
    }
}

/// Straight down, oblique, and with curves behind the eye.
fn views(view: &ViewSnapshot) -> Vec<ViewSnapshot> {
    let camera = |projection, x, y, z| Camera {
        offset: DVec3::new(x, y, z),
        projection,
        ..Default::default()
    };
    [
        camera(Projection::Orthographic, 0.0, 0.0, 100.0),
        camera(Projection::Orthographic, 40.0, -60.0, 20.0),
        camera(Projection::Perspective, 40.0, -60.0, 20.0),
        camera(Projection::Perspective, 2.0, -9.0, 1.5),
    ]
    .map(|camera| {
        let scene = view.identity().scene;
        ViewSnapshot::new(scene, 1, camera, view.viewport()).unwrap()
    })
    .into()
}

/// Every pair of neighbours, both ends projected for each pair.
fn segments(
    rect: Rect,
    view: &ViewSnapshot,
    plane: SketchPlane,
    points: &[Vec2],
) -> Vec<[Pos2; 2]> {
    let ends = |pair: &[Vec2]| {
        Some([
            project(rect, view, plane, pair[0])?,
            project(rect, view, plane, pair[1])?,
        ])
    };
    points.windows(2).filter_map(ends).collect()
}

/// `pick_sketch` as it was before curves out of reach were skipped.
fn full_pick(
    sketch: &Sketch,
    plane: SketchPlane,
    rect: Rect,
    view: &ViewSnapshot,
    position: Pos2,
    radius: f32,
) -> PickResult {
    let (mut points, mut curves) = (Candidates::new(radius), Candidates::new(radius));
    let owned = owned_points(sketch);
    for entity in sketch.entities() {
        if matches!(entity, SketchEntity::Point { id, .. } if owned.contains_key(id)) {
            continue;
        }
        for target in normalized_handles(sketch, entity, &owned) {
            let at = target.point_coordinates(sketch);
            if let Some(screen) = at.and_then(|at| project(rect, view, plane, at)) {
                points.consider(target, screen.distance(position));
            }
        }
        if let Some(path) = entity_points(sketch, entity, rect, view, plane) {
            let distance = segments(rect, view, plane, &path)
                .into_iter()
                .map(|[a, b]| segment_distance(position, a, b))
                .fold(f32::INFINITY, f32::min);
            curves.consider(SketchTarget::Entity(entity.id()), distance);
        }
    }
    let points = points.result();
    if points != PickResult::None {
        points
    } else {
        curves.result()
    }
}

#[test]
fn skipping_curves_out_of_reach_never_changes_a_pick() {
    let (mut session, rect, view) = session();
    curves(&mut session, 60);
    let (sketch, plane) = (&session.authoritative, session.plane);
    for view in views(&view) {
        let (mut unique, mut ambiguous) = (0, 0);
        for index in 0..400 {
            let position = rect.min
                + egui::vec2(
                    scatter(index) as f32 * rect.width(),
                    index as f32 / 400.0 * rect.height(),
                );
            for radius in [DEFAULT_PICK_RADIUS, 22.0] {
                let pick = pick_sketch(sketch, plane, rect, &view, position, radius);
                let full = full_pick(sketch, plane, rect, &view, position, radius);
                assert_eq!(pick, full, "at {position:?}");
                unique += usize::from(matches!(pick, PickResult::Unique(_)));
                ambiguous += usize::from(matches!(pick, PickResult::Ambiguous(_)));
            }
        }
        assert!(unique > 20 && ambiguous > 0, "{unique} {ambiguous}");
    }
}

#[test]
fn only_curves_near_the_pointer_are_sampled() {
    let (mut session, rect, view) = session();
    curves(&mut session, 60);
    let sketch = &session.authoritative;
    let SketchEntity::Circle { center, radius, .. } = sketch.entities()[4] else {
        panic!("the second curve is a circle");
    };
    let at = point(sketch, center).unwrap();
    let on_circle = Vec2::new(at.x + radius, at.y).unwrap();
    let position = project(rect, &view, session.plane, on_circle).unwrap();
    SAMPLED.set(0);
    let pick = pick_sketch(sketch, session.plane, rect, &view, position, 8.0);
    assert_ne!(pick, PickResult::None);
    assert!((1..12).contains(&SAMPLED.get()), "{}", SAMPLED.get());
}

#[test]
fn a_path_gives_the_same_segments_with_one_projection_per_point() {
    let (mut session, rect, view) = session();
    curves(&mut session, 60);
    let (sketch, plane) = (&session.authoritative, session.plane);
    let (mut whole, mut cut) = (0, 0);
    for view in views(&view) {
        for entity in sketch.entities() {
            let Some(path) = entity_points(sketch, entity, rect, &view, plane) else {
                continue;
            };
            let expected = segments(rect, &view, plane, &path);
            let actual: Vec<_> = screen_segments(rect, &view, plane, &path).collect();
            assert_eq!(actual, expected);
            *(if expected.len() + 1 == path.len() {
                &mut whole
            } else {
                &mut cut
            }) += 1;
        }
    }
    assert!(whole > 100 && cut > 10, "{whole} {cut}");
    assert_eq!(screen_segments(rect, &view, plane, &[]).count(), 0);
}
