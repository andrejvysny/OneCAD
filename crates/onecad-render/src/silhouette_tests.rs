//! One pass must find what the previous three did: the same edges, in the same order.
use super::*;
use std::path::{Path, PathBuf};

/// Every committed renderer mesh.
fn fixture_meshes() -> Vec<Vec<u8>> {
    let entries = |path: &Path| -> Vec<PathBuf> {
        let mut paths: Vec<_> = std::fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        paths.sort();
        paths
    };
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/render");
    let meshes: Vec<_> = entries(&root)
        .iter()
        .filter(|path| path.is_dir())
        .flat_map(|path| entries(path))
        .filter(|path| path.extension().is_some_and(|name| name == "mesh1"))
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    assert_eq!(meshes.len(), 67 + 10 + 1);
    meshes
}

/// The previous extraction: both ends of every edge keyed again, each edge packed as found.
fn packed_while_visiting(mesh: &MeshView<'_>) -> Vec<SilEdge> {
    let mut packed = Vec::new();
    for face in 0..mesh.header().face_count {
        let span = mesh.face_range(face as usize).unwrap();
        let mut uses = Vec::new();
        for triangle in span.first..span.first + span.count {
            let points = mesh
                .triangle(triangle as usize)
                .unwrap()
                .map(|vertex| mesh.position(vertex as usize).unwrap());
            for edge in 0..3 {
                let a = key(points[edge]).unwrap();
                let b = key(points[(edge + 1) % 3]).unwrap();
                if a != b {
                    let key = if a < b { [a, b] } else { [b, a] };
                    uses.push(EdgeUse {
                        key,
                        triangle,
                        edge: edge as u32,
                    });
                }
            }
        }
        uses.sort_unstable_by_key(|edge| edge.key);
        let mut first = 0;
        while first < uses.len() {
            let mut end = first + 1;
            while end < uses.len() && uses[end].key == uses[first].key {
                end += 1;
            }
            if end - first == 2 {
                let [used, other] = [uses[first], uses[first + 1]];
                let [a, b, n0] = geometry(mesh, used.triangle, used.edge).unwrap();
                let [_, _, n1] = geometry(mesh, other.triangle, other.edge).unwrap();
                if glam::Vec3::from(n0).dot(glam::Vec3::from(n1)) <= 0.99999 {
                    packed.push(SilEdge { a, b, n0, n1 });
                }
            }
            first = end;
        }
    }
    packed
}

#[test]
fn one_pass_packs_the_same_bytes_at_exact_capacity_on_every_fixture() {
    let mut total = 0;
    for bytes in fixture_meshes() {
        let mesh = MeshView::decode(&bytes, Default::default()).unwrap();
        let before = passes::count();
        let candidates = Candidates::find(&mesh, u64::MAX).unwrap();
        let counted = candidates.packed_bytes();
        let packed = candidates.pack(&mesh).unwrap();
        assert_eq!(passes::count() - before, 1);
        assert_eq!(packed.len(), packed.capacity());
        assert_eq!(counted, std::mem::size_of_val(packed.as_slice()) as u64);
        let expected = packed_while_visiting(&mesh);
        assert!(bytemuck::cast_slice::<_, u8>(&packed) == bytemuck::cast_slice::<_, u8>(&expected));
        total += packed.len();
    }
    assert!(total > 100_000, "{total}");
}

#[test]
fn candidates_beyond_the_budget_are_refused_at_the_exact_byte() {
    let mut refused = 0;
    for bytes in fixture_meshes().iter().take(20) {
        let mesh = MeshView::decode(bytes, Default::default()).unwrap();
        let exact = Candidates::find(&mesh, u64::MAX).unwrap().packed_bytes();
        assert!(Candidates::find(&mesh, exact).is_ok());
        let Some(short) = exact.checked_sub(1) else {
            continue; // A flat mesh has none to refuse.
        };
        assert!(matches!(
            Candidates::find(&mesh, short),
            Err(RenderError::Budget("CPU preparation"))
        ));
        refused += 1;
    }
    assert!(refused > 5, "{refused}");
}
