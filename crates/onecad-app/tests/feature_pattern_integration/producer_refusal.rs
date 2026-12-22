//! ONECAD-30: a producer-binding refusal keeps its cause and source context from
//! the real worker through the repair DTO, a save and a reopen.

use super::super::*;
use super::host_chain::{element_ref, hole_record, promote_kind, CHAMFER, HOLE, HOST_PATTERN};

use onecad_core::document::record::{ChamferParams, ShellParams};

const SHELL: u128 = 0xF210;

/// Shell reports no topology history, so every edge of the shelled body has no
/// recorded producer until a later feature creates it.
fn shell_record(body: BodyId, face: ElementId, at: Vec3) -> OperationRecord {
    OperationRecord::new(
        rid(SHELL),
        0,
        "Shell",
        Operation::Known(KnownOperation::Shell(ShellParams {
            thickness: Scalar::new(1.0),
            open_faces: vec![face.clone()],
            faces: vec![element_ref(body, face, ElementKind::Face, at)],
            target_body: Some(body),
            extra: Default::default(),
        })),
    )
}

fn edge_chamfer_record(body: BodyId, edge: ElementId, at: Vec3) -> OperationRecord {
    OperationRecord::new(
        rid(CHAMFER),
        0,
        "Chamfer",
        Operation::Known(KnownOperation::Chamfer(ChamferParams {
            radius: Scalar::new(0.2),
            distance2: None,
            angle_deg: None,
            edge_ids: vec![edge.clone()],
            edges: vec![element_ref(body, edge, ElementKind::Edge, at)],
            reference_faces: Vec::new(),
            reference_face_refs: Vec::new(),
            chain_tangent_edges: false,
            tangent_closure_version: None,
            overflow: None,
            overflow_version: None,
            extra: Default::default(),
        })),
    )
}

fn hole_chamfer_pattern() -> OperationRecord {
    OperationRecord::new(
        rid(HOST_PATTERN),
        0,
        "FeaturePattern",
        Operation::Known(KnownOperation::FeaturePattern(FeaturePatternParams {
            source_record_ids: vec![rid(HOLE), rid(CHAMFER)],
            layout: FeaturePatternLayout::Linear {
                direction: Vec3::new_unchecked(0.0, 1.0, 0.0),
                spacing: Scalar::new(4.0),
            },
            count: 2,
            semantics_version: 1,
            extra: Default::default(),
        })),
    )
}

/// The document's one standing repair item, as it would be stored.
fn stored_repair(rt: &DocumentRuntime) -> serde_json::Value {
    let items = rt.repair_items();
    assert_eq!(items.len(), 1, "{items:?}");
    serde_json::to_value(&items[0]).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_origin_refusal_keeps_its_cause_and_source_through_reopen() {
    let Some(binary) = real_worker() else { return };
    let worker = spawn_worker(binary).await;
    let mut rt = runtime(&worker);
    let sketch_id = SketchId(Uuid::from_u128(SKETCH));
    let sketch = rectangle(sketch_id);
    add(&mut rt, sketch_record(&sketch));
    rt.apply(EditCommand::AddSketch { sketch }).unwrap();
    add(&mut rt, extrude_record(sketch_id, 10.0));
    let stock = regen(&mut rt).await;
    let host = body_of(EXTRUDE);
    let planar_at = |z: f64| {
        move |info: &onecad_app::dto::ElementInfoDto| {
            info.surface_type == 0 && (info.center[2] - z).abs() < 0.1
        }
    };
    let head = SnapshotId(stock.snapshot_id);
    let (bottom, bottom_at) =
        promote_kind(&mut rt, &worker, head, host, "face", planar_at(0.0)).await;
    add(&mut rt, shell_record(host, bottom, bottom_at));
    let shelled = regen(&mut rt).await;
    assert_clean(&rt, &shelled, &[rid(SHELL)]);

    let head = SnapshotId(shelled.snapshot_id);
    let (top, top_at) = promote_kind(&mut rt, &worker, head, host, "face", planar_at(10.0)).await;
    let (edge, edge_at) = promote_kind(&mut rt, &worker, head, host, "edge", |info| {
        info.center[1].abs() < 1e-6 && (info.center[2] - 10.0).abs() < 1e-6
    })
    .await;
    let hole_at = Vec3::new_unchecked(top_at.x, top_at.y - 2.0, top_at.z);
    add(&mut rt, hole_record(host, top, top_at, hole_at));
    add(&mut rt, edge_chamfer_record(host, edge, edge_at));
    let source = regen(&mut rt).await;
    assert_clean(&rt, &source, &[rid(HOLE), rid(CHAMFER)]);

    add(&mut rt, hole_chamfer_pattern());
    let halted = regen(&mut rt).await;
    assert_eq!(
        row_status(&rt, rid(HOST_PATTERN)),
        FeatureStatus::NeedsRepair
    );
    assert_eq!(halted.needs_repair.len(), 1, "{:?}", halted.needs_repair);
    let stored = stored_repair(&rt);
    let dto = serde_json::to_value(&halted.needs_repair[0]).unwrap();
    for item in [&dto, &stored] {
        assert_eq!(item["reason"], "unknown-origin", "{item}");
        assert_eq!(item["instance"], 1, "{item}");
        assert_eq!(item["sourceRecordId"], rid(CHAMFER).to_string(), "{item}");
        assert_eq!(item["inputIndex"], 0, "{item}");
    }

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("producer-refusal.onecad");
    rt.save(&path, save_meta()).unwrap();
    // Read before any regen, so this is the stored item and not a fresh refusal.
    assert_eq!(stored_repair(&open_runtime(&worker, &path)), stored);
    worker.shutdown().await;
}
