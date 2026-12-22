use crate::{
    BodyId, CaptureIdentity, DVec2, DVec3, MeshView, Projection, Ray, SceneBody, SceneError,
    SceneSnapshot, ViewSnapshot,
};

pub const EDGE_PICK_LOGICAL_PIXELS: f64 = 8.0;
pub const EDGE_DEPTH_SLACK_LOGICAL_PIXELS: f64 = 2.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickKind {
    Face,
    Edge,
}

/// Geometry eligible for picking and occlusion in the captured view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PickPolicy {
    #[default]
    FacesAndEdges,
    /// Faces neither receive hits nor hide edges.
    EdgesOnly,
    /// The face exactly under the pointer; edges neither attract nor receive hits.
    FacesOnly,
}

/// Snapshot-scoped topology identity and anchor; never a persistent triangle ID.
#[derive(Clone, Copy, Debug)]
pub struct PickHit<'a> {
    pub body_id: BodyId,
    /// Definition-local body identity and occurrence path; the display key is `body_id`.
    pub source_body_id: BodyId,
    pub occurrence_path: Option<&'a crate::instances::OccurrencePath>,
    pub mesh_revision: u64,
    pub capture: CaptureIdentity,
    pub kind: PickKind,
    /// MESH1 ID bytes verbatim: TopoKey or promoted ElementId, per mesh flags.
    pub topology_id: &'a str,
    pub ids_have_element_ids: bool,
    pub world_position: DVec3,
    pub normal: Option<DVec3>,
    pub ray_distance: f64,
    pub depth: f64,
}

/// Synchronous indexed authority. Visibility uses positive camera
/// depth; the two-pixel slack is converted at the nearest face's actual depth.
/// The capture must be the exact capture used by rendering/overlays.
pub fn pick<'a>(
    scene: &'a SceneSnapshot,
    view: &ViewSnapshot,
    capture: CaptureIdentity,
    logical: DVec2,
) -> Result<Option<PickHit<'a>>, SceneError> {
    pick_with_policy(scene, view, capture, logical, PickPolicy::default())
}

pub fn pick_with_policy<'a>(
    scene: &'a SceneSnapshot,
    view: &ViewSnapshot,
    capture: CaptureIdentity,
    logical: DVec2,
    policy: PickPolicy,
) -> Result<Option<PickHit<'a>>, SceneError> {
    pick_with_tolerance(
        scene,
        view,
        capture,
        logical,
        policy,
        EDGE_PICK_LOGICAL_PIXELS,
    )
}

/// As [`pick_with_policy`], with the edge tolerance (logical pixels) chosen by
/// the input kind: a finger needs a wider aperture than a mouse or Pencil.
/// Non-finite or non-positive tolerances fall back to the default.
pub fn pick_with_tolerance<'a>(
    scene: &'a SceneSnapshot,
    view: &ViewSnapshot,
    capture: CaptureIdentity,
    logical: DVec2,
    policy: PickPolicy,
    edge_tolerance: f64,
) -> Result<Option<PickHit<'a>>, SceneError> {
    let query = Query {
        logical,
        policy,
        tolerance: tolerance(edge_tolerance),
        indexed: true,
        skip: None,
    };
    pick_impl(scene, view, capture, query)
}

/// As [`pick_with_tolerance`], ignoring every body `skip` accepts: such a body is
/// transparent to the pick, so a hit falls through to whatever is behind it.
pub fn pick_skipping<'a>(
    scene: &'a SceneSnapshot,
    view: &ViewSnapshot,
    capture: CaptureIdentity,
    logical: DVec2,
    (policy, edge_tolerance): (PickPolicy, f64),
    skip: &dyn Fn(BodyId) -> bool,
) -> Result<Option<PickHit<'a>>, SceneError> {
    let query = Query {
        logical,
        policy,
        tolerance: tolerance(edge_tolerance),
        indexed: true,
        skip: Some(skip),
    };
    pick_impl(scene, view, capture, query)
}

fn tolerance(edge_tolerance: f64) -> f64 {
    if edge_tolerance.is_finite() && edge_tolerance > 0.0 {
        edge_tolerance
    } else {
        EDGE_PICK_LOGICAL_PIXELS
    }
}

#[derive(Clone, Copy)]
struct Query<'q> {
    logical: DVec2,
    policy: PickPolicy,
    tolerance: f64,
    indexed: bool,
    /// Bodies that neither receive hits nor hide what is behind them.
    skip: Option<&'q dyn Fn(BodyId) -> bool>,
}

/// Independent traversal oracle for acceleration qualification.
pub fn pick_brute_force<'a>(
    scene: &'a SceneSnapshot,
    view: &ViewSnapshot,
    capture: CaptureIdentity,
    logical: DVec2,
) -> Result<Option<PickHit<'a>>, SceneError> {
    pick_brute_force_with_policy(scene, view, capture, logical, PickPolicy::default())
}

pub fn pick_brute_force_with_policy<'a>(
    scene: &'a SceneSnapshot,
    view: &ViewSnapshot,
    capture: CaptureIdentity,
    logical: DVec2,
    policy: PickPolicy,
) -> Result<Option<PickHit<'a>>, SceneError> {
    let query = Query {
        logical,
        policy,
        tolerance: EDGE_PICK_LOGICAL_PIXELS,
        indexed: false,
        skip: None,
    };
    pick_impl(scene, view, capture, query)
}

/// Independent traversal oracle with an explicit edge tolerance.
pub fn pick_brute_force_with_tolerance<'a>(
    scene: &'a SceneSnapshot,
    view: &ViewSnapshot,
    capture: CaptureIdentity,
    logical: DVec2,
    policy: PickPolicy,
    edge_tolerance: f64,
) -> Result<Option<PickHit<'a>>, SceneError> {
    let query = Query {
        logical,
        policy,
        tolerance: tolerance(edge_tolerance),
        indexed: false,
        skip: None,
    };
    pick_impl(scene, view, capture, query)
}

fn pick_impl<'a>(
    scene: &'a SceneSnapshot,
    view: &ViewSnapshot,
    capture: CaptureIdentity,
    query: Query<'_>,
) -> Result<Option<PickHit<'a>>, SceneError> {
    if scene.identity() != view.identity().scene || capture != view.identity() {
        return Err(SceneError::CaptureMismatch);
    }
    let ray = view.ray(query.logical)?;
    let mut face: Option<PickHit<'a>> = None;
    if query.policy != PickPolicy::EdgesOnly {
        for body in scene.bodies() {
            if !body.visible() || query.skip.is_some_and(|skip| skip(body.body_id())) {
                continue;
            }
            let mesh = body.mesh()?;
            pick_body_faces(body, &mesh, view, ray, query.indexed, &mut face);
        }
    }
    if query.policy == PickPolicy::FacesOnly {
        return Ok(face);
    }
    let mut edge: Option<PickHit<'a>> = None;
    for body in scene.bodies() {
        if !body.visible() || query.skip.is_some_and(|skip| skip(body.body_id())) {
            continue;
        }
        let mesh = body.mesh()?;
        pick_body_edges(body, &mesh, view, ray, query, face.as_ref(), &mut edge);
    }
    Ok(edge.or(face))
}

fn pick_body_faces<'a>(
    body: &'a SceneBody,
    mesh: &MeshView<'a>,
    view: &ViewSnapshot,
    ray: Ray,
    indexed: bool,
    face: &mut Option<PickHit<'a>>,
) {
    let (origin, direction) =
        crate::instances::ray_to_local(ray.origin, ray.direction, &body.model());
    let ray = Ray { origin, direction };
    if let Some(index) = body.face_index().filter(|_| indexed) {
        index.visit(
            |bounds| crate::index::ray_bounds(ray, bounds),
            |p| {
                pick_faces(
                    body,
                    mesh,
                    view,
                    ray,
                    face,
                    std::iter::once((p.topology, p.element)),
                );
            },
        );
    } else {
        let candidates = (0..mesh.header().face_count).flat_map(|face| {
            mesh.face_range(face as usize)
                .into_iter()
                .flat_map(move |span| {
                    (span.first..span.first + span.count).map(move |triangle| (face, triangle))
                })
        });
        pick_faces(body, mesh, view, ray, face, candidates);
    }
}

fn pick_body_edges<'a>(
    body: &'a SceneBody,
    mesh: &MeshView<'a>,
    view: &ViewSnapshot,
    ray: Ray,
    query: Query<'_>,
    face: Option<&PickHit<'a>>,
    edge: &mut Option<PickHit<'a>>,
) {
    if let Some(index) = body.edge_index().filter(|_| query.indexed) {
        index.visit(
            |bounds| {
                let (min, max) =
                    crate::instances::transformed_aabb(bounds.min, bounds.max, &body.model());
                crate::index::screen_bounds(
                    view,
                    query.logical,
                    query.tolerance,
                    crate::Bounds { min, max },
                )
            },
            |p| {
                pick_edges(
                    body,
                    mesh,
                    view,
                    ray,
                    query,
                    face,
                    edge,
                    std::iter::once((p.topology, p.element)),
                );
            },
        );
    } else {
        let candidates = (0..mesh.header().edge_count).flat_map(|edge| {
            mesh.edge_range(edge as usize)
                .into_iter()
                .flat_map(move |span| {
                    (span.first..span.first + span.count.saturating_sub(1))
                        .map(move |point| (edge, point))
                })
        });
        pick_edges(body, mesh, view, ray, query, face, edge, candidates);
    }
}

fn pick_faces<'a>(
    body: &'a SceneBody,
    mesh: &MeshView<'a>,
    view: &ViewSnapshot,
    ray: Ray,
    best: &mut Option<PickHit<'a>>,
    candidates: impl Iterator<Item = (u32, u32)>,
) {
    for (face, triangle) in candidates {
        let Some(indices) = mesh.triangle(triangle as usize) else {
            continue;
        };
        let vertices = indices.map(|i| {
            mesh.position(i as usize)
                .map(|p| DVec3::from_array(p.map(f64::from)))
        });
        let [Some(a), Some(b), Some(c)] = vertices else {
            continue;
        };
        let Some((distance, normal)) = triangle_hit(ray, a, b, c) else {
            continue;
        };
        let local = ray.origin + ray.direction * distance;
        let world = body.model().transform_point3(local);
        let normal = body.model().transform_vector3(normal);
        let depth = view.depth(world);
        if depth < view.camera().near || depth > view.camera().far {
            continue;
        }
        let Some(id) = mesh.face_id(face as usize) else {
            continue;
        };
        let hit = make_hit(
            body,
            mesh,
            view,
            PickKind::Face,
            id,
            world,
            Some(normal),
            distance,
        );
        if is_nearer(&hit, best.as_ref()) {
            *best = Some(hit);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn pick_edges<'a>(
    body: &'a SceneBody,
    mesh: &MeshView<'a>,
    view: &ViewSnapshot,
    ray: Ray,
    query: Query<'_>,
    face: Option<&PickHit<'a>>,
    best: &mut Option<PickHit<'a>>,
    candidates: impl Iterator<Item = (u32, u32)>,
) {
    for (edge, point) in candidates {
        let (Some(a), Some(b)) = (
            mesh.edge_point(point as usize),
            mesh.edge_point(point as usize + 1),
        ) else {
            continue;
        };
        let Some(world) = closest_edge(
            view,
            query.logical,
            query.tolerance,
            body.model()
                .transform_point3(DVec3::from_array(a.map(f64::from))),
            body.model()
                .transform_point3(DVec3::from_array(b.map(f64::from))),
        ) else {
            continue;
        };
        let depth = view.depth(world);
        if let Some(front) = face {
            let slack = EDGE_DEPTH_SLACK_LOGICAL_PIXELS * view.world_per_pixel(front.depth);
            if depth > front.depth + slack {
                continue;
            }
        }
        let Some(id) = mesh.edge_id(edge as usize) else {
            continue;
        };
        let distance = (world - ray.origin).dot(ray.direction);
        let hit = make_hit(body, mesh, view, PickKind::Edge, id, world, None, distance);
        if is_nearer(&hit, best.as_ref()) {
            *best = Some(hit);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn make_hit<'a>(
    body: &'a SceneBody,
    mesh: &MeshView<'a>,
    view: &ViewSnapshot,
    kind: PickKind,
    topology_id: &'a str,
    world_position: DVec3,
    normal: Option<DVec3>,
    ray_distance: f64,
) -> PickHit<'a> {
    PickHit {
        body_id: body.body_id(),
        source_body_id: body.source_body_id(),
        occurrence_path: body.occurrence_path(),
        mesh_revision: body.mesh_revision(),
        capture: view.identity(),
        kind,
        topology_id,
        ids_have_element_ids: mesh.header().ids_have_element_ids(),
        world_position,
        normal,
        ray_distance,
        depth: view.depth(world_position),
    }
}

fn is_nearer(hit: &PickHit<'_>, best: Option<&PickHit<'_>>) -> bool {
    let Some(best) = best else {
        return true;
    };
    hit.depth
        .total_cmp(&best.depth)
        .then_with(|| hit.body_id.cmp(&best.body_id))
        .then_with(|| hit.topology_id.cmp(best.topology_id))
        .then_with(|| hit.world_position.x.total_cmp(&best.world_position.x))
        .then_with(|| hit.world_position.y.total_cmp(&best.world_position.y))
        .then_with(|| hit.world_position.z.total_cmp(&best.world_position.z))
        .then_with(|| normal_order(hit.normal, best.normal))
        .is_lt()
}

fn normal_order(a: Option<DVec3>, b: Option<DVec3>) -> std::cmp::Ordering {
    let (a, b) = (a.unwrap_or(DVec3::ZERO), b.unwrap_or(DVec3::ZERO));
    a.x.total_cmp(&b.x)
        .then_with(|| a.y.total_cmp(&b.y))
        .then_with(|| a.z.total_cmp(&b.z))
}

fn triangle_hit(ray: Ray, a: DVec3, b: DVec3, c: DVec3) -> Option<(f64, DVec3)> {
    let (ab, ac) = (b - a, c - a);
    let normal = ab.cross(ac);
    let p = ray.direction.cross(ac);
    let determinant = ab.dot(p);
    if determinant.abs() <= 1e-14 * ab.length() * ac.length() {
        return None;
    }
    let inverse = 1.0 / determinant;
    let t = ray.origin - a;
    let u = t.dot(p) * inverse;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = t.cross(ab);
    let v = ray.direction.dot(q) * inverse;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let distance = ac.dot(q) * inverse;
    (distance.is_finite() && distance >= 0.0).then(|| (distance, normal.normalize()))
}

fn closest_edge(
    view: &ViewSnapshot,
    cursor: DVec2,
    tolerance: f64,
    a: DVec3,
    b: DVec3,
) -> Option<DVec3> {
    let (a, b) = clip_depth(view, a, b)?;
    let (pa, pb) = (view.project_unclipped(a)?, view.project_unclipped(b)?);
    let delta = pb.logical - pa.logical;
    if !delta.is_finite() {
        return None;
    }
    let scale = delta.abs().max_element();
    let alpha = if scale > 0.0 {
        let scaled = delta / scale;
        (((cursor - pa.logical) / scale).dot(scaled) / scaled.length_squared()).clamp(0.0, 1.0)
    } else if pa.depth <= pb.depth {
        0.0
    } else {
        1.0
    };
    let screen_distance = (cursor - pa.logical.lerp(pb.logical, alpha)).length_squared();
    if !screen_distance.is_finite() || screen_distance > tolerance.powi(2) {
        return None;
    }
    // A linear screen parameter is not a linear world parameter in perspective.
    let parameter = match view.camera().projection {
        Projection::Perspective => {
            (alpha / pb.depth) / ((1.0 - alpha) / pa.depth + alpha / pb.depth)
        }
        Projection::Orthographic => alpha,
    };
    let world = a.lerp(b, parameter);
    world.is_finite().then_some(world)
}

fn clip_depth(view: &ViewSnapshot, a: DVec3, b: DVec3) -> Option<(DVec3, DVec3)> {
    let (da, db) = (view.depth(a), view.depth(b));
    let (near, far) = (view.camera().near, view.camera().far);
    if (da < near && db < near) || (da > far && db > far) {
        return None;
    }
    if da == db {
        return Some((a, b));
    }
    let t_near = (near - da) / (db - da);
    let t_far = (far - da) / (db - da);
    let lo = t_near.min(t_far).max(0.0);
    let hi = t_near.max(t_far).min(1.0);
    if lo > hi {
        return None;
    }
    Some((a.lerp(b, lo), a.lerp(b, hi)))
}
