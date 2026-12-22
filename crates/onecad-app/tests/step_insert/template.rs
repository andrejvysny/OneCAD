//! ONECAD-445: a template copy is a document of its own. Nothing stored — imported
//! body, its source identity, an authored reference — depends on the template's id.

use super::*;
use onecad_app::worker::ElementQuery;
use onecad_core::document::record::FilletParams;
use onecad_core::document::refs::{AnchorIntent, ElementKind, ElementRef, PrimaryRef};
use onecad_core::ids::{BodyId, ElementId, SnapshotId};
use onecad_core::math::Vec3;

const FILLET: u128 = 0x5F00;

fn body_id(key: &str) -> BodyId {
    BodyId(Uuid::parse_str(key).unwrap())
}

fn fillet(body: &str, edge: &str, at: Vec3, radius: f64) -> Operation {
    let edge = ElementId::new(edge);
    let reference = ElementRef {
        import_source_identity: None,
        primary: Some(PrimaryRef {
            body: body_id(body),
            element: edge.clone(),
            kind: ElementKind::Edge,
            extra: Default::default(),
        }),
        intent: None,
        anchor: Some(anchor(at)),
        extra: Default::default(),
    };
    Operation::Known(KnownOperation::Fillet(FilletParams {
        radius: Scalar::new(radius),
        edge_ids: vec![edge],
        edges: vec![reference],
        chain_tangent_edges: false,
        tangent_closure_version: None,
        overflow: None,
        overflow_version: None,
        extra: Default::default(),
    }))
}

fn anchor(at: Vec3) -> AnchorIntent {
    AnchorIntent {
        world_point: at,
        surface_uv: None,
        local_frame: None,
        adjacency_hint: None,
        extra: Default::default(),
    }
}

/// Imports the STEP boxes and fillets a picked edge of one; returns the settled
/// document and the edit that resizes the fillet.
async fn authored(h: &Harness, root: &Path) -> (DocumentProjection, EditCommand) {
    let source = fixture(root).to_string_lossy().into_owned();
    api::import_step(&h.state, h.host.clone(), source)
        .await
        .unwrap();
    let imported = h.settled(&h.projection().await).await;
    let body = imported.bodies.keys().next().unwrap().clone();
    let snapshot = h
        .state
        .runtime
        .lock()
        .await
        .as_ref()
        .unwrap()
        .head_snapshot_id();
    let SnapshotId(snapshot) = snapshot.unwrap();
    let worker = h.state.live_worker().unwrap();
    let id = body_id(&body);
    let edge = worker
        .query_element_by_topo_key(SnapshotId(snapshot), id, "e:1")
        .await
        .unwrap()
        .expect("first edge");
    let [x, y, z] = edge.center;
    let at = Vec3::new_unchecked(x, y, z);
    let promoted = api::promote_selection(
        &h.state,
        h.host.clone(),
        snapshot,
        format!("body_{body}"),
        vec![api::PickInput {
            topo_key: "e:1".into(),
            anchor: Some(anchor(at)),
        }],
        None,
    )
    .await
    .unwrap();
    let op = |radius| fillet(&body, &promoted[0].element_id, at, radius);
    let record = RecordId(Uuid::from_u128(FILLET));
    let added = h
        .apply(OperationRecord::new(record, 0, "Fillet", op(1.0)))
        .await;
    let resize = EditCommand::UpdateOperationParams {
        record,
        op: op(2.0),
    };
    (h.settled(&added).await, resize)
}

async fn shape(h: &Harness, projection: &DocumentProjection) -> Vec<(String, f64)> {
    let worker = h.state.live_worker().unwrap();
    let mut volumes = Vec::new();
    for body in projection.bodies.keys() {
        let id = body_id(body);
        let mass = worker
            .query_mass_properties(id, body.clone())
            .await
            .unwrap();
        volumes.push((body.clone(), mass.volume));
    }
    volumes
}

async fn assert_healthy(h: &Harness, expected: &[(String, f64)]) -> DocumentProjection {
    h.ready().await;
    let current = h.settled(&h.projection().await).await;
    let actual = shape(h, &current).await;
    assert_eq!(actual.len(), expected.len());
    for ((body, volume), (source, wanted)) in actual.iter().zip(expected) {
        assert_eq!(body, source, "body ids are document-local and survive");
        assert!(
            (volume - wanted).abs() < 1e-6,
            "{body}: {volume} != {wanted}"
        );
    }
    let guard = h.state.runtime.lock().await;
    assert!(guard.as_ref().unwrap().repair_items().is_empty());
    current
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_template_copy_with_an_import_and_a_reference_saves_reopens_and_regenerates() {
    if !worker_available() {
        return;
    }
    let area = tempfile::tempdir().unwrap();
    let root = area.path().join("host");
    let h = Harness::new(&root).await;
    let (source, resize) = authored(&h, area.path()).await;
    let volumes = shape(&h, &source).await;
    onecad_app::library::save_as_template(
        h.host.clone(),
        &h.state,
        "acme.boxes".into(),
        "Boxes".into(),
        None,
        None,
    )
    .await
    .unwrap();
    let template = root.join("data/library/templates/acme.boxes/template.onecad");
    let bytes = std::fs::read(&template).unwrap();
    h.close().await;

    let copy = Harness::new(&root).await;
    onecad_app::library::new_from_template(copy.host.clone(), &copy.state, "acme.boxes".into())
        .await
        .unwrap();
    let current = assert_healthy(&copy, &volumes).await;
    assert_ne!(current.document_id, source.document_id, "a new document");
    assert_eq!(history(&current), history(&source));
    let saved = area.path().join("copy.onecad");
    let target = saved.to_string_lossy().into_owned();
    api::save_document(&copy.state, copy.host.clone(), Some(target.clone()), None)
        .await
        .unwrap();
    copy.close().await;

    let reopened = Harness::new(&root).await;
    api::open_document(&reopened.state, reopened.host.clone(), target, None)
        .await
        .unwrap();
    let cold = assert_healthy(&reopened, &volumes).await;
    assert_eq!(
        cold.document_id, current.document_id,
        "the copy keeps its id"
    );
    let resized = api::apply_edit_command(&reopened.state, reopened.host.clone(), resize)
        .await
        .unwrap();
    let resized = reopened.settled(&resized).await;
    assert_ne!(
        shape(&reopened, &resized).await,
        volumes,
        "the reference still binds"
    );
    reopened.close().await;
    assert_eq!(
        std::fs::read(&template).unwrap(),
        bytes,
        "the template is untouched"
    );
}
