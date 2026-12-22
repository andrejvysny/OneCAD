//! The orthographic eye, the clip range, projection, rays, picking and fit all follow the
//! captured camera's own near/far range, not the default one.
mod support;
use onecad_scene::*;
use support::*;

const RANGES: [(f64, f64); 5] = [
    (CAMERA_NEAR, CAMERA_FAR),
    (0.25, 5_000.0),
    // Near lies beyond half of far: the usable range starts past far / 2.
    (3.0, 5.0),
    (0.001, 1.0),
    (1.0, 1_000_000.0),
];
const VIEWPORT: Viewport = Viewport {
    width: 800.0,
    height: 600.0,
    scale_factor: 1.0,
};

fn capture(camera: Camera) -> ViewSnapshot {
    ViewSnapshot::new(identity(), 11, camera, VIEWPORT).unwrap()
}

fn orthographic(near: f64, far: f64) -> Camera {
    Camera {
        near,
        far,
        ..camera(Projection::Orthographic)
    }
}

fn fitted(bounds: Bounds, camera: Camera) -> Result<ViewSnapshot, SceneError> {
    let fit = fit_camera(bounds, camera, VIEWPORT, None)?;
    Ok(capture(Camera {
        target: fit.target,
        offset: camera.offset.normalize() * fit.distance,
        ..camera
    }))
}

fn ndc_depth(view: &ViewSnapshot, point: DVec3) -> f64 {
    let clip = view.view_projection() * point.extend(1.0);
    clip.z / clip.w
}

fn cube(size: f64) -> (Bounds, SceneSnapshot) {
    let h = size / 2.0;
    let corner = |i: usize| {
        [0, 1, 2].map(|axis| {
            if i >> axis & 1 == 1 {
                h as f32
            } else {
                -h as f32
            }
        })
    };
    let vertices: Vec<_> = (0..8).map(corner).collect();
    let quads = [
        [0, 2, 3, 1],
        [4, 5, 7, 6],
        [0, 1, 5, 4],
        [2, 6, 7, 3],
        [0, 4, 6, 2],
        [1, 3, 7, 5],
    ];
    let triangles: Vec<_> = quads
        .iter()
        .flat_map(|q| [[q[0], q[1], q[2]], [q[0], q[2], q[3]]])
        .collect();
    let bounds = Bounds::new(DVec3::splat(-h), DVec3::splat(h)).unwrap();
    (bounds, scene(&vertices, &triangles, &[]))
}

#[test]
fn an_orthographic_target_is_visible_in_every_valid_clip_range() {
    for (near, far) in RANGES {
        for distance in [0.5, 10.0, 50_000.0] {
            let camera = orthographic(near, far);
            let view = capture(Camera {
                offset: camera.offset.normalize() * distance,
                ..camera
            });
            let target = view
                .project(DVec3::ZERO)
                .unwrap_or_else(|| panic!("target clipped: near {near}, far {far}, {distance}"));
            assert!((target.logical - DVec2::new(400.0, 300.0)).length() < 1e-9);
            assert!((0.0..=1.0).contains(&ndc_depth(&view, DVec3::ZERO)));
        }
    }
}

#[test]
fn the_orthographic_clip_limits_are_the_cameras_own() {
    let (near, far) = (0.25, 5_000.0);
    let view = capture(orthographic(near, far));
    let half = (far - near) / 2.0;
    for (y, depth) in [(-half, near), (half, far)] {
        let point = DVec3::new(2.0, y, 1.0);
        assert_eq!(view.project(point).expect("limit is inside").depth, depth);
        let outside = DVec3::new(2.0, y + y.signum() * 1e-3, 1.0);
        assert!(view.project(outside).is_none(), "{outside} is outside");
    }
    assert!(ndc_depth(&view, DVec3::Y * -half).abs() < 1e-9);
    assert!((ndc_depth(&view, DVec3::Y * half) - 1.0).abs() < 1e-9);
}

#[test]
fn an_orthographic_ray_passes_through_the_point_it_was_projected_from() {
    let skew = Camera {
        offset: DVec3::new(40.0, -70.0, 30.0),
        roll_radians: 0.4,
        ..orthographic(0.25, 5_000.0)
    };
    let view = capture(skew);
    for point in [
        DVec3::ZERO,
        DVec3::new(12.0, -7.0, 5.0),
        DVec3::new(-20.0, 15.0, -9.0),
        view.basis().back * 2_000.0,
        view.basis().back * -2_000.0,
    ] {
        let ray = view.ray(view.project(point).unwrap().logical).unwrap();
        let along = (point - ray.origin).dot(ray.direction);
        assert!(along >= skew.near && along <= skew.far);
        assert!((ray.origin + ray.direction * along - point).length() < 1e-6);
    }
}

#[test]
fn a_fitted_cube_is_inside_the_viewport_and_pickable() {
    let (bounds, scene) = cube(10.0);
    for offset in [
        DVec3::new(0.0, -10.0, 0.0),
        DVec3::new(400.0, -400.0, 300.0),
    ] {
        let view = fitted(
            bounds,
            Camera {
                offset,
                ..orthographic(0.25, 5_000.0)
            },
        )
        .unwrap();
        for corner in bounds.corners() {
            let p = view.project(corner).expect("corner is inside the range");
            assert!((0.0..=800.0).contains(&p.logical.x) && (0.0..=600.0).contains(&p.logical.y));
        }
        for picker in [pick, pick_brute_force] {
            let hit = picker(&scene, &view, view.identity(), DVec2::new(400.0, 300.0))
                .unwrap()
                .expect("the cube is under the viewport centre");
            assert_eq!(hit.topology_id, "f:1");
        }
    }
}

#[test]
fn switching_to_orthographic_keeps_the_target_and_its_apparent_size() {
    let perspective = Camera {
        projection: Projection::Perspective,
        ..orthographic(0.25, 5_000.0)
    };
    let (p, o) = (capture(perspective), capture(orthographic(0.25, 5_000.0)));
    for point in [DVec3::ZERO, DVec3::new(2.0, 0.0, 1.0)] {
        let (p, o) = (p.project(point).unwrap(), o.project(point).unwrap());
        assert!((p.logical - o.logical).length() < 1e-9);
    }
}

#[test]
fn an_orthographic_fit_refuses_only_bounds_deeper_than_the_clip_range() {
    let camera = orthographic(0.25, 5_000.0);
    let slab = |depth: f64| {
        let half = DVec3::new(5.0, depth / 2.0, 5.0);
        Bounds::new(-half, half).unwrap()
    };
    let deepest = slab(camera.far - camera.near);
    let view = fitted(deepest, camera).unwrap();
    for corner in deepest.corners() {
        assert!(view.project(corner).is_some(), "{corner} is clipped");
    }
    assert!(fitted(slab(camera.far - camera.near + 0.01), camera).is_err());
    // Wide, flat bounds need an apparent distance beyond far, not depth.
    let half = DVec3::new(4_500.0, 5.0, 4_500.0);
    let wide = Bounds::new(-half, half).unwrap();
    let view = fitted(wide, camera).unwrap();
    assert!(view.camera().offset.length() > camera.far);
    for corner in wide.corners() {
        assert!(view.project(corner).is_some(), "{corner} is clipped");
    }
}
