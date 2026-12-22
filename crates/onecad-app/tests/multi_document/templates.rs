//! ONECAD-445: every copy made from a template is its own document.

use super::*;
use onecad_app::library::{new_from_template, save_as_template};
use onecad_core::io::recovery::{autosave_path, marker_path, SessionMarker};

/// `save_as_template` freezes into one scratch directory per process.
static SAVING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const TEMPLATE: &str = "acme.starter";

fn template_file(root: &Path) -> PathBuf {
    let entry = onecad_library::template::get(&root.join("data/library"), TEMPLATE);
    entry.expect("saved template").document_path
}

async fn document_id(state: &AppState) -> onecad_core::ids::DocumentId {
    state.runtime.lock().await.as_ref().unwrap().document_uuid()
}

/// The template is saved from a document that stays open, and two copies open beside
/// it: four identities are asked for, so none may be shared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_of_one_template_are_separate_documents() {
    let area = tempfile::tempdir().unwrap();
    let root = area.path();
    let services = Arc::new(ProcessServices::new());
    let (source, source_ctx) = pending_host(&services, root);
    api::new_document(&source, source_ctx.clone())
        .await
        .unwrap();
    api::upsert_variable(&source, source_ctx.clone(), "Depth".into(), 8.0)
        .await
        .unwrap();
    let saving = SAVING.lock().await;
    save_as_template(
        source_ctx.clone(),
        &source,
        TEMPLATE.into(),
        "Starter".into(),
        None,
        None,
    )
    .await
    .unwrap();
    drop(saving);
    let file = template_file(root);
    let bytes = std::fs::read(&file).unwrap();

    let (a, a_ctx) = pending_host(&services, root);
    let (b, b_ctx) = pending_host(&services, root);
    for (state, ctx) in [(&a, &a_ctx), (&b, &b_ctx)] {
        new_from_template(ctx.clone(), state, TEMPLATE.into())
            .await
            .expect("a copy opens beside every other document");
    }
    let ids = [
        document_id(&source).await,
        document_id(&a).await,
        document_id(&b).await,
    ];
    assert!(ids[0] != ids[1] && ids[0] != ids[2] && ids[1] != ids[2]);
    assert_eq!(services.reservations().open_documents(), 3);

    let data = root.join("data");
    for (state, id, depth) in [(&a, ids[1], 11.0), (&b, ids[2], 12.0)] {
        assert_eq!(
            services.reservations().document_owner(id),
            Some(state.host_id())
        );
        let ctx = if id == ids[1] { &a_ctx } else { &b_ctx };
        api::upsert_variable(state, ctx.clone(), "Depth".into(), depth)
            .await
            .unwrap();
        onecad_app::autosave::autosave_current(&state.runtime, &data, &state.persistence)
            .await
            .expect("an untitled copy autosaves");
    }
    for (state, id, depth) in [(&a, ids[1], 11.0), (&b, ids[2], 12.0)] {
        let marker: SessionMarker =
            serde_json::from_slice(&std::fs::read(marker_path(&data, id)).unwrap()).unwrap();
        let session = state
            .runtime
            .lock()
            .await
            .as_ref()
            .unwrap()
            .runtime_session();
        assert_eq!(marker.document_id, id);
        assert_eq!(marker.runtime_session, Some(session));
        assert_eq!(marker.opened_path, None, "a copy has no file yet");
        let loaded =
            onecad_core::io::container::ContainerReader::open(&autosave_path(&data, id)).unwrap();
        assert_eq!(loaded.document().id, id);
        let depths: Vec<f64> = loaded
            .document()
            .variables
            .iter()
            .map(|variable| variable.value.value)
            .collect();
        assert_eq!(depths, [depth], "each checkpoint holds its own copy");
    }
    assert_eq!(
        std::fs::read(&file).unwrap(),
        bytes,
        "the template is only read"
    );
    for (state, ctx) in [(&source, source_ctx), (&a, a_ctx), (&b, b_ctx)] {
        api::shutdown_host(state, ctx, None).await.unwrap();
    }
    assert_eq!(services.reservations().open_documents(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_template_that_fails_to_open_leaves_nothing_owned() {
    let area = tempfile::tempdir().unwrap();
    let root = area.path();
    let services = Arc::new(ProcessServices::new());
    onecad_library::template::save(
        &root.join("data/library"),
        onecad_library::template::NewTemplate {
            id: TEMPLATE.into(),
            name: "Broken".into(),
            description: None,
            document: b"not a container".to_vec(),
            preview_png: None,
        },
    )
    .unwrap();
    let (a, a_ctx) = pending_host(&services, root);
    assert!(new_from_template(a_ctx.clone(), &a, TEMPLATE.into())
        .await
        .is_err());
    assert!(a.runtime.lock().await.is_none());
    assert_eq!(services.reservations().open_documents(), 0);

    // Neither does a sound template refused at the document cap or by a closed host.
    let (author, author_ctx) = pending_host(&services, root);
    api::new_document(&author, author_ctx.clone())
        .await
        .unwrap();
    let saving = SAVING.lock().await;
    save_as_template(
        author_ctx.clone(),
        &author,
        "acme.sound".into(),
        "Sound".into(),
        None,
        None,
    )
    .await
    .unwrap();
    drop(saving);
    api::shutdown_host(&author, author_ctx, None).await.unwrap();
    let mut held = Vec::new();
    for _ in 0..MAX_OPEN_DOCUMENTS {
        let host = pending_host(&services, root);
        api::new_document(&host.0, host.1.clone()).await.unwrap();
        held.push(host);
    }
    assert!(new_from_template(a_ctx.clone(), &a, "acme.sound".into())
        .await
        .is_err());
    assert_eq!(services.reservations().open_documents(), MAX_OPEN_DOCUMENTS);
    for (state, ctx) in held {
        api::shutdown_host(&state, ctx, None).await.unwrap();
    }
    api::shutdown_host(&a, a_ctx.clone(), None).await.unwrap();
    assert!(new_from_template(a_ctx, &a, "acme.sound".into())
        .await
        .is_err());
    assert_eq!(services.reservations().open_documents(), 0);
}
