//! Preview preparation, without a worker: the meshes are committed renderer fixtures.
use super::*;
use onecad_app::dto::PreviewBodyDto;
use onecad_core::ids::{BodyId, RecordId, SnapshotId};

fn meshes() -> Vec<PreviewBodyDto> {
    ["sphere", "cylinder"]
        .map(|name| {
            let root = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/render/edge-policy/"
            );
            PreviewBodyDto {
                body_id: BodyId::new().to_string(),
                mesh: std::fs::read(format!("{root}{name}.mesh1")).unwrap(),
            }
        })
        .into()
}

fn tag() -> onecad_interaction::RequestTag {
    onecad_interaction::RequestTag {
        context: onecad_interaction::DocumentContext {
            document_id: "document".into(),
            runtime_session: "session".into(),
            revision: 1,
            snapshot_id: SnapshotId(1),
            scene: onecad_scene::SceneIdentity {
                session: 1,
                scene: 1,
            },
        },
        record_id: RecordId::new(),
        gesture: 1,
        sequence: 1,
    }
}

fn guards(shared: &Shared) -> (Arc<crate::budget::Lease>, Arc<crate::budget::Lease>) {
    let (source, preparation) = shared
        .host_budget
        .reserve_kind(
            crate::budget::PREVIEW_RESERVATION,
            crate::budget::Kind::Preview,
        )
        .unwrap()
        .split_kinds(
            crate::budget::PREVIEW_SOURCE_RESERVATION,
            crate::budget::Kind::PreviewSource,
            crate::budget::Kind::Preparation,
        )
        .unwrap();
    (Arc::new(source), Arc::new(preparation))
}

#[tokio::test]
async fn a_preview_packs_its_bodies_without_building_a_pick_index() {
    let shared = Arc::new(Shared::new(
        egui::Context::default(),
        onecad_render::PreparationBudget::cpu_validation(),
    ));
    shared
        .valid
        .store(true, std::sync::atomic::Ordering::Release);
    let backend = CandidateBackend {
        state: Arc::new(AppState::default()),
        shared: shared.clone(),
    };
    let sent = meshes();
    let (returned, prepared, scene) =
        prepare_meshes(&backend, 0, tag(), sent.clone(), guards(&shared))
            .await
            .unwrap();
    assert_eq!(returned, sent);
    assert_eq!(scene.bodies().len(), sent.len());
    for (body, mesh) in scene.bodies().iter().zip(&sent) {
        assert_eq!(body.bytes(), mesh.mesh);
        assert!(!body.has_pick_index());
    }
    // The index stays admitted, so the ledger and every refusal are what they were.
    let indexed = SceneSnapshot::new(
        scene.identity(),
        scene.bodies().to_vec(),
        SceneLimits::default(),
    )
    .unwrap();
    assert_eq!(scene.resident_bytes(), indexed.resident_bytes());
    let packed =
        onecad_render::PreparedScene::new(&indexed, shared.preparation_budget().unwrap()).unwrap();
    assert_eq!(prepared.body_count(), packed.body_count());
    assert_eq!(prepared.cpu_bytes(), packed.cpu_bytes());
}
