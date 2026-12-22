use super::*;
use onecad_core::{math::Vec3, sketch::plane_from_point_normal};
use onecad_scene::{Camera, DVec3, Projection};

fn capture(number: u64) -> CaptureIdentity {
    onecad_scene::ViewSnapshot::new(
        onecad_scene::SceneIdentity {
            session: 1,
            scene: 2,
        },
        number,
        Camera::default(),
        onecad_scene::Viewport {
            width: 900.0,
            height: 560.0,
            scale_factor: 1.0,
        },
    )
    .unwrap()
    .identity()
}

fn pending_preview(capture: CaptureIdentity) -> (Entry, mpsc::Sender<Result<SketchPlane, String>>) {
    let (sender, receiver) = mpsc::channel();
    let candidate = Candidate::Face(onecad_core::ids::BodyId::new(), "face:test".into());
    (
        Entry {
            open: true,
            candidate: Some(candidate.clone()),
            capture: Some(capture),
            query: Some(Preview {
                candidate,
                capture,
                receiver: Arc::new(Mutex::new(receiver)),
            }),
            ..Default::default()
        },
        sender,
    )
}

#[test]
fn named_patch_picking_uses_frozen_plane_coordinates_and_refuses_off_patch() {
    for plane in [WorldPlane::XY, WorldPlane::XZ, WorldPlane::YZ] {
        let mut camera = Camera::default();
        align_camera(&mut camera, plane.plane());
        let view = onecad_scene::ViewSnapshot::new(
            onecad_scene::SceneIdentity {
                session: 1,
                scene: 1,
            },
            1,
            camera,
            onecad_scene::Viewport {
                width: 900.0,
                height: 560.0,
                scale_factor: 1.0,
            },
        )
        .unwrap();
        let extent = camera.offset.length() * 0.22;
        let (sx, sy) = picking::facing(&view, plane);
        for (factor, expected) in [(0.6, true), (0.01, false), (1.2, false)] {
            let point = plane
                .plane()
                .to_world(onecad_core::math::Vec2::new_unchecked(
                    sx * factor * extent,
                    sy * factor * extent,
                ));
            let projected = view.project(DVec3::new(point.x, point.y, point.z)).unwrap();
            assert_eq!(
                picking::patch_distance(&view, projected.logical, plane, extent).is_some(),
                expected
            );
        }
    }
}

fn oblique(offset: DVec3, projection: Projection) -> onecad_scene::ViewSnapshot {
    onecad_scene::ViewSnapshot::new(
        onecad_scene::SceneIdentity {
            session: 1,
            scene: 1,
        },
        1,
        Camera {
            offset,
            projection,
            ..Camera::default()
        },
        onecad_scene::Viewport {
            width: 900.0,
            height: 560.0,
            scale_factor: 1.0,
        },
    )
    .unwrap()
}

fn world(plane: WorldPlane, x: f64, y: f64) -> DVec3 {
    let point = plane
        .plane()
        .to_world(onecad_core::math::Vec2::new_unchecked(x, y));
    DVec3::new(point.x, point.y, point.z)
}

/// The box fixture with its outer top edge `pixels` screen pixels inside (negative) or
/// outside the pointer, `gap` nearer the eye than the XY patch point it covers.
fn box_at_patch(
    projection: Projection,
    gap: f64,
    pixels: f64,
) -> (
    onecad_scene::ViewSnapshot,
    onecad_scene::SceneSnapshot,
    onecad_scene::DVec2,
) {
    box_at_patch_from(DVec3::Z * 400.0, projection, gap, pixels)
}

fn box_at_patch_from(
    offset: DVec3,
    projection: Projection,
    gap: f64,
    pixels: f64,
) -> (
    onecad_scene::ViewSnapshot,
    onecad_scene::SceneSnapshot,
    onecad_scene::DVec2,
) {
    use onecad_scene::{BodyId, MeshLimits, SceneBody, SceneLimits, SceneSnapshot};
    let view = oblique(offset, projection);
    let extent = picking::patch_extent(&view);
    let (sx, sy) = picking::facing(&view, WorldPlane::XY);
    let target = world(WorldPlane::XY, sx * 0.5 * extent, sy * 0.5 * extent);
    let side = target.x.signum();
    let pointer = view.project(target).unwrap().logical;
    let ray = view.ray(pointer).unwrap();
    let at = target - ray.direction * gap;
    let body = SceneBody::new(
        BodyId::new(),
        1,
        Arc::from(&include_bytes!("../../../../fixtures/render/edge-policy/box.mesh1")[..]),
        MeshLimits::default(),
    )
    .unwrap();
    let (min, max) = (body.bounds().min, body.bounds().max);
    let outer = if side < 0.0 { min.x } else { max.x };
    let edge = DVec3::new(outer, (min.y + max.y) * 0.5, max.z);
    let shift = DVec3::X * (side * pixels * view.world_per_pixel(view.depth(at)));
    let placed = body
        .instance(
            BodyId::new(),
            onecad_scene::instances::OccurrencePath(vec![onecad_scene::instances::OccurrenceKey(
                1,
            )]),
            onecad_scene::DMat4::from_translation(at - edge - shift),
            true,
        )
        .unwrap();
    let scene =
        SceneSnapshot::new(view.identity().scene, vec![placed], SceneLimits::default()).unwrap();
    (view, scene, pointer)
}

#[test]
fn a_body_edge_occludes_the_origin_patch_behind_it() {
    for projection in [Projection::Perspective, Projection::Orthographic] {
        // Just inside the silhouette the edge wins the pick, but a face is visible there.
        let (view, scene, pointer) = box_at_patch(projection, 100.0, -4.0);
        let hit = onecad_scene::pick(&scene, &view, view.identity(), pointer)
            .unwrap()
            .unwrap();
        assert_eq!(hit.kind, onecad_render::HighlightKind::Edge);
        let body = scene.bodies()[0].body_id();
        let candidate = picking::nearest(&view, &scene, pointer);
        assert!(
            matches!(&candidate, Some(Candidate::Face(id, _)) if *id == body),
            "{projection:?}: {candidate:?}"
        );
        // Just outside it only the edge is under the pointer: no support at all.
        let (view, scene, pointer) = box_at_patch(projection, 100.0, 4.0);
        let candidate = picking::nearest(&view, &scene, pointer);
        assert_eq!(candidate, None, "{projection:?}");
    }
}

#[test]
fn an_origin_patch_nearer_than_the_body_or_clear_of_it_still_wins() {
    for projection in [Projection::Perspective, Projection::Orthographic] {
        for (gap, pixels) in [(-100.0, -4.0), (-100.0, 4.0), (100.0, 40.0)] {
            let (view, scene, pointer) = box_at_patch(projection, gap, pixels);
            assert_eq!(
                picking::nearest(&view, &scene, pointer),
                Some(Candidate::Named(WorldPlane::XY)),
                "{projection:?} {gap} {pixels}"
            );
        }
    }
}

#[test]
fn a_face_behind_the_origin_patch_is_not_picked_past_a_nearer_edge() {
    use onecad_scene::{SceneLimits, SceneSnapshot};
    for projection in [Projection::Perspective, Projection::Orthographic] {
        let (view, near, pointer) = box_at_patch(projection, 100.0, 4.0);
        let nearest = |bodies: &[&SceneSnapshot]| {
            let bodies = bodies.iter().map(|s| s.bodies()[0].clone()).collect();
            let identity = view.identity().scene;
            let scene = SceneSnapshot::new(identity, bodies, SceneLimits::default()).unwrap();
            picking::nearest(&view, &scene, pointer)
        };
        // Edge, patch, face: the face is seen through the patch the edge hides.
        let (_, behind, _) = box_at_patch(projection, -100.0, -5.0);
        let patch = Some(Candidate::Named(WorldPlane::XY));
        assert_eq!(nearest(&[&behind]), patch, "{projection:?}");
        assert_eq!(nearest(&[&near, &behind]), None, "{projection:?}");
        // Edge, face, patch: nothing covers the face.
        let (_, between, _) = box_at_patch(projection, 50.0, -5.0);
        let body = between.bodies()[0].body_id();
        let candidate = nearest(&[&near, &between]);
        assert!(
            matches!(&candidate, Some(Candidate::Face(id, _)) if *id == body),
            "{projection:?}: {candidate:?}"
        );
    }
}

/// Rounding decides which of two coincident planes is nearer; the face stays pickable
/// right up to its edges.
#[test]
fn a_face_in_the_plane_of_the_origin_patch_is_picked_beside_its_edge() {
    for projection in [Projection::Perspective, Projection::Orthographic] {
        for gap in [-1e-6, 0.0, 1e-6] {
            let offset = DVec3::new(400.0, -330.0, 270.0);
            let (view, scene, pointer) = box_at_patch_from(offset, projection, gap, -4.0);
            let hit = |policy| {
                let capture = view.identity();
                onecad_scene::pick_with_policy(&scene, &view, capture, pointer, policy)
                    .unwrap()
                    .unwrap()
            };
            let edge = hit(onecad_scene::PickPolicy::FacesAndEdges);
            let face = hit(onecad_scene::PickPolicy::FacesOnly);
            assert_eq!(edge.kind, onecad_render::HighlightKind::Edge);
            assert!(edge.ray_distance < face.ray_distance - 0.1);
            let candidate = picking::nearest(&view, &scene, pointer);
            assert!(
                matches!(&candidate, Some(Candidate::Face(_, _))),
                "{projection:?} {gap}: {candidate:?}"
            );
        }
    }
}

/// Every patch lies in the viewer's quadrant, is hit at its center at the exact ray
/// distance, and is not hit at the center of the mirrored quadrants.
fn assert_patches_face(offset: DVec3, projection: Projection, planes: &[WorldPlane]) {
    let view = oblique(offset, projection);
    let extent = picking::patch_extent(&view);
    for plane in planes.iter().copied() {
        let (sx, sy) = picking::facing(&view, plane);
        let center = world(plane, sx * 0.6 * extent, sy * 0.6 * extent);
        for axis in 0..3 {
            assert!(
                center[axis].abs() < 1e-9 || center[axis].signum() == offset[axis].signum(),
                "{plane:?} {projection:?} {offset:?}: patch at {center:?}"
            );
        }
        let pointer = view.project(center).unwrap().logical;
        let ray = view.ray(pointer).unwrap();
        let distance = picking::patch_distance(&view, pointer, plane, extent)
            .unwrap_or_else(|| panic!("{plane:?} {projection:?} {offset:?}: center missed"));
        assert!((distance - (center - ray.origin).dot(ray.direction)).abs() < 1e-6);
        for (mx, my) in [(-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
            let mirrored = world(plane, mx * sx * 0.6 * extent, my * sy * 0.6 * extent);
            let pointer = view.project(mirrored).unwrap().logical;
            assert_eq!(
                picking::patch_distance(&view, pointer, plane, extent),
                None,
                "{plane:?} {projection:?} {offset:?}"
            );
        }
    }
}

#[test]
fn patches_face_the_viewer_in_every_oblique_octant() {
    for projection in [Projection::Perspective, Projection::Orthographic] {
        for octant in 0..8 {
            let sign = |bit: i32| if octant & (1 << bit) == 0 { 1.0 } else { -1.0 };
            let offset = DVec3::new(400.0 * sign(0), 330.0 * sign(1), 270.0 * sign(2));
            assert_patches_face(
                offset,
                projection,
                &[WorldPlane::XY, WorldPlane::XZ, WorldPlane::YZ],
            );
        }
    }
}

#[test]
fn patches_flip_across_a_quadrant_boundary() {
    for projection in [Projection::Perspective, Projection::Orthographic] {
        // The plane normal to the crossed axis is seen edge-on, so only the others count.
        for (axis, planes) in [
            (0, [WorldPlane::XY, WorldPlane::XZ]),
            (1, [WorldPlane::XY, WorldPlane::YZ]),
            (2, [WorldPlane::XZ, WorldPlane::YZ]),
        ] {
            for side in [-0.01, 0.01] {
                let mut offset = DVec3::new(400.0, -330.0, 270.0);
                offset[axis] = side;
                assert_patches_face(offset, projection, &planes);
            }
        }
    }
}

#[test]
fn exact_face_preview_requires_current_candidate_and_capture() {
    let (mut entry, sender) = pending_preview(capture(1));
    sender.send(Ok(WorldPlane::XZ.plane())).unwrap();
    poll_preview(&mut entry, capture(2));
    assert!(entry.plane.is_none());
    let (mut entry, sender) = pending_preview(capture(1));
    entry.candidate = Some(Candidate::Named(WorldPlane::XY));
    sender.send(Ok(WorldPlane::XZ.plane())).unwrap();
    poll_preview(&mut entry, capture(1));
    assert!(entry.plane.is_none());
    let (mut entry, sender) = pending_preview(capture(1));
    sender.send(Ok(WorldPlane::XZ.plane())).unwrap();
    poll_preview(&mut entry, capture(1));
    assert_eq!(entry.plane, Some(WorldPlane::XZ.plane()));
}

#[test]
fn cancel_drops_preview_and_armed_click_without_admission() {
    let (mut entry, sender) = pending_preview(capture(1));
    entry.accept = entry
        .candidate
        .clone()
        .map(|candidate| (candidate, capture(1)));
    entry.dismiss();
    assert!(!entry.open);
    assert!(entry.query.is_none() && entry.accept.is_none() && entry.plane.is_none());
    assert!(sender.send(Ok(WorldPlane::XY.plane())).is_err());
    assert!(entry.pending.is_none());
}

#[test]
fn refused_face_preview_cancels_armed_click_without_xy_fallback() {
    let (mut entry, sender) = pending_preview(capture(1));
    entry.accept = entry
        .candidate
        .clone()
        .map(|candidate| (candidate, capture(1)));
    sender.send(Err("Face is not planar".into())).unwrap();
    poll_preview(&mut entry, capture(1));
    assert!(entry.plane.is_none() && entry.accept.is_none() && entry.pending.is_none());
    assert_eq!(entry.message.as_deref(), Some("Face is not planar"));
}

#[test]
fn camera_uses_persisted_world_and_exact_face_axes() {
    let tilted = plane_from_point_normal(
        Vec3::new(12.0, -5.0, 8.0).unwrap(),
        Vec3::new(0.6, 0.0, 0.8).unwrap(),
    );
    for plane in [
        WorldPlane::XY.plane(),
        WorldPlane::XZ.plane(),
        WorldPlane::YZ.plane(),
        tilted,
    ] {
        let mut camera = Camera::default();
        let distance = camera.offset.length();
        align_camera(&mut camera, plane);
        let basis = camera.basis().unwrap();
        let vector = |v: Vec3| DVec3::new(v.x, v.y, v.z);
        assert!((basis.right - vector(plane.x_axis)).length() < 1e-12);
        assert!((basis.up - vector(plane.y_axis)).length() < 1e-12);
        assert!((basis.back - vector(plane.normal)).length() < 1e-12);
        assert_eq!(camera.target, vector(plane.origin));
        assert!((camera.offset.length() - distance).abs() < 1e-12);
        assert_eq!(camera.projection, Projection::Orthographic);
    }
}

fn owned(lease: &Arc<()>) -> (Entry, SketchCandidateControl) {
    let control = SketchCandidateControl::default();
    let entry = Entry {
        open: true,
        pending: Some(Pending {
            control: control.clone(),
            lease: Arc::downgrade(lease),
            cancelled: None,
        }),
        ..Default::default()
    };
    (entry, control)
}

#[test]
fn entry_cancel_keeps_executing_service_owner() {
    let lease = Arc::new(());
    let (mut entry, control) = owned(&lease);
    entry.dismiss();
    entry.settle();
    assert!(entry.open);
    assert_eq!(entry.pending.as_ref().unwrap().cancelled, Some(true));
    assert!(!control.cancel());
    // A repeated cancel must not turn the won cancel into a reported admission.
    entry.dismiss();
    assert_eq!(entry.pending.as_ref().unwrap().cancelled, Some(true));
    drop(lease);
    entry.settle();
    assert!(!entry.open && entry.pending.is_none());
}

#[test]
fn ownership_outlives_idle_frames_until_the_delivery_is_applied() {
    let lease = Arc::new(());
    // The service moves a clone into its delivery before the request is consumed.
    let delivery = lease.clone();
    let (mut entry, control) = owned(&lease);
    drop(lease);
    for _ in 0..3 {
        entry.settle();
    }
    assert!(entry.open && entry.pending.is_some());
    drop(delivery);
    entry.settle();
    assert!(!entry.open && entry.pending.is_none());
    // Never cancelled: the request's own control remained untouched.
    assert!(control.cancel());
}

#[test]
fn refused_submit_releases_ownership_without_cancelling() {
    let lease = Arc::new(());
    let (mut entry, control) = owned(&lease);
    // A refused submit drops the request, and with it the only strong lease.
    drop(lease);
    entry.settle();
    assert!(!entry.open && entry.pending.is_none());
    assert!(control.cancel());
}

#[test]
fn settle_leaves_unowned_chooser_open() {
    let mut entry = Entry {
        open: true,
        ..Default::default()
    };
    entry.settle();
    assert!(entry.open);
}
