mod support;
use onecad_scene::*;
use support::*;

#[test]
fn indexed_and_brute_force_match_across_bvh_splits_clips_roll_and_dpi() {
    let (mut vertices, mut triangles, mut edges) = (Vec::new(), Vec::new(), Vec::new());
    for row in -6..=6 {
        for column in -6..=6 {
            let (x, z) = (column as f32 * 0.7, row as f32 * 0.7);
            let y = ((row * 17 + column * 13) % 5) as f32 * 0.2;
            let first = vertices.len() as u32;
            vertices.extend([[x, y, z], [x + 0.6, y, z], [x, y, z + 0.6]]);
            triangles.push([first, first + 1, first + 2]);
            edges.push(vec![[x, y, z], [x + 0.6, y, z + 0.6]]);
        }
    }
    edges.extend([
        vec![[-1.0, -11.0, 0.0], [1.0, 0.0, 0.0]],
        vec![[0.0, -9.95, -1.0], [0.0, 100_001.0, 1.0]],
        vec![[0.0, 10.0, 0.0], [0.0, -9.0, 0.0]],
    ]);
    let scene = scene(&vertices, &triangles, &edges);
    for projection in [Projection::Perspective, Projection::Orthographic] {
        for scale in [1.0, 1.25, 2.0] {
            for roll in [0.0, 0.71] {
                let base = view(projection, scale);
                let view = ViewSnapshot::new(
                    identity(),
                    11,
                    Camera {
                        roll_radians: roll,
                        ..base.camera()
                    },
                    base.viewport(),
                )
                .unwrap();
                for i in 0..600 {
                    let cursor = DVec2::new(
                        ((i * 137) % 800) as f64 + 0.3,
                        ((i * 179) % 600) as f64 + 0.7,
                    );
                    for policy in [
                        PickPolicy::FacesAndEdges,
                        PickPolicy::EdgesOnly,
                        PickPolicy::FacesOnly,
                    ] {
                        let indexed =
                            pick_with_policy(&scene, &view, view.identity(), cursor, policy)
                                .unwrap();
                        let brute = pick_brute_force_with_policy(
                            &scene,
                            &view,
                            view.identity(),
                            cursor,
                            policy,
                        )
                        .unwrap();
                        assert_eq!(
                            indexed.map(signature),
                            brute.map(signature),
                            "{projection:?} {scale} {roll} {cursor:?} {policy:?}"
                        );
                    }
                }
            }
        }
    }
}

fn signature(hit: PickHit<'_>) -> (BodyId, PickKind, &str, DVec3, Option<DVec3>, u64) {
    (
        hit.body_id,
        hit.kind,
        hit.topology_id,
        hit.world_position,
        hit.normal,
        hit.mesh_revision,
    )
}

#[test]
fn bvh_storage_is_admitted_before_publication_at_exact_budget() {
    let make = || {
        body(
            &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            &[[0, 1, 2]; 129],
            &[],
        )
    };
    let accepted = SceneSnapshot::new(identity(), vec![make()], SceneLimits::default()).unwrap();
    let cap = accepted.resident_bytes();
    assert!(cap > accepted.bodies()[0].bytes().len() + 129 * 48);
    assert!(SceneSnapshot::new(
        identity(),
        vec![make()],
        SceneLimits {
            max_resident_bytes: cap,
            ..SceneLimits::default()
        }
    )
    .is_ok());
    assert!(matches!(
        SceneSnapshot::new(
            identity(),
            vec![make()],
            SceneLimits {
                max_resident_bytes: cap - 1,
                ..SceneLimits::default()
            }
        ),
        Err(SceneError::BudgetExceeded(_))
    ));
}

const MOUSE: f64 = EDGE_PICK_LOGICAL_PIXELS;
const FINGER: f64 = 22.0;
const QUERIES: [(PickPolicy, f64); 5] = [
    (PickPolicy::FacesAndEdges, MOUSE),
    (PickPolicy::FacesAndEdges, FINGER),
    (PickPolicy::EdgesOnly, MOUSE),
    (PickPolicy::EdgesOnly, FINGER),
    (PickPolicy::FacesOnly, MOUSE),
];

fn nema17_bodies() -> Vec<SceneBody> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/render/nema17");
    let mut paths: Vec<_> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|name| name == "mesh1"))
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 67);
    paths
        .iter()
        .map(|path| {
            let bytes = std::fs::read(path).unwrap();
            SceneBody::new(BodyId::new(), 1, bytes.into(), MeshLimits::default()).unwrap()
        })
        .collect()
}

/// Looks at the whole scene from `offset`, filling most of the viewport.
fn fitted_view(scene: &SceneSnapshot, projection: Projection, offset: DVec3) -> ViewSnapshot {
    let bounds = scene.bounds().unwrap();
    let camera = Camera {
        target: (bounds.min + bounds.max) * 0.5,
        offset: offset.normalize() * (bounds.max - bounds.min).length(),
        projection,
        ..Camera::default()
    };
    let viewport = Viewport {
        width: 1400.0,
        height: 900.0,
        scale_factor: 2.0,
    };
    ViewSnapshot::new(scene.identity(), 1, camera, viewport).unwrap()
}

/// Cursors on a vertex, an edge point and inside a face of sampled bodies, moved by a
/// fraction of a pixel as a pointer would be: exactly on a vertex, faces meet at depths
/// equal but for rounding, and which of them is nearest is not defined by the geometry.
fn topology_cursors(scene: &SceneSnapshot, view: &ViewSnapshot) -> Vec<DVec2> {
    let mut points = Vec::new();
    for body in scene.bodies() {
        let mesh = body.mesh().unwrap();
        let triangle = mesh.triangle(body.triangle_count() / 2).unwrap();
        let corners = triangle.map(|vertex| mesh.position(vertex as usize).unwrap());
        points.push(corners[0]);
        points.push([0, 1, 2].map(|axis| corners.iter().map(|p| p[axis]).sum::<f32>() / 3.0));
        points.extend(mesh.edge_point(mesh.header().edge_point_count as usize / 2));
    }
    points
        .into_iter()
        .filter_map(|point| view.project(DVec3::from_array(point.map(f64::from))))
        .map(|projected| projected.logical + DVec2::new(0.21, -0.17))
        .collect()
}

#[test]
fn nema17_picks_match_brute_force_on_faces_edges_vertices_and_with_a_finger() {
    // An eighth of the motor keeps the exhaustive side affordable in a debug build.
    let bodies = nema17_bodies().into_iter().step_by(8).collect();
    let scene = SceneSnapshot::new(identity(), bodies, SceneLimits::default()).unwrap();
    let mut hits = [0; 2];
    for (projection, offset) in [
        (Projection::Perspective, DVec3::new(1.0, -1.0, 0.7)),
        (Projection::Orthographic, DVec3::new(-0.4, 1.0, 0.2)),
    ] {
        let view = fitted_view(&scene, projection, offset);
        for cursor in topology_cursors(&scene, &view) {
            for (policy, tolerance) in QUERIES {
                let id = view.identity();
                let indexed =
                    pick_with_tolerance(&scene, &view, id, cursor, policy, tolerance).unwrap();
                let brute =
                    pick_brute_force_with_tolerance(&scene, &view, id, cursor, policy, tolerance)
                        .unwrap();
                // Debug prints every field, and each float exactly.
                assert_eq!(format!("{indexed:?}"), format!("{brute:?}"), "{cursor:?}");
                if let Some(hit) = indexed {
                    hits[usize::from(hit.kind == PickKind::Edge)] += 1;
                }
            }
        }
    }
    assert!(hits.iter().all(|count| *count > 20), "{hits:?}");
}

#[test]
fn unindexed_scene_keeps_every_admission_and_picks_the_same_hits() {
    let bodies = || nema17_bodies().into_iter().take(6).collect::<Vec<_>>();
    let indexed = SceneSnapshot::new(identity(), bodies(), SceneLimits::default()).unwrap();
    // Same body identities as `indexed`, over geometry that was never indexed.
    let twins = || {
        let bodies = indexed.bodies().iter();
        bodies
            .map(|body| {
                let bytes = body.bytes().into();
                SceneBody::new(body.body_id(), 1, bytes, MeshLimits::default()).unwrap()
            })
            .collect::<Vec<_>>()
    };
    let unindexed =
        SceneSnapshot::new_unindexed(identity(), twins(), SceneLimits::default()).unwrap();
    assert!(indexed.bodies().iter().all(SceneBody::has_pick_index));
    assert!(!unindexed.bodies().iter().any(SceneBody::has_pick_index));
    assert_eq!(unindexed.resident_bytes(), indexed.resident_bytes());
    assert_eq!(unindexed.bounds(), indexed.bounds());
    let exact = SceneLimits {
        max_resident_bytes: indexed.resident_bytes(),
        ..SceneLimits::default()
    };
    assert!(SceneSnapshot::new_unindexed(identity(), twins(), exact).is_ok());
    let short = SceneLimits {
        max_resident_bytes: exact.max_resident_bytes - 1,
        ..exact
    };
    let refusals = [SceneSnapshot::new, SceneSnapshot::new_unindexed]
        .map(|new| new(identity(), twins(), short).unwrap_err().to_string());
    assert_eq!(refusals[0], refusals[1]);

    let view = fitted_view(
        &indexed,
        Projection::Perspective,
        DVec3::new(1.0, -1.0, 0.7),
    );
    for cursor in topology_cursors(&indexed, &view) {
        for (policy, tolerance) in QUERIES {
            let [a, b] = [&indexed, &unindexed].map(|scene| {
                let id = view.identity();
                pick_with_tolerance(scene, &view, id, cursor, policy, tolerance).unwrap()
            });
            assert_eq!(format!("{a:?}"), format!("{b:?}"), "{cursor:?} {policy:?}");
        }
    }
}
