//! MESH1 gives every face its own vertices (crease-split normals, see
//! `protocol/mesh_format.md`), so its faces share no index. 3MF needs one
//! index-connected mesh per object: this module joins the copies and checks that
//! the result encloses a volume (ONECAD-391B).
//!
//! Two vertices join only when their f32 coordinates are equal. That is evidence,
//! not a tolerance: the mesher discretizes a shared edge once and both faces copy
//! those points, so copies are bit-equal, while a distinct vertex — however near —
//! stays distinct. MESH1 itself is never welded.

use std::collections::HashMap;

/// An index-connected triangle mesh. `kept` lists the source triangles in order.
#[derive(Debug, PartialEq)]
pub(super) struct Welded {
    pub(super) vertices: Vec<[f32; 3]>,
    pub(super) triangles: Vec<[u32; 3]>,
    pub(super) kept: Vec<usize>,
}

/// Why a mesh does not enclose a volume, in undirected edges.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct NotClosed {
    /// Used by one triangle: the rim of a gap.
    pub(super) open_edges: usize,
    /// Used by more than two triangles: surfaces touching along a line.
    pub(super) shared_edges: usize,
    /// Used by two triangles in the same direction: opposed winding.
    pub(super) flipped_edges: usize,
    /// The midpoint of the first bad edge; `None` when there are no triangles.
    pub(super) at: Option<[f32; 3]>,
}

/// Joins equal positions. Vertices keep first-use order, triangles their order.
/// A triangle whose corners joined has no area (a pole, where one point carries
/// several surface parameters); its neighbours already meet, so it is dropped.
pub(super) fn weld(vertices: &[[f32; 3]], triangles: &[[u32; 3]]) -> Welded {
    let mut index_of: HashMap<[u32; 3], u32> = HashMap::new();
    let mut welded = Welded {
        vertices: Vec::new(),
        triangles: Vec::with_capacity(triangles.len()),
        kept: Vec::with_capacity(triangles.len()),
    };
    for (source, triangle) in triangles.iter().enumerate() {
        // Adding +0.0 turns -0.0 into 0.0: the same place, written one way.
        let corners = triangle.map(|v| vertices[v as usize].map(|c| c + 0.0));
        let keys = corners.map(|corner| corner.map(f32::to_bits));
        if keys[0] == keys[1] || keys[1] == keys[2] || keys[2] == keys[0] {
            continue;
        }
        let indices = [0, 1, 2].map(|corner| {
            *index_of.entry(keys[corner]).or_insert_with(|| {
                welded.vertices.push(corners[corner]);
                welded.vertices.len() as u32 - 1
            })
        });
        welded.triangles.push(indices);
        welded.kept.push(source);
    }
    welded
}

impl Welded {
    /// Every edge must be used exactly twice, once in each direction.
    pub(super) fn check_closed(&self) -> Result<(), NotClosed> {
        // Per undirected edge (low, high): uses low→high and high→low.
        let mut uses: HashMap<(u32, u32), [usize; 2]> = HashMap::new();
        let edges = || {
            self.triangles
                .iter()
                .flat_map(|&[a, b, c]| [(a, b), (b, c), (c, a)])
        };
        for (from, to) in edges() {
            let key = (from.min(to), from.max(to));
            uses.entry(key).or_default()[usize::from(from > to)] += 1;
        }
        let mut found = NotClosed {
            open_edges: 0,
            shared_edges: 0,
            flipped_edges: 0,
            at: None,
        };
        for count in uses.values() {
            match count {
                [1, 1] => {}
                [1, 0] | [0, 1] => found.open_edges += 1,
                [2, 0] | [0, 2] => found.flipped_edges += 1,
                _ => found.shared_edges += 1,
            }
        }
        let bad = found.open_edges + found.shared_edges + found.flipped_edges;
        if bad == 0 && !self.triangles.is_empty() {
            return Ok(());
        }
        // The first in triangle order, so the report is the same every time.
        let first = edges().find(|&(a, b)| uses[&(a.min(b), a.max(b))] != [1, 1]);
        found.at = first.map(|(from, to)| {
            let (a, b) = (self.vertices[from as usize], self.vertices[to as usize]);
            [0, 1, 2].map(|axis| (a[axis] + b[axis]) / 2.0)
        });
        Err(found)
    }
}

#[cfg(test)]
#[path = "weld_tests.rs"]
mod tests;
