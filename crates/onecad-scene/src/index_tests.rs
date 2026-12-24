//! The compact index must be the tree, leaf order included, that a full sort per level built.
use super::*;
use crate::{BodyId, DVec3, MeshLimits, SceneBody};
use std::path::{Path, PathBuf};

fn fixture_bodies() -> Vec<SceneBody> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/render");
    let entries = |path: &Path| -> Vec<PathBuf> {
        let mut paths: Vec<_> = std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        paths
    };
    let bodies: Vec<_> = entries(&root)
        .iter()
        .filter(|path| path.is_dir())
        .flat_map(|path| entries(path))
        .filter(|path| path.extension().is_some_and(|name| name == "mesh1"))
        .map(|path| {
            let bytes = std::fs::read(path).unwrap();
            SceneBody::new(BodyId::new(), 1, bytes.into(), MeshLimits::default()).unwrap()
        })
        .collect();
    assert_eq!(
        bodies.len(),
        67 + 10 + 1,
        "every committed renderer fixture"
    );
    bodies
}

type SortedNode = (Bounds, usize, usize, Option<(usize, usize)>);

/// The previous builder: f64 bounds, and the whole range sorted at every level.
struct SortedIndex {
    primitives: Vec<(Bounds, u32, u32)>,
    nodes: Vec<SortedNode>,
}

impl SortedIndex {
    fn build(primitives: &[BoundedPrimitive]) -> Self {
        let mut index = Self {
            primitives: primitives
                .iter()
                .map(|p| {
                    let (min, max) = (p.min.as_dvec3(), p.max.as_dvec3());
                    (Bounds { min, max }, p.topology, p.element)
                })
                .collect(),
            nodes: Vec::new(),
        };
        if !index.primitives.is_empty() {
            index.split(0, index.primitives.len());
        }
        index
    }

    fn split(&mut self, start: usize, end: usize) -> usize {
        let mut bounds = self.primitives[start].0;
        for (other, _, _) in &self.primitives[start + 1..end] {
            bounds.min = bounds.min.min(other.min);
            bounds.max = bounds.max.max(other.max);
        }
        let index = self.nodes.len();
        self.nodes.push((bounds, start, end, None));
        if end - start > LEAF {
            let DVec3 { x, y, z } = bounds.max - bounds.min;
            let axis = if x >= y && x >= z {
                0
            } else if y >= z {
                1
            } else {
                2
            };
            self.primitives[start..end].sort_unstable_by(|a, b| {
                (a.0.min[axis] + a.0.max[axis])
                    .total_cmp(&(b.0.min[axis] + b.0.max[axis]))
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            let middle = start + (end - start) / 2;
            let left = self.split(start, middle);
            let right = self.split(middle, end);
            self.nodes[index].3 = Some((left, right));
        }
        index
    }
}

fn assert_same_tree(index: &PickIndex, sorted: &SortedIndex) {
    let order = |p: &Primitive| (p.topology, p.element);
    assert!(index
        .primitives
        .iter()
        .map(order)
        .eq(sorted.primitives.iter().map(|p| (p.1, p.2))));
    assert_eq!(index.nodes.len(), sorted.nodes.len());
    for (at, (node, (bounds, start, end, children))) in
        index.nodes.iter().zip(&sorted.nodes).enumerate()
    {
        assert_eq!(node.bounds(), *bounds);
        let (first, count) = (node.first as usize, node.count as usize);
        match children {
            Some(children) => assert_eq!((count, (at + 1, first)), (0, *children)),
            None => assert_eq!((first, first + count), (*start, *end)),
        }
    }
}

#[test]
fn every_fixture_index_is_the_fully_sorted_tree() {
    for body in fixture_bodies() {
        let mesh = body.mesh().unwrap();
        for (edges, count) in [
            (false, body.triangle_count()),
            (true, body.edge_segment_count()),
        ] {
            let sorted = SortedIndex::build(&bounded_primitives(&mesh, edges, count));
            assert_same_tree(&PickIndex::build(&mesh, edges, count), &sorted);
        }
    }
}

/// Grid positions make most centres equal, so identity decides which half a primitive is in.
#[test]
fn equal_centres_at_every_size_build_the_fully_sorted_tree() {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    let mut coordinate = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        [-1.0, -0.0, 0.0, 1.0, 2.0][(state % 5) as usize]
    };
    for count in (0..70).chain([255, 256, 257, 4000]) {
        let mut point = || Vec3::new(coordinate(), coordinate(), coordinate());
        let mut primitives: Vec<_> = (0..count as u32)
            .map(|element| {
                let (a, b) = (point(), point());
                BoundedPrimitive {
                    min: a.min(b),
                    max: a.max(b),
                    topology: element % 3,
                    element,
                }
            })
            .collect();
        let sorted = SortedIndex::build(&primitives);
        assert_same_tree(&PickIndex::over(&mut primitives, count), &sorted);
    }
}

#[test]
fn retained_index_holds_identities_and_compact_nodes_within_its_admission() {
    assert_eq!((size_of::<Primitive>(), size_of::<Node>()), (8, 32));
    for body in fixture_bodies() {
        let mesh = body.mesh().unwrap();
        for (edges, count) in [
            (false, body.triangle_count()),
            (true, body.edge_segment_count()),
        ] {
            let index = PickIndex::build(&mesh, edges, count);
            let retained = index.primitives.capacity() * 8 + index.nodes.capacity() * 32;
            assert_eq!(retained, count * 8 + node_count(count) * 32);
            let peak = retained + count * size_of::<BoundedPrimitive>();
            assert_eq!(PickIndex::allocation_bytes(count), Some(peak));
        }
    }
}
