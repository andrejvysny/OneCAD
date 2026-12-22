//! MESH1 → 3MF adapter — the one place that parses mesh bytes for `export_3mf_file`.
//!
//! `onecad-core`'s [`threemf`](onecad_core::io::threemf) writer is deliberately
//! dumb (plain arrays, no MESH1 knowledge — see its module docs). This module
//! is the bridge: it pulls each body's fine-LOD MESH1 blob via [`MeshProvider`],
//! reads the sections the picking/colour idiom in
//! `crates/onecad-app/tests/face_color_reopen.rs` already established, merges the two
//! colour sources per face, and hands the writer plain [`ThreeMfBody`] values.
//!
//! # Colour precedence (lowest first)
//!
//! 1. Mesh `FACE_COLORS` (import-derived; alpha `0` = unset, per
//!    `protocol/mesh_format.md` §4).
//! 2. Authored per-face colour (`BodyMeta.face_colors`), joined against the
//!    mesh's face id table:
//!    - id table carries `TopoKey`s (the common case): join through the
//!      already-resolved [`StepExportAttributes::face_colors`] (W2/W3's
//!      `ElementId → TopoKey` ladder — reused verbatim, no second resolution
//!      path).
//!    - id table carries `ElementId`s (`ids_have_element_ids()`): the
//!      TopoKey-keyed map does not apply (different key space), so this joins
//!      [`raw_face_colors_by_body`]'s `ElementId → color` map directly — no
//!      resolution needed at all, since the mesh already names faces by
//!      `ElementId`.
//!
//! Whole-body fallback (`BodyMeta.color`) becomes the object-level
//! `basematerials` default, so a triangle with no face colour at all still
//! picks up the body's own authored colour rather than rendering unstyled.
//!
//! # Connectivity
//!
//! MESH1 repeats a shared vertex once per face; 3MF wants one connected mesh.
//! [`weld`] joins the copies here, on this side of the wire only, and a mesh that
//! is still not closed is refused ([`MESH_NOT_CLOSED`]).
//!
//! An id that resolves to nothing in either lane is simply uncoloured — never
//! guessed (H5-B discipline, same as [`crate::export::resolve_face_colors`]).

use std::collections::{BTreeMap, HashMap};

use onecad_core::ids::{BodyId, SnapshotId};
use onecad_core::io::threemf::ThreeMfBody;
use onecad_core::regen::{Diagnostic, EngineError, Lod, OpFailureCode, Severity};

use onecad_protocol::mesh::{f32_le, u32_le, MeshHeaderView};

use crate::export::{PendingFaceColor, StepExportAttributes};
use crate::worker::{wire, MeshProvider};

mod weld;
use weld::{weld, NotClosed};

/// Diagnostic code of a body refused because its mesh does not enclose a volume.
/// The UI presents it (`reason_text`).
pub const MESH_NOT_CLOSED: &str = "THREEMF_MESH_NOT_CLOSED";

const SEC_POSITIONS: u32 = 1;
const SEC_INDICES: u32 = 3;
const SEC_FACE_RANGES: u32 = 4;
const SEC_FACE_ID_OFFS: u32 = 5;
const SEC_FACE_ID_CHARS: u32 = 6;
const SEC_FACE_COLORS: u32 = 12;

/// Groups the raw (pre-resolution) authored face colours by body, keyed by the
/// `ElementId`'s own string form.
///
/// Captured from [`PendingFaceColor`] **before** [`crate::export::resolve_face_colors`]
/// consumes the list — that call turns each entry into a `TopoKey`-keyed map,
/// which is the right join key when the mesh id table carries `TopoKey`s but
/// the WRONG key space when it carries `ElementId`s (`ids_have_element_ids()`).
/// Cloning `pending` in the caller before resolution keeps this a read of data
/// already computed, not a second resolution path.
#[must_use]
pub fn raw_face_colors_by_body(
    pending: &[PendingFaceColor],
) -> HashMap<BodyId, BTreeMap<String, [u8; 4]>> {
    let mut out: HashMap<BodyId, BTreeMap<String, [u8; 4]>> = HashMap::new();
    for item in pending {
        out.entry(item.body)
            .or_default()
            .insert(item.element.as_str().to_string(), item.color);
    }
    out
}

/// Fetches every body's fine-LOD mesh and folds it into the writer's plain
/// input, in `bodies` order (the caller's order is the export's determinism —
/// see `onecad_core::io::threemf`'s module docs).
///
/// # Errors
/// [`EngineError`] on a disconnected worker, a worker-side tessellation
/// failure, or a MESH1 blob that fails header/section validation (the mesh
/// pipeline forwards blobs verbatim per Invariant 5, so a bad blob here means
/// the worker itself sent something wrong — surfaced, never guessed past), or
/// [`MESH_NOT_CLOSED`] for a body whose mesh does not enclose a volume.
pub async fn build_bodies(
    bodies: &[BodyId],
    meshes: &dyn MeshProvider,
    snapshot: Option<SnapshotId>,
    attributes: &StepExportAttributes,
    raw_face_colors: &HashMap<BodyId, BTreeMap<String, [u8; 4]>>,
) -> Result<Vec<ThreeMfBody>, EngineError> {
    let Some(snapshot) = snapshot else {
        return Err(EngineError::Protocol {
            message: "export3mf: no published snapshot to mesh bodies against".into(),
        });
    };
    let mut out = Vec::with_capacity(bodies.len());
    for &body in bodies {
        // Face colours were resolved against `snapshot`; a mesh from any other
        // head would pair them with the wrong faces.
        let blob = crate::worker::fetch_mesh_exact(meshes, body, Lod::Fine, snapshot).await?;
        let wire_body_id = wire::body_id_wire(body);
        let name = attributes.body_names.get(&wire_body_id).cloned();
        let body_color = attributes.body_colors.get(&wire_body_id).copied();
        let authored_topo = attributes.face_colors.get(&wire_body_id);
        let authored_element = raw_face_colors.get(&body);
        out.push(mesh_to_threemf_body(
            &blob,
            &wire_body_id,
            name,
            body_color,
            authored_topo,
            authored_element,
        )?);
    }
    Ok(out)
}

fn missing_section(name: &str) -> EngineError {
    EngineError::Protocol {
        message: format!("export3mf: MESH1 blob missing required section {name}"),
    }
}

/// The one place that decides what happens to a body that is not a closed mesh:
/// the whole export is refused. A slicer would have to guess the missing surface,
/// and leaving the body out would drop geometry silently.
fn refuse_not_closed(body: &str, name: Option<&str>, defect: NotClosed) -> EngineError {
    let message = format!(
        "export3mf: the mesh of {} is not closed ({} open, {} shared and {} flipped edges)",
        name.unwrap_or(body),
        defect.open_edges,
        defect.shared_edges,
        defect.flipped_edges
    );
    EngineError::OpFailed {
        code: OpFailureCode::GeometryInvalid,
        recoverable: true,
        message: message.clone(),
        diagnostics: vec![Diagnostic {
            severity: Severity::Error,
            code: MESH_NOT_CLOSED.into(),
            message,
            stage: Some("export".into()),
            reason_code: None,
            evidence: Some(serde_json::json!({ "mesh": {
                "bodyId": body,
                "bodyName": name,
                "openEdges": defect.open_edges,
                "sharedEdges": defect.shared_edges,
                "flippedEdges": defect.flipped_edges,
                "firstAt": defect.at,
                "coordinateSpacing": defect.spacing,
            }})),
        }],
    }
}

/// Parses one body's MESH1 blob into the writer's plain-array input, joining the
/// per-face vertices ([`weld`]) and merging the two colour lanes per module docs.
fn mesh_to_threemf_body(
    blob: &[u8],
    body: &str,
    name: Option<String>,
    body_color: Option<[u8; 4]>,
    authored_topo: Option<&BTreeMap<String, [u8; 4]>>,
    authored_element: Option<&BTreeMap<String, [u8; 4]>>,
) -> Result<ThreeMfBody, EngineError> {
    // The FULL checked decoder, not the header check: every offset read below
    // is in bounds only because it validated each section's extent and the id
    // and range tables. A header-valid, body-truncated blob used to index past
    // the buffer and panic the export task.
    let checked =
        onecad_protocol::mesh::MeshView::decode(blob, onecad_protocol::mesh::MeshLimits::default())
            .map_err(|e| EngineError::Protocol {
                message: format!("export3mf: invalid MESH1 blob: {e}"),
            })?;
    let view = checked.header();
    let pos = view
        .section(SEC_POSITIONS)
        .ok_or_else(|| missing_section("POSITIONS"))?;
    let idx = view
        .section(SEC_INDICES)
        .ok_or_else(|| missing_section("INDICES"))?;
    let fr = view
        .section(SEC_FACE_RANGES)
        .ok_or_else(|| missing_section("FACE_RANGES"))?;

    let pbase = pos.offset as usize;
    let vertices: Vec<[f32; 3]> = (0..view.vertex_count as usize)
        .map(|i| {
            let o = pbase + i * 12;
            [f32_le(blob, o), f32_le(blob, o + 4), f32_le(blob, o + 8)]
        })
        .collect();

    let ibase = idx.offset as usize;
    let triangles: Vec<[u32; 3]> = (0..view.triangle_count as usize)
        .map(|t| {
            let o = ibase + t * 12;
            [u32_le(blob, o), u32_le(blob, o + 4), u32_le(blob, o + 8)]
        })
        .collect();

    let face_ids = read_id_table(view, blob)?;
    let mesh_face_colors = read_face_colors_section(view, blob);
    let uses_element_ids = view.ids_have_element_ids();

    let face_count = view.face_count as usize;
    let mut face_color: Vec<Option<[u8; 4]>> = vec![None; face_count];
    for f in 0..face_count {
        // Lane 1: import-derived, positional (alpha 0 = unset — mesh_format.md §4).
        let mut resolved = mesh_face_colors.as_ref().and_then(|colors| {
            let c = colors[f];
            (c[3] != 0).then_some(c)
        });
        // Lane 2: authored override, joined by the id table's own key space.
        let fid = &face_ids[f];
        let authored = if uses_element_ids {
            authored_element.and_then(|m| m.get(fid))
        } else {
            authored_topo.and_then(|m| m.get(fid))
        };
        if let Some(color) = authored {
            resolved = Some(*color);
        }
        face_color[f] = resolved;
    }

    let mut palette: Vec<[u8; 4]> = Vec::new();
    let mut index_of: HashMap<[u8; 4], u32> = HashMap::new();
    let default_color_index = body_color.map(|c| palette_index(c, &mut palette, &mut index_of));

    let mut triangle_colors: Vec<Option<u32>> = vec![None; triangles.len()];
    let frbase = fr.offset as usize;
    for (f, color) in face_color.iter().enumerate() {
        let Some(color) = *color else {
            continue;
        };
        let idx_val = palette_index(color, &mut palette, &mut index_of);
        let base = frbase + f * 8;
        let first = u32_le(blob, base) as usize;
        let count = u32_le(blob, base + 4) as usize;
        for slot in triangle_colors.iter_mut().skip(first).take(count) {
            *slot = Some(idx_val);
        }
    }

    let welded = weld(&vertices, &triangles);
    welded
        .check_closed()
        .map_err(|defect| refuse_not_closed(body, name.as_deref(), defect))?;
    let triangle_colors = welded.kept.iter().map(|&t| triangle_colors[t]).collect();

    Ok(ThreeMfBody {
        name,
        vertices: welded.vertices,
        triangles: welded.triangles,
        triangle_colors,
        palette,
        default_color_index,
    })
}

/// Dedupes `color` into `palette`, returning its (possibly newly-assigned) index.
fn palette_index(
    color: [u8; 4],
    palette: &mut Vec<[u8; 4]>,
    index_of: &mut HashMap<[u8; 4], u32>,
) -> u32 {
    if let Some(&i) = index_of.get(&color) {
        return i;
    }
    let i = palette.len() as u32;
    palette.push(color);
    index_of.insert(color, i);
    i
}

/// Reads FACE_ID_OFFS/FACE_ID_CHARS (always present — `mesh_format.md` §4 marks
/// both `required`), the offset+chars idiom `face_color_reopen.rs` already uses.
fn read_id_table(view: &MeshHeaderView, blob: &[u8]) -> Result<Vec<String>, EngineError> {
    let offs = view
        .section(SEC_FACE_ID_OFFS)
        .ok_or_else(|| missing_section("FACE_ID_OFFS"))?;
    let chars = view
        .section(SEC_FACE_ID_CHARS)
        .ok_or_else(|| missing_section("FACE_ID_CHARS"))?;
    let (obase, cbase) = (offs.offset as usize, chars.offset as usize);
    let n = view.face_count as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let lo = u32_le(blob, obase + i * 4) as usize;
        let hi = u32_le(blob, obase + (i + 1) * 4) as usize;
        out.push(String::from_utf8_lossy(&blob[cbase + lo..cbase + hi]).into_owned());
    }
    Ok(out)
}

/// Reads the optional FACE_COLORS section (type 12), one `[r,g,b,a]` per face
/// in face order — a straight positional array, no id-table lookup needed.
fn read_face_colors_section(view: &MeshHeaderView, blob: &[u8]) -> Option<Vec<[u8; 4]>> {
    let sec = view.section(SEC_FACE_COLORS)?;
    let base = sec.offset as usize;
    Some(
        (0..view.face_count as usize)
            .map(|f| {
                let o = base + f * 4;
                [blob[o], blob[o + 1], blob[o + 2], blob[o + 3]]
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Header (64) + five 16-byte section entries, every section empty at the
    /// end of the blob, while the header claims one vertex/triangle/face.
    fn header_valid_body_truncated_mesh() -> Vec<u8> {
        let sections = [
            SEC_POSITIONS,
            SEC_INDICES,
            SEC_FACE_RANGES,
            SEC_FACE_ID_OFFS,
            SEC_FACE_ID_CHARS,
        ];
        let len = 64 + sections.len() * 16;
        let mut blob = vec![0u8; len];
        blob[0..4].copy_from_slice(&0x4D45_5348u32.to_le_bytes());
        blob[4..6].copy_from_slice(&1u16.to_le_bytes());
        for count_offset in [0x08, 0x0C, 0x10] {
            blob[count_offset..count_offset + 4].copy_from_slice(&1u32.to_le_bytes());
        }
        blob[0x1E..0x20].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        for (index, section) in sections.iter().enumerate() {
            let base = 64 + index * 16;
            blob[base..base + 4].copy_from_slice(&section.to_le_bytes());
            blob[base + 8..base + 12].copy_from_slice(&(len as u32).to_le_bytes());
        }
        blob
    }

    /// Audit 33: the exporter indexed section data after a header-only check.
    #[test]
    fn malformed_mesh_is_refused_instead_of_panicking_the_export() {
        let blob = header_valid_body_truncated_mesh();
        assert!(
            onecad_protocol::mesh::validate_mesh_blob(&blob).is_ok(),
            "the fixture must pass the header-only check the exporter used to rely on"
        );
        let refused = mesh_to_threemf_body(&blob, "body1", None, None, None, None);
        assert!(
            matches!(refused, Err(EngineError::Protocol { .. })),
            "a truncated body is a protocol error, not an out-of-bounds read"
        );
    }

    /// A tetrahedron as MESH1, one face per triangle, cut to its first `faces`.
    fn tetrahedron_mesh(faces: u32) -> Vec<u8> {
        let p = [[0f32, 0., 0.], [1., 0., 0.], [0., 1., 0.], [0., 0., 1.]];
        let corners = [[0, 2, 1], [0, 1, 3], [1, 2, 3], [2, 0, 3]];
        let corners = &corners[..faces as usize];
        let words = |values: Vec<u32>| values.iter().flat_map(|v| v.to_le_bytes()).collect();
        let positions = corners.iter().flatten().flat_map(|&i: &usize| p[i]);
        let ids: String = (0..faces).map(|f| format!("f:{f}")).collect();
        let sections: [(u32, Vec<u8>); 5] = [
            (
                SEC_POSITIONS,
                positions.flat_map(|c: f32| c.to_le_bytes()).collect(),
            ),
            (SEC_INDICES, words((0..faces * 3).collect())),
            (
                SEC_FACE_RANGES,
                words((0..faces).flat_map(|f| [f, 1]).collect()),
            ),
            (
                SEC_FACE_ID_OFFS,
                words((0..=faces).map(|f| f * 3).collect()),
            ),
            (SEC_FACE_ID_CHARS, ids.into_bytes()),
        ];
        let mut blob = vec![0u8; 64];
        blob[0..4].copy_from_slice(&0x4D45_5348u32.to_le_bytes());
        blob[4..6].copy_from_slice(&1u16.to_le_bytes());
        for (at, count) in [(0x08, faces * 3), (0x0C, faces), (0x10, faces)] {
            blob[at..at + 4].copy_from_slice(&count.to_le_bytes());
        }
        blob[0x1E..0x20].copy_from_slice(&5u16.to_le_bytes());
        for at in [0x2C, 0x30, 0x34] {
            blob[at..at + 4].copy_from_slice(&1f32.to_le_bytes());
        }
        let mut offset = 64 + 5 * 16;
        for (kind, data) in &sections {
            let entry = [*kind, 0, offset as u32, data.len() as u32];
            blob.extend(entry.iter().flat_map(|word| word.to_le_bytes()));
            offset += data.len().next_multiple_of(4);
        }
        for (_, data) in sections {
            blob.extend(data);
            blob.resize(blob.len().next_multiple_of(4), 0);
        }
        blob
    }

    struct Tetrahedron(u32);

    #[async_trait::async_trait]
    impl MeshProvider for Tetrahedron {
        async fn fetch_mesh(
            &self,
            _: BodyId,
            _: Lod,
            _: SnapshotId,
        ) -> Result<Vec<u8>, EngineError> {
            Ok(tetrahedron_mesh(self.0))
        }
    }

    async fn build(faces: u32) -> Result<Vec<ThreeMfBody>, EngineError> {
        let body = BodyId(uuid::Uuid::from_u128(1));
        let attributes = StepExportAttributes {
            body_names: [(wire::body_id_wire(body), "Bracket".to_owned())].into(),
            ..Default::default()
        };
        let snapshot = Some(SnapshotId(7));
        build_bodies(
            &[body],
            &Tetrahedron(faces),
            snapshot,
            &attributes,
            &HashMap::new(),
        )
        .await
    }

    /// ONECAD-391B: an open mesh is refused by name, with the body and the gap.
    #[tokio::test]
    async fn an_open_mesh_is_refused_with_a_named_reason() {
        let closed = build(4).await.expect("a closed tetrahedron exports");
        assert_eq!(
            (closed[0].vertices.len(), closed[0].triangles.len()),
            (4, 4)
        );
        let refused = build(3).await;
        let Err(EngineError::OpFailed {
            code: OpFailureCode::GeometryInvalid,
            diagnostics,
            ..
        }) = refused
        else {
            panic!("expected a refusal: {refused:?}");
        };
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, MESH_NOT_CLOSED);
        let mesh = &diagnostics[0].evidence.as_ref().unwrap()["mesh"];
        assert_eq!(mesh["bodyName"], "Bracket");
        assert_eq!(
            (&mesh["openEdges"], &mesh["sharedEdges"]),
            (&3.into(), &0.into())
        );
        assert_eq!(mesh["firstAt"], serde_json::json!([0.0, 0.5, 0.0]));
    }

    struct MovedHead;

    #[async_trait::async_trait]
    impl MeshProvider for MovedHead {
        async fn fetch_mesh(
            &self,
            _: BodyId,
            _: Lod,
            _: SnapshotId,
        ) -> Result<Vec<u8>, EngineError> {
            Ok(Vec::new())
        }
        async fn fetch_mesh_at(
            &self,
            _: BodyId,
            _: Lod,
            requested: SnapshotId,
        ) -> Result<(Vec<u8>, SnapshotId), EngineError> {
            Ok((Vec::new(), SnapshotId(requested.0 + 1)))
        }
    }

    /// Audit 11 / SR-07: face colours are resolved against one snapshot, so a
    /// mesh the transport re-fetched at a newer head must not be exported.
    #[tokio::test]
    async fn export_refuses_a_mesh_from_another_head() {
        let body = BodyId(uuid::Uuid::from_u128(1));
        let refused = build_bodies(
            &[body],
            &MovedHead,
            Some(SnapshotId(7)),
            &StepExportAttributes::default(),
            &HashMap::new(),
        )
        .await;
        assert!(matches!(
            refused,
            Err(EngineError::OpFailed {
                code: onecad_core::regen::OpFailureCode::StalePreview,
                ..
            })
        ));
    }
}
