//! Deterministic geometric silhouette candidates, adapted from render-look/scene.rs.
//! Sorting edge uses replaces hash maps and atomic GPU append with bounded scratch space.
use crate::RenderError;
use bytemuck::{Pod, Zeroable};
use onecad_protocol::mesh::MeshView;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct SilEdge {
    pub a: [f32; 3],
    pub b: [f32; 3],
    pub n0: [f32; 3],
    pub n1: [f32; 3],
}

#[derive(Clone, Copy)]
struct EdgeUse {
    key: [[i64; 3]; 2],
    triangle: u32,
    edge: u32,
}

pub(crate) fn scratch_bytes(mesh: &MeshView<'_>) -> Result<u64, RenderError> {
    let mut largest = 0;
    for face in 0..mesh.header().face_count {
        let span = mesh
            .face_range(face as usize)
            .ok_or(RenderError::Mesh("silhouette face"))?;
        largest = largest.max(u64::from(span.count));
    }
    crate::limits::mul(
        crate::limits::mul(largest, 3)?,
        std::mem::size_of::<EdgeUse>() as u64,
    )
}

fn key(point: [f32; 3]) -> Result<[i64; 3], RenderError> {
    let scaled = point.map(|v| f64::from(v) * 1e4);
    if scaled
        .iter()
        .any(|v| *v < i64::MIN as f64 || *v >= i64::MAX as f64)
    {
        return Err(RenderError::Mesh("silhouette weld coordinate range"));
    }
    Ok(scaled.map(|v| v.round() as i64))
}

fn edge_uses(
    mesh: &MeshView<'_>,
    first: u32,
    count: u32,
    uses: &mut Vec<EdgeUse>,
) -> Result<(), RenderError> {
    uses.clear();
    for triangle in first..first + count {
        let indices = mesh
            .triangle(triangle as usize)
            .ok_or(RenderError::Mesh("silhouette triangle"))?;
        let a = mesh
            .position(indices[0] as usize)
            .ok_or(RenderError::Mesh("silhouette position"))?;
        let b = mesh
            .position(indices[1] as usize)
            .ok_or(RenderError::Mesh("silhouette position"))?;
        let c = mesh
            .position(indices[2] as usize)
            .ok_or(RenderError::Mesh("silhouette position"))?;
        let keys = [key(a)?, key(b)?, key(c)?];
        for index in 0..3 {
            let (ka, kb) = (keys[index], keys[(index + 1) % 3]);
            if ka == kb {
                continue;
            }
            let key = if ka < kb { [ka, kb] } else { [kb, ka] };
            uses.push(EdgeUse {
                key,
                triangle,
                edge: index as u32,
            });
        }
    }
    uses.sort_unstable_by_key(|edge| edge.key);
    Ok(())
}

fn geometry(mesh: &MeshView<'_>, triangle: u32, edge: u32) -> Result<[[f32; 3]; 3], RenderError> {
    let indices = mesh
        .triangle(triangle as usize)
        .ok_or(RenderError::Mesh("silhouette triangle"))?;
    let mut points = [[0.0; 3]; 3];
    for (point, index) in points.iter_mut().zip(indices) {
        *point = mesh
            .position(index as usize)
            .ok_or(RenderError::Mesh("silhouette position"))?;
    }
    let normal = (glam::Vec3::from(points[1]) - glam::Vec3::from(points[0]))
        .cross(glam::Vec3::from(points[2]) - glam::Vec3::from(points[0]))
        .normalize_or_zero()
        .to_array();
    Ok([
        points[edge as usize],
        points[(edge as usize + 1) % 3],
        normal,
    ])
}

/// An edge its face folds along: a candidate before packing, at a quarter of the packed size.
#[derive(Clone, Copy)]
struct Crease {
    triangle: u32,
    edge: u32,
    neighbor: u32,
}

impl Crease {
    fn pack(self, mesh: &MeshView<'_>) -> Result<SilEdge, RenderError> {
        let [a, b, n0] = geometry(mesh, self.triangle, self.edge)?;
        let [_, _, n1] = geometry(mesh, self.neighbor, 0)?;
        Ok(SilEdge { a, b, n0, n1 })
    }
}

/// The candidates of one mesh, found by a single pass so that admission can count them
/// before their packed array exists.
pub(crate) struct Candidates(Vec<Crease>);

impl Candidates {
    /// Refuses as soon as the packed candidates would not fit `maximum_bytes`.
    pub fn find(mesh: &MeshView<'_>, maximum_bytes: u64) -> Result<Self, RenderError> {
        #[cfg(test)]
        passes::record();
        let mut uses = Vec::new();
        let capacity = scratch_bytes(mesh)? / std::mem::size_of::<EdgeUse>() as u64;
        uses.try_reserve_exact(capacity as usize)
            .map_err(|_| RenderError::Budget("silhouette scratch"))?;
        // Every candidate takes two of the three edge uses of each triangle, so this never
        // grows. With a vertex for every four triangles or more, it stays below the
        // positions, normals and indices that the minimum estimate already admitted.
        let mut creases = Vec::new();
        creases
            .try_reserve_exact(mesh.header().triangle_count as usize * 3 / 2)
            .map_err(|_| RenderError::Budget("silhouette candidates"))?;
        for face in 0..mesh.header().face_count {
            let span = mesh
                .face_range(face as usize)
                .ok_or(RenderError::Mesh("silhouette face"))?;
            edge_uses(mesh, span.first, span.count, &mut uses)?;
            face_creases(mesh, &uses, &mut creases)?;
            if packed_bytes(creases.len()) > maximum_bytes {
                return Err(RenderError::Budget("CPU preparation"));
            }
        }
        creases.shrink_to_fit();
        Ok(Self(creases))
    }

    pub fn packed_bytes(&self) -> u64 {
        packed_bytes(self.0.len())
    }

    pub fn pack(self, mesh: &MeshView<'_>) -> Result<Vec<SilEdge>, RenderError> {
        let mut packed = Vec::new();
        packed
            .try_reserve_exact(self.0.len())
            .map_err(|_| RenderError::Budget("silhouette candidates"))?;
        for crease in self.0 {
            packed.push(crease.pack(mesh)?);
        }
        Ok(packed)
    }
}

fn packed_bytes(count: usize) -> u64 {
    count as u64 * std::mem::size_of::<SilEdge>() as u64
}

/// Appends the edges of one face that exactly two of its triangles share at an angle.
fn face_creases(
    mesh: &MeshView<'_>,
    uses: &[EdgeUse],
    creases: &mut Vec<Crease>,
) -> Result<(), RenderError> {
    for shared in uses.chunk_by(|a, b| a.key == b.key) {
        let [first, second] = shared else { continue };
        let crease = Crease {
            triangle: first.triangle,
            edge: first.edge,
            neighbor: second.triangle,
        };
        let edge = crease.pack(mesh)?;
        if glam::Vec3::from(edge.n0).dot(glam::Vec3::from(edge.n1)) <= 0.99999 {
            creases.push(crease);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn candidates(mesh: &MeshView<'_>) -> Result<Vec<SilEdge>, RenderError> {
    Candidates::find(mesh, u64::MAX)?.pack(mesh)
}

/// Passes over a mesh on this thread; a preparation makes one for each geometry it packs.
#[cfg(test)]
pub(crate) mod passes {
    use std::cell::Cell;
    thread_local!(static COUNT: Cell<usize> = const { Cell::new(0) });
    pub fn record() {
        COUNT.set(COUNT.get() + 1);
    }
    pub fn count() -> usize {
        COUNT.get()
    }
}

#[cfg(test)]
#[path = "silhouette_tests.rs"]
mod tests;
