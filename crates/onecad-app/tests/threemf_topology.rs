//! ONECAD-391B on the production worker: every exported 3MF object is a closed,
//! index-connected mesh. The reader below knows only the 3MF core format; it
//! shares no code with the exporter.
#[allow(dead_code)]
#[path = "native_plate_support/host.rs"]
mod host;

use host::Harness;
use onecad_app::{
    api,
    worker::wire::{body_id_wire, sketch_wire},
};
use onecad_core::{
    document::{
        record::{
            BooleanMode, BooleanOp, BooleanParams, ExtrudeMode, ExtrudeParams, KnownOperation,
            Operation, OperationRecord, PlaneKind, SketchOpParams, SketchPlaneRef,
            TransformBodyParams, TransformRotation,
        },
        refs::SketchRegionRef,
        variables::Scalar,
    },
    edit::EditCommand,
    ids::{BodyId, EntityId, RecordId, RegionId, SketchId},
    math::{Vec2, Vec3},
    sketch::{Sketch, SketchEntity, WorldPlane},
};
use onecad_protocol::mesh::MeshView;
use std::{
    collections::{BTreeMap, HashMap},
    f64::consts::PI,
    io::Read,
    path::Path,
};
use uuid::Uuid;

/// The largest Fine linear deflection the tessellator may use (`deflections` in
/// worker/src/tess/Tessellate.cpp). A curved face's facets stay this close to it.
const FINE_CHORD_MM: f64 = 0.05;
/// f32 coordinates below 100 mm are exact to 4e-6 mm; planar solids get only that.
const PLANAR_RELATIVE: f64 = 1e-6;

struct Object {
    name: Option<String>,
    default_color: Option<String>,
    vertices: Vec<[f32; 3]>,
    triangles: Vec<[usize; 3]>,
    colors: Vec<Option<String>>,
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    let rest = &tag[start..];
    Some(rest[..rest.find('"')?].to_owned())
}

fn number<T: std::str::FromStr>(tag: &str, name: &str) -> T {
    let value = attribute(tag, name).unwrap_or_else(|| panic!("{name} missing in <{tag}>"));
    value.parse().ok().expect("a number")
}

/// Reads the objects in build order.
fn read_3mf(bytes: &[u8]) -> Vec<Object> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut xml = String::new();
    let mut part = archive.by_name("3D/3dmodel.model").unwrap();
    part.read_to_string(&mut xml).unwrap();
    assert!(xml.contains("unit=\"millimeter\""));

    let mut palettes: HashMap<String, Vec<String>> = HashMap::new();
    let mut objects: BTreeMap<usize, Object> = BTreeMap::new();
    let mut built = Vec::new();
    let (mut palette, mut object) = (String::new(), 0);
    for tag in xml.split('<').skip(1) {
        let tag = &tag[..tag.find('>').expect("a closed tag")];
        let color = |group: &str, index: &str| {
            let group = attribute(tag, group)?;
            Some(palettes[&group][number::<usize>(tag, index)].clone())
        };
        match tag.split([' ', '/']).next().unwrap() {
            "basematerials" => {
                palette = attribute(tag, "id").unwrap();
                palettes.insert(palette.clone(), Vec::new());
            }
            "base" => {
                let color = attribute(tag, "displaycolor").unwrap();
                palettes.get_mut(&palette).unwrap().push(color);
            }
            "object" => {
                object = number(tag, "id");
                let read = Object {
                    name: attribute(tag, "name"),
                    default_color: color("pid", "pindex"),
                    vertices: Vec::new(),
                    triangles: Vec::new(),
                    colors: Vec::new(),
                };
                assert!(objects.insert(object, read).is_none(), "object id reused");
            }
            "vertex" => {
                let vertex = ["x", "y", "z"].map(|axis| number(tag, axis));
                objects.get_mut(&object).unwrap().vertices.push(vertex);
            }
            "triangle" => {
                let color = color("pid", "p1");
                let object = objects.get_mut(&object).unwrap();
                let corners = ["v1", "v2", "v3"].map(|corner| number(tag, corner));
                object.triangles.push(corners);
                object.colors.push(color);
            }
            "item" => built.push(number::<usize>(tag, "objectid")),
            _ => {}
        }
    }
    assert_eq!(built.len(), objects.len(), "one build item per object");
    let mut take = |id| objects.remove(&id).expect("a defined object, built once");
    built.into_iter().map(&mut take).collect()
}

fn assert_closed(object: &Object, what: &str) {
    let mut uses: HashMap<(usize, usize), usize> = HashMap::new();
    for &[a, b, c] in &object.triangles {
        assert!(a != b && b != c && c != a, "{what}: degenerate triangle");
        for edge in [(a, b), (b, c), (c, a)] {
            *uses.entry(edge).or_default() += 1;
        }
    }
    let open = uses
        .iter()
        .filter(|(&(a, b), &count)| count != 1 || uses.get(&(b, a)) != Some(&1))
        .count();
    assert_eq!(
        open,
        0,
        "{what}: of {} directed edges, these lack exactly one opposite",
        uses.len()
    );
    let mut used = vec![false; object.vertices.len()];
    object
        .triangles
        .iter()
        .flatten()
        .for_each(|&v| used[v] = true);
    assert!(used.iter().all(|used| *used), "{what}: unused vertex");
}

fn volume(object: &Object) -> f64 {
    let at = |i: usize| object.vertices[i].map(f64::from);
    let signed = |&[a, b, c]: &[usize; 3]| {
        let (a, b, c) = (at(a), at(b), at(c));
        a[0] * (b[1] * c[2] - b[2] * c[1])
            + a[1] * (b[2] * c[0] - b[0] * c[2])
            + a[2] * (b[0] * c[1] - b[1] * c[0])
    };
    object.triangles.iter().map(signed).sum::<f64>() / 6.0
}

async fn started(root: &Path) -> Harness {
    host::required_worker();
    Harness::new(root).await
}

/// Exports twice, proves determinism, and checks each object against the body it
/// came from: same name, triangles, order and colours as the fine MESH1.
async fn exported(h: &Harness, root: &Path) -> Vec<(String, Object)> {
    let read = |name: &str| {
        let path = root.join(name);
        async move {
            let target = Some(path.to_string_lossy().into_owned());
            api::export_3mf_file(&h.state, h.host.clone(), target)
                .await
                .unwrap();
            std::fs::read(path).unwrap()
        }
    };
    let (first, second) = (read("first.3mf").await, read("second.3mf").await);
    assert!(first == second, "3MF output is deterministic");
    let objects = read_3mf(&first);

    let projection = h.projection().await;
    let order = h
        .state
        .runtime
        .lock()
        .await
        .as_ref()
        .unwrap()
        .head_body_ids();
    assert_eq!(objects.len(), order.len(), "one object per body");
    let mut out = Vec::new();
    for (body, object) in order.iter().zip(objects) {
        let id = body.to_string();
        assert_eq!(object.name.as_ref(), Some(&projection.bodies[&id].name));
        let session = Some(projection.runtime_session.clone());
        let blob = api::get_mesh(&h.state, id.clone(), "fine".into(), None, session)
            .await
            .unwrap();
        assert_same_triangles(&object, &blob);
        assert_closed(&object, &id);
        out.push((body_id_wire(*body), object));
    }
    out
}

fn assert_same_triangles(object: &Object, blob: &[u8]) {
    let mesh = MeshView::decode(blob, Default::default()).unwrap();
    assert_eq!(
        object.triangles.len(),
        mesh.header().triangle_count as usize
    );
    let mut face_of = vec![0; object.triangles.len()];
    for face in 0..mesh.header().face_count as usize {
        let range = mesh.face_range(face).unwrap();
        face_of[range.first as usize..(range.first + range.count) as usize].fill(face);
    }
    for (index, corners) in object.triangles.iter().enumerate() {
        let source = mesh.triangle(index).unwrap();
        let source = source.map(|vertex| mesh.position(vertex as usize).unwrap());
        assert_eq!(corners.map(|vertex| object.vertices[vertex]), source);
        // Alpha 0 is MESH1's "unset".
        let imported = mesh.face_color(face_of[index]).filter(|rgba| rgba[3] != 0);
        let imported = imported.map(|[r, g, b, a]| format!("#{r:02X}{g:02X}{b:02X}{a:02X}"));
        assert_eq!(object.colors[index], imported);
    }
}

async fn exact_volume(h: &Harness, body: &str) -> f64 {
    let mass = api::query_mass_properties(&h.state, body.into(), None).await;
    mass.unwrap().volume
}

#[tokio::test(flavor = "multi_thread")]
async fn a_two_body_document_exports_two_closed_boxes() {
    let area = tempfile::tempdir().unwrap();
    let h = started(&area.path().join("host")).await;
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/colored_boxes.step");
    let source = source.to_string_lossy().into_owned();
    api::import_step(&h.state, h.host.clone(), source)
        .await
        .unwrap();
    let imported = h.projection().await;
    h.settled(&imported).await;
    let objects = exported(&h, area.path()).await;
    assert_eq!(objects.len(), 2);
    let mut volumes = Vec::new();
    for (body, object) in &objects {
        assert_eq!((object.vertices.len(), object.triangles.len()), (8, 12));
        let exact = exact_volume(&h, body).await;
        assert!((volume(object) - exact).abs() <= exact * PLANAR_RELATIVE);
        volumes.push(exact.round());
    }
    volumes.sort_by(f64::total_cmp);
    assert_eq!(volumes, [1000.0, 24000.0]);
    let colored = |object: &Object| object.colors.iter().any(Option::is_some);
    assert!(
        objects.iter().any(|(_, object)| colored(object)),
        "the fixture's face colours reach the file"
    );
    h.close().await;
}

/// 60 x 40 x 4 mm with a 6 mm through hole and a cylindrical boss.
#[tokio::test(flavor = "multi_thread")]
async fn a_plate_with_a_through_hole_is_closed() {
    let area = tempfile::tempdir().unwrap();
    let h = started(&area.path().join("host")).await;
    let document = area.path().join("plate.onecad");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qa_plate_hole.onecad");
    std::fs::copy(fixture, &document).unwrap();
    let path = document.to_string_lossy().into_owned();
    api::open_document(&h.state, h.host.clone(), path, None)
        .await
        .unwrap();
    let opened = h.projection().await;
    h.settled(&opened).await;
    let objects = exported(&h, area.path()).await;
    assert_eq!(objects.len(), 1);
    let (body, object) = &objects[0];
    let (exact, mesh) = (exact_volume(&h, body).await, volume(object));
    // A facet leaves its surface by at most one chord, so the volume differs by at
    // most the curved area times that. The whole area bounds the curved area.
    let mass = api::query_mass_properties(&h.state, body.clone(), None).await;
    let bound = mass.unwrap().surface_area * FINE_CHORD_MM;
    assert!(
        mesh > 0.0 && (mesh - exact).abs() <= bound,
        "{mesh} {exact}"
    );
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cylinder_is_closed_across_its_seam() {
    const RADIUS: f64 = 10.0;
    const HEIGHT: f64 = 30.0;
    let area = tempfile::tempdir().unwrap();
    let h = started(&area.path().join("host")).await;
    api::new_document(&h.state, h.host.clone()).await.unwrap();
    let ready = std::time::Duration::from_secs(15);
    assert!(h.state.live_worker().unwrap().wait_ready(ready).await);
    let commands = cylinder(0x3391_0000, RADIUS, HEIGHT);
    let applied = api::apply_operation(&h.state, h.host.clone(), commands, None)
        .await
        .unwrap();
    h.settled(&applied.projection).await;

    let objects = exported(&h, area.path()).await;
    assert_eq!(objects.len(), 1);
    let object = &objects[0].1;
    let (exact, mesh) = (PI * RADIUS * RADIUS * HEIGHT, volume(object));
    // Inscribed facets: never more than the cylinder, less by the wall's chord.
    let bound = 2.0 * PI * RADIUS * HEIGHT * FINE_CHORD_MM;
    assert!(mesh < exact && exact - mesh <= bound, "{mesh} {exact}");
    // A closed genus-0 surface: V - E + F = 2 with E = 3F/2.
    assert_eq!(object.vertices.len() - object.triangles.len() / 2, 2);
    assert_eq!(object.default_color, None);
    h.close().await;
}

/// A rotated body keeps its own location through a union, so the two faces at a
/// shared edge compute the same point through different transforms: 0 on one face,
/// 1e-16 on the other. The solid is closed, and so must its mesh be.
#[tokio::test(flavor = "multi_thread")]
async fn a_rotated_body_joined_to_another_is_closed() {
    const DISC: u128 = 0x3391_1000;
    const POST: u128 = 0x3391_2000;
    let area = tempfile::tempdir().unwrap();
    let body = |base: u128| BodyId(Uuid::from_u128(base + 11));
    let record = |n: u128, name: &str, op| EditCommand::AddOperation {
        record: OperationRecord::new(RecordId(Uuid::from_u128(n)), 0, name, Operation::Known(op)),
        at_cursor: true,
    };
    for (angle, radius) in [(15.0, 2.4), (45.0, 1.1), (60.0, 2.4), (120.0, 3.0)] {
        let h = started(&area.path().join(format!("host-{angle}"))).await;
        api::new_document(&h.state, h.host.clone()).await.unwrap();
        let ready = std::time::Duration::from_secs(15);
        assert!(h.state.live_worker().unwrap().wait_ready(ready).await);
        let mut commands = cylinder(DISC, 10.0, 5.0);
        commands.extend(cylinder(POST, radius, 13.0));
        let turn = TransformBodyParams {
            targets: vec![body(POST)],
            translate: [0.0, 0.0, 0.0].map(Scalar::new),
            rotate: TransformRotation {
                center: Vec3::new_unchecked(0.0, 0.0, 0.0),
                axis: Vec3::new_unchecked(0.0, 0.0, 1.0),
                angle_deg: Scalar::new(angle),
            },
            copy: false,
            extra: Default::default(),
        };
        commands.push(record(
            0x3391_3000,
            "Turn",
            KnownOperation::TransformBody(turn),
        ));
        let union = BooleanParams::single(BooleanOp::Union, body(DISC), body(POST));
        commands.push(record(0x3391_3001, "Union", KnownOperation::Boolean(union)));
        let applied = api::apply_operation(&h.state, h.host.clone(), commands, None)
            .await
            .unwrap();
        h.settled(&applied.projection).await;
        let objects = exported(&h, area.path()).await;
        assert_eq!(objects.len(), 1, "{angle} degrees");
        let exact = exact_volume(&h, &objects[0].0).await;
        let mass = api::query_mass_properties(&h.state, objects[0].0.clone(), None).await;
        let bound = mass.unwrap().surface_area * FINE_CHORD_MM;
        assert!((volume(&objects[0].1) - exact).abs() <= bound, "{angle}");
        h.close().await;
    }
}

fn cylinder(base: u128, radius: f64, height: f64) -> Vec<EditCommand> {
    let id = |n: u128| Uuid::from_u128(base + n);
    let sketch_id = SketchId(id(1));
    let mut sketch = Sketch::on_world_plane(sketch_id, "Circle", WorldPlane::XY);
    let center = EntityId(id(2));
    let origin = Vec2::new_unchecked(0.0, 0.0);
    sketch
        .add_entity(SketchEntity::point(center, origin, false, false))
        .unwrap();
    sketch
        .add_entity(SketchEntity::circle(EntityId(id(3)), center, radius, false).unwrap())
        .unwrap();
    let (_, entities, constraints) = sketch_wire(&sketch);
    let profile = Operation::Known(KnownOperation::Sketch(SketchOpParams {
        sketch: sketch_id,
        plane: SketchPlaneRef {
            kind: PlaneKind::Xy,
            origin: Vec3::new_unchecked(0.0, 0.0, 0.0),
            x_axis: Vec3::new_unchecked(0.0, 1.0, 0.0),
            y_axis: Vec3::new_unchecked(-1.0, 0.0, 0.0),
            normal: Vec3::new_unchecked(0.0, 0.0, 1.0),
            extra: Default::default(),
        },
        entities: entities.as_array().unwrap().clone(),
        constraints: constraints.as_array().unwrap().clone(),
        host_face: None,
        extra: Default::default(),
    }));
    let extrude = Operation::Known(KnownOperation::Extrude(ExtrudeParams {
        profile: Some(SketchRegionRef {
            sketch: sketch_id,
            region: RegionId::new(""), // first region
            region_identity_version: None,
            region_anchor: None,
            extra: Default::default(),
        }),
        distance: Scalar::new(height),
        draft_angle_deg: Scalar::new(0.0),
        mode: ExtrudeMode::Blind,
        boolean_mode: BooleanMode::NewBody,
        target_body: None,
        target_face: None,
        two_directions: false,
        mode2: ExtrudeMode::Blind,
        distance2: Scalar::new(0.0),
        target_face2: None,
        extra: Default::default(),
    }));
    [(10, "Sketch", profile), (11, "Extrude", extrude)]
        .map(|(n, name, operation)| EditCommand::AddOperation {
            record: OperationRecord::new(RecordId(id(n)), 0, name, operation),
            at_cursor: true,
        })
        .into()
}
