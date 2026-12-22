use super::*;

/// A unit tetrahedron, outward wound, with three vertices of its own per face —
/// the way MESH1 stores it.
fn tetrahedron(offset: f32) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
    let p = [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
    let faces = [[0, 2, 1], [0, 1, 3], [1, 2, 3], [2, 0, 3]];
    let vertices = faces.iter().flatten();
    let vertices = vertices.map(|&i: &usize| [p[i][0] + offset, p[i][1], p[i][2]]);
    let triangles = (0..4).map(|f| [f * 3, f * 3 + 1, f * 3 + 2]);
    (vertices.collect(), triangles.collect())
}

#[test]
fn face_copies_join_and_close() {
    let (vertices, triangles) = tetrahedron(0.0);
    let welded = weld(&vertices, &triangles);
    assert_eq!(welded.vertices.len(), 4);
    assert_eq!(welded.kept, [0, 1, 2, 3]);
    for (index, triangle) in welded.triangles.iter().enumerate() {
        let source = triangles[index].map(|v| vertices[v as usize]);
        assert_eq!(triangle.map(|v| welded.vertices[v as usize]), source);
    }
    assert_eq!(welded.check_closed(), Ok(()));
}

/// The nearest distinct f32 is still another vertex: joining it would need a
/// tolerance, and a tolerance also joins real, thin geometry.
#[test]
fn near_but_distinct_vertices_stay_separate() {
    let (mut vertices, triangles) = tetrahedron(1.0);
    let moved = vertices[0][0].next_up();
    assert_ne!(moved, vertices[0][0]);
    vertices[0][0] = moved;
    let welded = weld(&vertices, &triangles);
    assert_eq!(welded.vertices.len(), 5);
    let open = welded.check_closed().unwrap_err();
    assert_eq!((open.open_edges, open.shared_edges), (4, 0));
}

#[test]
fn signed_zero_is_one_position() {
    let (mut vertices, triangles) = tetrahedron(0.0);
    vertices[0] = [-0.0, 0.0, -0.0];
    let welded = weld(&vertices, &triangles);
    assert_eq!(welded.vertices.len(), 4);
    assert!(welded
        .vertices
        .iter()
        .flatten()
        .all(|c| c.to_bits() != (-0.0f32).to_bits()));
    assert_eq!(welded.check_closed(), Ok(()));
}

/// A pole triangle: two corners are one place. Without it the mesh stays closed
/// and every later triangle still names its own source.
#[test]
fn a_collapsed_triangle_is_dropped_without_opening_the_mesh() {
    let (mut vertices, mut triangles) = tetrahedron(0.0);
    let base = vertices.len() as u32;
    vertices.extend([[0., 0., 1.], [0., 0., 1.], [1., 0., 0.]]);
    triangles.insert(1, [base, base + 1, base + 2]);
    let welded = weld(&vertices, &triangles);
    assert_eq!(welded.kept, [0, 2, 3, 4]);
    assert_eq!(welded.check_closed(), Ok(()));
}

/// 20 m from the origin f32 holds 0.002 mm, so a finer strip folds onto itself and
/// its rim is used four times. The report must blame the coordinates, not the body;
/// the same defect in a coarse mesh is the body's own.
#[test]
fn a_mesh_finer_than_its_coordinates_reports_their_spacing() {
    let folded = |origin: f64, width: f64| {
        // Two slivers whose long edges lie a third of the far spacing apart.
        let at = |x: f64, y: f64, z: f64| [origin + x, y, z].map(|c| c as f32);
        let gap = width / 6.0;
        let mut vertices = Vec::new();
        for offset in [0.0, gap] {
            let sign = if offset == 0.0 { -1.0 } else { 1.0 };
            let p = [
                at(offset, 0.0, 0.0),
                at(offset, 0.0, 1.0),
                at(offset + sign * width, width, 0.5),
                at(offset + sign * width, -width, 0.5),
            ];
            let faces = [[0, 1, 2], [0, 3, 1], [0, 2, 3], [1, 3, 2]];
            vertices.extend(faces.iter().flatten().map(|&i: &usize| p[i]));
        }
        let triangles: Vec<_> = (0..8).map(|f| [f * 3, f * 3 + 1, f * 3 + 2]).collect();
        weld(&vertices, &triangles).check_closed()
    };
    assert_eq!(folded(0.0, 0.004), Ok(()), "near the origin it is closed");
    let far = folded(20_000.0, 0.004).unwrap_err();
    assert_eq!((far.open_edges, far.shared_edges), (0, 1));
    assert_eq!(far.spacing, Some(2f32.powi(-9)), "0.00195 mm");

    let (vertices, triangles) = tetrahedron(20_000.0);
    let open = weld(&vertices, &triangles[..3]).check_closed().unwrap_err();
    assert_eq!(open.spacing, None, "a coarse mesh is open by itself");
}

#[test]
fn every_defect_is_counted_by_kind_and_located() {
    let (vertices, triangles) = tetrahedron(0.0);
    let missing = weld(&vertices, &triangles[..3]).check_closed();
    let missing = missing.unwrap_err();
    assert_eq!((missing.open_edges, missing.shared_edges), (3, 0));
    assert_eq!(missing.at, Some([0.0, 0.5, 0.0]), "the first open edge");

    let mut flipped = triangles.clone();
    flipped[3].swap(0, 1);
    let flipped = weld(&vertices, &flipped).check_closed().unwrap_err();
    assert_eq!((flipped.flipped_edges, flipped.open_edges), (3, 0));

    // A second tetrahedron mirrored onto the edge from (0,0,0) to (0,0,1).
    let (mut both, mut twice) = (vertices.clone(), triangles.clone());
    both.extend(vertices.iter().map(|[x, y, z]| [-x, -y, *z]));
    twice.extend(triangles.iter().map(|t| t.map(|v| v + 12)));
    let shared = weld(&both, &twice).check_closed().unwrap_err();
    assert_eq!((shared.shared_edges, shared.open_edges), (1, 0));

    let empty = weld(&vertices, &[]).check_closed().unwrap_err();
    assert_eq!((empty.open_edges, empty.at), (0, None), "no surface at all");
}
