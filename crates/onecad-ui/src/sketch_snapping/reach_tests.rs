//! The bounds check must skip distant curves and never change what a pointer snaps to.
use super::*;
use crate::sketch_snapping::curves::{Curve, probe};

/// Deterministic values in `0..1`; the sketches must be the same on every host.
struct Random(u64);

impl Random {
    fn unit(&mut self) -> f64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 11) as f64 / (1_u64 << 53) as f64
    }
    fn within(&mut self, low: f64, high: f64) -> f64 {
        low + (high - low) * self.unit()
    }
}

fn add_curve(sketch: &mut Sketch, random: &mut Random) {
    let mut at = |random: &mut Random| {
        let (x, y) = (random.within(-60.0, 60.0), random.within(-60.0, 60.0));
        (x, y, add_point(sketch, x, y))
    };
    let (x, y, first) = at(random);
    let id = EntityId::new();
    let radius = random.within(0.05, 45.0);
    let entity = match (random.unit() * 4.0) as u8 {
        0 => SketchEntity::line(id, first, at(random).2, false),
        // Short lines are the common case; long ones cross the whole view.
        1 => {
            let near = add_point(sketch, x + random.within(-3.0, 3.0), y + radius * 0.1);
            SketchEntity::line(id, first, near, false)
        }
        2 => SketchEntity::circle(id, first, radius, false).unwrap(),
        _ => {
            let start = random.within(-7.0, 7.0);
            let end = start + random.within(-7.0, 7.0);
            SketchEntity::arc(id, first, radius, start, end, false).unwrap()
        }
    };
    sketch.add_entity(entity).unwrap();
}

/// Straight down, oblique, and so close that curves reach behind a perspective camera.
fn cameras() -> Vec<Camera> {
    let mut cameras = Vec::new();
    for projection in [Projection::Orthographic, Projection::Perspective] {
        for offset in [
            DVec3::new(0.0, 0.0, 60.0),
            DVec3::new(35.0, -50.0, 20.0),
            DVec3::new(2.0, -9.0, 1.5),
        ] {
            cameras.push(Camera {
                offset,
                projection,
                ..Camera::default()
            });
        }
    }
    cameras
}

fn camera_view(camera: Camera) -> ViewSnapshot {
    let viewport = view(1.0, 100.0).viewport();
    let scene = SceneIdentity {
        session: 1,
        scene: 1,
    };
    ViewSnapshot::new(scene, 1, camera, viewport).unwrap()
}

/// What the unchanged search would have done with a curve that the bounds check skipped.
fn search_reaches(curve: Curve, request: &SnapRequest<'_>) -> bool {
    curve
        .nearest(request)
        .and_then(|value| project(request, value))
        .is_some_and(|screen| {
            f64::from(screen.distance(request.pointer))
                <= request.settings.tolerance + request.settings.hysteresis
        })
}

/// A pointer around the reach of some point when one projects, else anywhere.
fn aim(request: &SnapRequest<'_>, random: &mut Random) -> Pos2 {
    let offset = |random: &mut Random, low: f64, high: f64| {
        egui::vec2(
            random.within(low, high) as f32,
            random.within(low, high) as f32,
        )
    };
    let entities = request.sketch.entities();
    let entity = &entities[(random.unit() * entities.len() as f64) as usize];
    let near = match entity {
        SketchEntity::Point { at, .. } => project(request, *at),
        _ => None,
    };
    near.map(|at| at + offset(random, -14.0, 14.0))
        .filter(|at| request.rect.contains(*at))
        .unwrap_or_else(|| request.rect.min + offset(random, 0.0, 600.0))
}

#[derive(Default)]
struct Seen {
    skipped: usize,
    behind_camera: usize,
    snapped: usize,
}

fn compare(request: &SnapRequest<'_>, seen: &mut Seen) {
    for entity in request.sketch.entities() {
        let Some(curve) = Curve::from_entity(request.sketch, entity) else {
            continue;
        };
        if curve.out_of_reach(request) {
            assert!(!search_reaches(curve, request), "{entity:?}");
            seen.skipped += 1;
        } else if curve.nearest(request).is_none() {
            seen.behind_camera += 1;
        }
    }
    let checked = resolve(request);
    probe::FULL_SCAN.set(true);
    let full = resolve(request);
    probe::FULL_SCAN.set(false);
    assert_eq!(checked.winner, full.winner, "at {:?}", request.pointer);
    assert_eq!(checked.suppressed_present, full.suppressed_present);
    seen.snapped += usize::from(checked.winner.is_some());
}

#[test]
fn skipping_distant_curves_never_changes_the_resolution() {
    let mut random = Random(7);
    for camera in cameras() {
        let view = camera_view(camera);
        let mut seen = Seen::default();
        for _ in 0..4 {
            let mut sketch = sketch();
            for _ in 0..40 {
                add_curve(&mut sketch, &mut random);
            }
            let mut held = None;
            for step in 0..24 {
                let mut request = request(&sketch, &view);
                request.settings.grid_step = (step % 3 == 0).then_some(1.0);
                request.settings.polar_step_degrees = Some(15.0);
                request.anchor = (step % 2 == 0).then(|| (Vec2::new(1.0, 2.0).unwrap(), None));
                request.pointer = aim(&request, &mut random);
                request.previous = held.as_ref();
                compare(&request, &mut seen);
                held = resolve_snap(&request).or(held);
            }
        }
        assert!(seen.skipped > 1000 && seen.snapped > 20, "{camera:?}");
        // The orthographic eye stands behind the whole sketch, so everything projects there.
        assert!(
            camera.projection == Projection::Orthographic
                || camera.offset.z > 2.0
                || seen.behind_camera > 0,
            "the close perspective view must exercise curves that do not project"
        );
    }
}

#[test]
fn a_remembered_source_resolves_as_a_fresh_one_after_every_edit() {
    let ctx = egui::Context::default();
    let mut random = Random(11);
    let mut sketch = sketch();
    let view = view(1.0, 100.0);
    for _ in 0..40 {
        add_curve(&mut sketch, &mut random);
        for _ in 0..6 {
            let mut request = request(&sketch, &view);
            request.pointer = aim(&request, &mut random);
            let remembered = resolve_in(&ctx, &request);
            assert_eq!(remembered.winner, resolve(&request).winner);
        }
        let fresh = snap_source(&sketch, &view, 1);
        assert_eq!(remembered_source(&ctx, &sketch, &view, 1), fresh);
    }
}

#[test]
fn only_curves_near_the_pointer_are_searched() {
    let mut sketch = sketch();
    for index in 0..100_u8 {
        let (x, y) = (f64::from(index % 10) * 6.0, f64::from(index / 10) * 6.0);
        let start = add_point(&mut sketch, x, y);
        let id = EntityId::new();
        let curve = if index % 2 == 0 {
            let end = add_point(&mut sketch, x + 2.0, y);
            SketchEntity::line(id, start, end, false)
        } else {
            SketchEntity::circle(id, start, 1.0, false).unwrap()
        };
        sketch.add_entity(curve).unwrap();
    }
    let view = view(1.0, 100.0);
    let mut request = request(&sketch, &view);
    request.pointer = project(&request, Vec2::new(13.0, 0.5).unwrap()).unwrap();
    probe::SEARCHES.set(0);
    assert_eq!(resolve_snap(&request).unwrap().kind, SnapKind::Midpoint);
    assert_eq!(probe::SEARCHES.get(), 1, "one line is within reach");
}
