//! OneCAD-owned deterministic median BVHs. No renderer or engine dependencies.
use crate::{Bounds, DVec2, MeshView, Ray, ViewSnapshot};
use glam::Vec3;
use std::mem::size_of;

const LEAF: usize = 8;

/// Retained per primitive: a leaf visit needs its identity, never its own bounds.
#[derive(Debug)]
pub(crate) struct Primitive {
    pub topology: u32,
    pub element: u32,
}

/// Build scratch. MESH1 coordinates are f32, so these bounds are exact.
struct BoundedPrimitive {
    min: Vec3,
    max: Vec3,
    topology: u32,
    element: u32,
}

/// Preorder storage: an inner node's left child is the next node.
#[derive(Debug)]
struct Node {
    min: Vec3,
    max: Vec3,
    /// First primitive of a leaf, right child of an inner node.
    first: u32,
    /// Primitives in a leaf; zero marks an inner node.
    count: u32,
}

impl Node {
    fn bounds(&self) -> Bounds {
        Bounds {
            min: self.min.as_dvec3(),
            max: self.max.as_dvec3(),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct PickIndex {
    primitives: Vec<Primitive>,
    nodes: Vec<Node>,
}

impl PickIndex {
    /// Admits the build scratch too: it is live beside the retained arrays.
    pub fn allocation_bytes(count: usize) -> Option<usize> {
        count
            .checked_mul(size_of::<Primitive>() + size_of::<BoundedPrimitive>())?
            .checked_add(node_count(count).checked_mul(size_of::<Node>())?)
    }

    pub fn build(mesh: &MeshView<'_>, edges: bool, count: usize) -> Self {
        Self::over(&mut bounded_primitives(mesh, edges, count), count)
    }

    fn over(bounded: &mut [BoundedPrimitive], count: usize) -> Self {
        let mut nodes = Vec::with_capacity(node_count(count));
        if !bounded.is_empty() {
            split(&mut nodes, bounded, 0);
        }
        let primitives = bounded
            .iter()
            .map(|p| Primitive {
                topology: p.topology,
                element: p.element,
            })
            .collect();
        Self { primitives, nodes }
    }

    pub fn visit(&self, accepts: impl Fn(Bounds) -> bool, mut visit: impl FnMut(&Primitive)) {
        if !self.nodes.is_empty() {
            self.visit_node(0, &accepts, &mut visit);
        }
    }

    fn visit_node(
        &self,
        index: usize,
        accepts: &impl Fn(Bounds) -> bool,
        visit: &mut impl FnMut(&Primitive),
    ) {
        let node = &self.nodes[index];
        if !accepts(node.bounds()) {
            return;
        }
        let (first, count) = (node.first as usize, node.count as usize);
        if count == 0 {
            self.visit_node(index + 1, accepts, visit);
            self.visit_node(first, accepts, visit);
        } else {
            for primitive in &self.primitives[first..first + count] {
                visit(primitive);
            }
        }
    }
}

fn bounded_primitives(mesh: &MeshView<'_>, edges: bool, count: usize) -> Vec<BoundedPrimitive> {
    let mut primitives = Vec::with_capacity(count);
    let topologies = if edges {
        mesh.header().edge_count
    } else {
        mesh.header().face_count
    };
    for topology in 0..topologies {
        let span = if edges {
            mesh.edge_range(topology as usize)
        } else {
            mesh.face_range(topology as usize)
        };
        let Some(span) = span else { continue };
        let end = span.first + span.count.saturating_sub(u32::from(edges));
        for element in span.first..end {
            if let Some(primitive) = primitive(mesh, topology, element, edges) {
                primitives.push(primitive);
            }
        }
    }
    primitives
}

/// Appends the subtree over `items`, whose first primitive is stored at `start`.
/// MESH1 counts are u32, so every primitive and node link fits u32.
fn split(nodes: &mut Vec<Node>, items: &mut [BoundedPrimitive], start: usize) {
    let (mut min, mut max) = (items[0].min, items[0].max);
    for p in &items[1..] {
        min = min.min(p.min);
        max = max.max(p.max);
    }
    let index = nodes.len();
    nodes.push(Node {
        min,
        max,
        first: start as u32,
        count: items.len() as u32,
    });
    if items.len() <= LEAF {
        return;
    }
    let middle = items.len() / 2;
    order_halves(items, middle, longest_axis(min, max));
    let (left, right) = items.split_at_mut(middle);
    split(nodes, left, start);
    nodes[index].first = nodes.len() as u32;
    nodes[index].count = 0;
    split(nodes, right, start + middle);
}

fn longest_axis(min: Vec3, max: Vec3) -> usize {
    let extent = max.as_dvec3() - min.as_dvec3();
    if extent.x >= extent.y && extent.x >= extent.z {
        0
    } else if extent.y >= extent.z {
        1
    } else {
        2
    }
}

/// The order is total, so selecting the median yields the halves a full sort would.
/// Only ranges that may become leaves are sorted: their order is the visiting order.
fn order_halves(items: &mut [BoundedPrimitive], middle: usize, axis: usize) {
    let centre = |p: &BoundedPrimitive| f64::from(p.min[axis]) + f64::from(p.max[axis]);
    let order = |a: &BoundedPrimitive, b: &BoundedPrimitive| {
        centre(a)
            .total_cmp(&centre(b))
            .then_with(|| a.topology.cmp(&b.topology))
            .then_with(|| a.element.cmp(&b.element))
    };
    if middle <= LEAF {
        items.sort_unstable_by(order);
    } else {
        items.select_nth_unstable_by(middle, order);
    }
}

fn primitive(
    mesh: &MeshView<'_>,
    topology: u32,
    element: u32,
    edges: bool,
) -> Option<BoundedPrimitive> {
    let points = if edges {
        [
            mesh.edge_point(element as usize),
            mesh.edge_point(element as usize + 1),
            mesh.edge_point(element as usize),
        ]
    } else {
        mesh.triangle(element as usize)?
            .map(|i| mesh.position(i as usize))
    };
    let [a, b, c] = [points[0]?, points[1]?, points[2]?].map(Vec3::from_array);
    Some(BoundedPrimitive {
        min: a.min(b).min(c),
        max: a.max(b).max(c),
        topology,
        element,
    })
}

fn node_count(count: usize) -> usize {
    if count == 0 {
        0
    } else if count <= LEAF {
        1
    } else {
        1 + node_count(count / 2) + node_count(count - count / 2)
    }
}

pub(crate) fn ray_bounds(ray: Ray, bounds: Bounds) -> bool {
    let (mut near, mut far) = (0.0f64, f64::INFINITY);
    for axis in 0..3 {
        if ray.direction[axis] == 0.0 {
            if ray.origin[axis] < bounds.min[axis] || ray.origin[axis] > bounds.max[axis] {
                return false;
            }
        } else {
            let a = (bounds.min[axis] - ray.origin[axis]) / ray.direction[axis];
            let b = (bounds.max[axis] - ray.origin[axis]) / ray.direction[axis];
            near = near.max(a.min(b));
            far = far.min(a.max(b));
            if near > far {
                return false;
            }
        }
    }
    true
}

pub(crate) fn screen_bounds(
    view: &ViewSnapshot,
    cursor: DVec2,
    tolerance: f64,
    bounds: Bounds,
) -> bool {
    let (mut near, mut far) = (f64::INFINITY, f64::NEG_INFINITY);
    for corner in bounds.corners() {
        let depth = view.depth(corner);
        near = near.min(depth);
        far = far.max(depth);
    }
    if far < view.camera().near || near > view.camera().far {
        return false;
    }
    // A box crossing the near plane may project without a finite enclosing rectangle.
    if near <= view.camera().near {
        return true;
    }
    let (mut min, mut max) = (DVec2::splat(f64::INFINITY), DVec2::splat(f64::NEG_INFINITY));
    for corner in bounds.corners() {
        let Some(projected) = view.project_unclipped(corner) else {
            return true;
        };
        min = min.min(projected.logical);
        max = max.max(projected.logical);
    }
    let aperture = DVec2::splat(tolerance);
    cursor.cmpge(min - aperture).all() && cursor.cmple(max + aperture).all()
}

#[cfg(test)]
#[path = "index_tests.rs"]
mod tests;
