use super::*;
use onecad_app::{
    host::{AppEvent, DialogPort, EventSink, HostContext, HostPaths},
    state::AppState,
    worker::PendingBackend,
};
use std::sync::{Arc, Mutex};

#[test]
fn shared_recents_reject_an_old_menu_click_after_another_tab_reorders_files() {
    let runtime = crate::service_runtime::ServiceRuntime::start().unwrap();
    let first = runtime.recents.clone();
    let second = runtime.recents.clone();
    let entry = |path: &str| onecad_app::dto::RecentProjectDto {
        id: path.into(),
        name: "Plate".into(),
        path: path.into(),
        modified_at: String::new(),
        thumbnail: None,
        has_recovery: false,
    };
    first.refresh(|| vec![entry("a/Plate.onecad")]);
    let menu = first.snapshot();
    second.refresh(|| {
        assert_eq!(first.snapshot().entries, menu.entries);
        vec![entry("b/Plate.onecad"), entry("a/Plate.onecad")]
    });
    let updated = first.snapshot();
    assert_eq!(updated.path_for_menu(menu.generation, 0), None);
    assert_eq!(
        updated.path_for_menu(updated.generation, 0),
        Some("b/Plate.onecad")
    );
    assert_eq!(
        updated.path_for_menu(updated.generation, 1),
        Some("a/Plate.onecad")
    );
    assert_eq!(updated.path_for_menu(updated.generation, 2), None);
    assert!(
        crate::service_runtime::ServiceRuntime::start()
            .unwrap()
            .recents
            .snapshot()
            .entries
            .is_empty()
    );
}

#[path = "desktop_document_tests.rs"]
mod desktop_tests;

struct Host {
    picks: Mutex<Vec<String>>,
}
impl EventSink for Host {
    fn emit(&self, _: AppEvent) -> Result<(), String> {
        Ok(())
    }
}
#[async_trait::async_trait]
impl DialogPort for Host {
    async fn pick(&self, _: FileDialog) -> Vec<String> {
        std::mem::take(&mut *self.picks.lock().unwrap())
    }
}

async fn test_document(root: &Path) -> (AppState, HostContext) {
    fs::create_dir(root.join("documents")).unwrap();
    let state = AppState::new(Arc::new(|| {
        let backend = Arc::new(PendingBackend);
        (
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend,
        )
    }));
    let ports = Arc::new(Host {
        picks: Mutex::new(Vec::new()),
    });
    let host = HostContext {
        paths: HostPaths {
            app_data: Some(root.join("data")),
            app_config: Some(root.join("config")),
        },
        events: ports.clone(),
        dialogs: ports,
    };
    api::new_document(&state, host.clone()).await.unwrap();
    (state, host)
}

fn pick(host: &mut HostContext, path: &Path) {
    host.dialogs = Arc::new(Host {
        picks: Mutex::new(vec![path.to_string_lossy().into_owned()]),
    });
}

#[test]
fn copied_open_never_overwrites_source_or_existing_qa_document() {
    let area = tempfile::tempdir().unwrap();
    let documents = area.path().join("documents");
    fs::create_dir(&documents).unwrap();
    let source = area.path().join("plate.onecad");
    fs::write(&source, b"source").unwrap();
    let first = copy_for_open(&documents, &source).unwrap();
    fs::write(&first, b"edited").unwrap();
    let second = copy_for_open(&documents, &source).unwrap();
    assert_ne!(first, second);
    assert_eq!(fs::read(&first).unwrap(), b"edited");
    assert_eq!(fs::read(&source).unwrap(), b"source");
    assert_eq!(copy_for_open(&documents, &first).unwrap(), first);
}

#[tokio::test]
async fn new_save_as_new_save_cannot_overwrite_previous_document() {
    let area = tempfile::tempdir().unwrap();
    let (state, mut host) = test_document(area.path()).await;
    let documents = area.path().join("documents");
    let first = documents.join("first.onecad");
    pick(&mut host, &first);
    assert!(matches!(
        save_to_qa(&state, host.clone(), &documents, false)
            .await
            .unwrap(),
        Outcome::Saved(_)
    ));
    let original = fs::read(&first).unwrap();
    api::new_document(&state, host.clone()).await.unwrap();
    assert!(
        state
            .runtime
            .lock()
            .await
            .as_ref()
            .unwrap()
            .path()
            .is_none()
    );
    assert!(matches!(
        save_to_qa(&state, host.clone(), &documents, false)
            .await
            .unwrap(),
        Outcome::Cancelled
    ));
    assert_eq!(fs::read(&first).unwrap(), original);
    let second = documents.join("second.onecad");
    pick(&mut host, &second);
    save_to_qa(&state, host.clone(), &documents, false)
        .await
        .unwrap();
    assert_ne!(fs::read(&second).unwrap(), original);
    api::open_document(&state, host, first.to_string_lossy().into_owned(), None)
        .await
        .unwrap();
    assert_eq!(
        state.runtime.lock().await.as_ref().unwrap().path(),
        Some(first.as_path())
    );
}

#[tokio::test]
async fn cancelled_and_failed_intents_preserve_runtime() {
    let area = tempfile::tempdir().unwrap();
    let (state, mut host) = test_document(area.path()).await;
    let documents = area.path().join("documents");
    let before = api::get_projection(&state).await.unwrap();
    assert!(api::open_file_dialog(host.clone()).await.unwrap().is_none());
    assert!(
        api::import_file_dialog(host.clone())
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        save_to_qa(&state, host.clone(), &documents, true)
            .await
            .unwrap(),
        Outcome::Cancelled
    ));
    let corrupt = area.path().join("corrupt.onecad");
    fs::write(&corrupt, b"not a container").unwrap();
    assert!(
        api::open_document(
            &state,
            host.clone(),
            corrupt.to_string_lossy().into_owned(),
            None
        )
        .await
        .is_err()
    );
    let outside = area.path().join("outside.onecad");
    pick(&mut host, &outside);
    assert!(save_to_qa(&state, host, &documents, true).await.is_err());
    assert!(!outside.exists());
    let after = api::get_projection(&state).await.unwrap();
    assert_eq!(before.runtime_session, after.runtime_session);
    assert_eq!(before.revision, after.revision);
}

#[cfg(unix)]
#[test]
fn save_export_reject_outside_directory_and_symlink_escapes() {
    let area = tempfile::tempdir().unwrap();
    let documents = area.path().join("documents");
    fs::create_dir(&documents).unwrap();
    assert!(confined_target(&documents, &area.path().join("outside.onecad")).is_err());
    let link = documents.join("linked.onecad");
    std::os::unix::fs::symlink(area.path().join("outside.onecad"), &link).unwrap();
    assert!(confined_target(&documents, &link).is_err());
    let directory_link = documents.join("escape");
    std::os::unix::fs::symlink(area.path(), &directory_link).unwrap();
    assert!(confined_target(&documents, &directory_link.join("outside.onecad")).is_err());
}

#[test]
fn export_format_cannot_overwrite_a_project() {
    for format in [
        ExportFormat::Step,
        ExportFormat::Stl,
        ExportFormat::Obj,
        ExportFormat::ThreeMf,
    ] {
        assert!(validate_export_extension(format, Path::new("saved.onecad")).is_err());
    }
    for (format, name) in [
        (ExportFormat::Step, "part.STP"),
        (ExportFormat::Stl, "part.stl"),
        (ExportFormat::Obj, "part.obj"),
        (ExportFormat::ThreeMf, "part.3mf"),
    ] {
        validate_export_extension(format, Path::new(name)).unwrap();
    }
}

#[test]
fn copied_open_rejects_oversized_source_before_creating_copy() {
    let area = tempfile::tempdir().unwrap();
    let documents = area.path().join("documents");
    fs::create_dir(&documents).unwrap();
    let source = area.path().join("large.onecad");
    fs::File::create(&source)
        .unwrap()
        .set_len(onecad_core::io::container::MAX_TOTAL_BYTES + 1)
        .unwrap();
    assert!(copy_for_open(&documents, &source).is_err());
    assert_eq!(fs::read_dir(&documents).unwrap().count(), 0);
}

#[tokio::test]
#[ignore = "requires freshly staged production worker; run with ONECAD_REQUIRE_WORKER=1 and ONECAD_WORKER_PATH"]
async fn real_worker_new_save_as_reopen_preserves_document_identity() {
    let area = tempfile::tempdir().unwrap();
    let (_, mut host) = test_document(area.path()).await;
    let state = AppState::default();
    state.start(host.clone()).unwrap();
    api::new_document(&state, host.clone()).await.unwrap();
    assert!(
        state
            .readiness()
            .wait_ready(std::time::Duration::from_secs(15))
            .await,
        "production worker handshake must succeed"
    );
    let before = api::get_projection(&state).await.unwrap();
    let documents = area.path().join("documents");
    let destination = documents.join("part.onecad");
    pick(&mut host, &destination);
    let outcome = save_to_qa(&state, host.clone(), &documents, false)
        .await
        .unwrap();
    assert!(matches!(outcome, Outcome::Saved(saved) if saved.clean));
    api::new_document(&state, host.clone()).await.unwrap();
    assert_ne!(
        api::get_projection(&state).await.unwrap().document_id,
        before.document_id
    );
    api::open_document(
        &state,
        host.clone(),
        destination.to_string_lossy().into_owned(),
        None,
    )
    .await
    .unwrap();
    assert!(
        state
            .readiness()
            .wait_ready(std::time::Duration::from_secs(15))
            .await,
        "reopened document worker must handshake"
    );
    let after = api::get_projection(&state).await.unwrap();
    assert_eq!(before.document_id, after.document_id);
    assert_eq!(before.features.len(), after.features.len());
    assert!(!after.dirty);
    api::close_document(&state, host).await.unwrap();
    state.retire_all();
}

#[tokio::test]
async fn discard_finalization_preserves_cancelled_or_failed_replacement() {
    let area = tempfile::tempdir().unwrap();
    let (state, host) = test_document(area.path()).await;
    api::upsert_variable(&state, host.clone(), "Depth".into(), 8.1234)
        .await
        .unwrap();
    let root = host.paths.app_data.as_ref().unwrap();
    onecad_app::autosave::autosave_current(&state.runtime, root, &state.persistence)
        .await
        .unwrap();
    let id = state.runtime.lock().await.as_ref().unwrap().document_uuid();
    let recovery = onecad_core::io::recovery::autosave_path(root, id);
    let before = fs::read(&recovery).unwrap();
    for result in [Ok(Outcome::Cancelled), Err("failed replacement".into())] {
        let ticket = api::prepare_replacement_discard(&state).await.unwrap();
        let _ = finish_discard(&state, host.clone(), Some(ticket), result).await;
        assert_eq!(fs::read(&recovery).unwrap(), before);
    }
    let ticket = api::prepare_replacement_discard(&state).await.unwrap();
    api::new_document(&state, host.clone()).await.unwrap();
    finish_discard(
        &state,
        host,
        Some(ticket),
        Ok(Outcome::Replaced { warning: None }),
    )
    .await
    .unwrap();
    assert!(!recovery.exists());
}

#[path = "document_io_tests.rs"]
mod document_io_tests;

#[path = "home_lifecycle_tests.rs"]
mod home_lifecycle_tests;
#[path = "regen_wait_tests.rs"]
mod regen_wait_tests;

#[tokio::test]
async fn ordinary_startup_and_recovery_fallback_leave_no_document_but_new_is_real() {
    let area = tempfile::tempdir().unwrap();
    let (state, host) = test_document(area.path()).await;
    api::close_document(&state, host.clone()).await.unwrap();
    let paths = crate::qa::QaPaths::from_args(
        ["--qa-root".into(), area.path().join("qa").into_os_string()].into_iter(),
    )
    .unwrap();
    for _ in 0..2 {
        assert!(
            !crate::services::open_requested_startup(&state, host.clone(), &paths)
                .await
                .unwrap()
        );
        assert!(state.runtime.lock().await.is_none());
        let absent = api::get_document_state(&state).await.unwrap();
        assert!(absent.runtime_session.is_empty());
        assert!(!absent.dirty);
    }
    api::new_document(&state, host.clone()).await.unwrap();
    let created = api::get_document_state(&state).await.unwrap();
    assert!(!created.runtime_session.is_empty());
    assert!(created.path.is_none());
    assert!(
        api::get_projection(&state)
            .await
            .unwrap()
            .features
            .is_empty()
    );
    assert!(api::open_file_dialog(host.clone()).await.unwrap().is_none());
    assert!(api::import_file_dialog(host).await.unwrap().is_none());
    assert_eq!(api::get_document_state(&state).await.unwrap(), created);
}

#[tokio::test]
async fn prepared_startup_path_opens_exact_saved_document() {
    let area = tempfile::tempdir().unwrap();
    let (state, host) = test_document(area.path()).await;
    let original = api::get_document_state(&state).await.unwrap();
    let saved = area.path().join("documents/prepared.onecad");
    api::save_document(
        &state,
        host.clone(),
        Some(saved.to_string_lossy().into_owned()),
        None,
    )
    .await
    .unwrap();
    api::close_document(&state, host.clone()).await.unwrap();
    let paths = crate::qa::QaPaths::from_args(
        [
            "--qa-root".into(),
            area.path().join("qa").into_os_string(),
            "--open".into(),
            saved.into_os_string(),
        ]
        .into_iter(),
    )
    .unwrap();
    assert!(
        crate::services::open_requested_startup(&state, host, &paths)
            .await
            .unwrap()
    );
    let opened = api::get_document_state(&state).await.unwrap();
    assert_eq!(opened.document_id, original.document_id);
    assert_ne!(opened.runtime_session, original.runtime_session);
    assert!(!opened.runtime_session.is_empty());
    assert_eq!(opened.path.as_deref(), paths.document.to_str());
}

#[test]
fn export_filename_preserves_document_name_and_sanitizes_paths() {
    for extension in ["step", "stl", "obj", "3mf"] {
        assert_eq!(
            export_filename("QA-plate-hole", extension),
            format!("QA-plate-hole.{extension}")
        );
        assert_eq!(
            export_filename("", extension),
            format!("Untitled.{extension}")
        );
        assert_eq!(
            export_filename("  ", extension),
            format!("Untitled.{extension}")
        );
    }
    assert_eq!(
        export_filename("../plate\\boss:part\n", "step"),
        ".._plate_boss_part.step"
    );
    assert_eq!(export_filename("装置 α", "3mf"), "装置 α.3mf");
}

#[tokio::test]
async fn export_dialog_uses_active_named_document_title() {
    let area = tempfile::tempdir().unwrap();
    let (state, host) = test_document(area.path()).await;
    let target = area.path().join("documents/QA-plate-hole.onecad");
    api::save_document(
        &state,
        host,
        Some(target.to_string_lossy().into_owned()),
        None,
    )
    .await
    .unwrap();
    for (label, extension) in [
        ("STEP", "step"),
        ("STL", "stl"),
        ("OBJ", "obj"),
        ("3MF", "3mf"),
    ] {
        let request = export_dialog(&state, label, extension).await;
        assert_eq!(
            request.suggested_filename.as_deref(),
            Some(format!("QA-plate-hole.{extension}").as_str())
        );
        assert!(request.save);
        assert_eq!(request.extensions, vec![extension]);
    }
}

#[test]
fn save_filename_uses_current_name_or_safe_title_with_one_extension() {
    assert_eq!(
        save_filename(Some(Path::new("/qa/Current.onecad")), "Old title"),
        "Current.onecad"
    );
    for (title, expected) in [
        (
            "QA-shell-connected-opening",
            "QA-shell-connected-opening.onecad",
        ),
        ("part.ONECAD.onecad", "part.onecad"),
        ("part.v2", "part.v2.onecad"),
        ("", "Untitled.onecad"),
        ("  ", "Untitled.onecad"),
        (".onecad", "Untitled.onecad"),
        ("装置 α", "装置 α.onecad"),
        ("../plate\\boss:part\n", ".._plate_boss_part.onecad"),
    ] {
        assert_eq!(save_filename(None, title), expected);
    }
}

#[derive(Default)]
struct SaveDialogRecorder(Mutex<Option<FileDialog>>);

#[async_trait::async_trait]
impl DialogPort for SaveDialogRecorder {
    async fn pick(&self, request: FileDialog) -> Vec<String> {
        *self.0.lock().unwrap() = Some(request);
        Vec::new()
    }
}

#[tokio::test]
async fn save_as_passes_active_filename_to_native_dialog_without_mutating_document() {
    let area = tempfile::tempdir().unwrap();
    let (state, mut host) = test_document(area.path()).await;
    let documents = area.path().join("documents");
    let recorder = Arc::new(SaveDialogRecorder::default());
    host.dialogs = recorder.clone();
    for filename in [None, Some("QA-shell-connected-opening.onecad")] {
        if let Some(filename) = filename {
            api::save_document(
                &state,
                host.clone(),
                Some(documents.join(filename).to_string_lossy().into_owned()),
                None,
            )
            .await
            .unwrap();
        }
        let before = api::get_document_state(&state).await.unwrap();
        assert!(matches!(
            save_to_qa(&state, host.clone(), &documents, true)
                .await
                .unwrap(),
            Outcome::Cancelled
        ));
        let request = recorder.0.lock().unwrap().take().unwrap();
        assert_eq!(
            request.suggested_filename.as_deref(),
            Some(filename.unwrap_or("Untitled.onecad"))
        );
        assert_eq!(request.extensions, vec!["onecad"]);
        assert!(request.save);
        assert!(!request.multiple);
        assert_eq!(api::get_document_state(&state).await.unwrap(), before);
    }
}

/// Refuses every file export with one diagnostic, as the 3MF adapter does.
struct Refusing;
#[async_trait::async_trait]
impl onecad_app::export::GeometryExporter for Refusing {
    async fn export_step(
        &self,
        _: &str,
        _: &[onecad_core::ids::BodyId],
        _: &str,
        _: &onecad_app::export::StepExportAttributes,
        _: Option<onecad_core::ids::SnapshotId>,
    ) -> Result<(), onecad_core::regen::EngineError> {
        Err(refusal())
    }
    async fn export_stl(
        &self,
        _: &str,
        _: &[onecad_core::ids::BodyId],
        _: bool,
        _: &str,
        _: Option<onecad_core::ids::SnapshotId>,
    ) -> Result<(), onecad_core::regen::EngineError> {
        Err(refusal())
    }
    async fn export_obj(
        &self,
        _: &str,
        _: &[onecad_core::ids::BodyId],
        _: &str,
        _: Option<onecad_core::ids::SnapshotId>,
    ) -> Result<(), onecad_core::regen::EngineError> {
        Err(refusal())
    }
    async fn export_geometry(
        &self,
        _: &str,
        _: &[onecad_core::ids::BodyId],
        _: &str,
        _: bool,
        _: Option<onecad_core::ids::SnapshotId>,
    ) -> Result<onecad_app::worker::BakedGeometry, onecad_core::regen::EngineError> {
        unreachable!("not a file export")
    }
    async fn extract_prism_profile(
        &self,
        _: onecad_core::ids::SnapshotId,
        _: onecad_core::ids::BodyId,
        _: Option<&str>,
        _: Option<[f64; 3]>,
    ) -> Result<onecad_app::dto::PrismProfileAnswerDto, onecad_core::regen::EngineError> {
        unreachable!("not a file export")
    }
}

fn refusal() -> onecad_core::regen::EngineError {
    onecad_core::regen::EngineError::OpFailed {
        code: onecad_core::regen::OpFailureCode::GeometryInvalid,
        recoverable: true,
        message: "raw engine text".into(),
        diagnostics: vec![onecad_core::regen::Diagnostic {
            severity: onecad_core::regen::Severity::Error,
            code: onecad_app::export_threemf::MESH_NOT_CLOSED.into(),
            message: "raw engine text".into(),
            stage: None,
            reason_code: None,
            evidence: None,
        }],
    }
}

/// ONECAD-391B: the export command shows the named reason, not the engine's text.
/// The 3MF mesh comes from the kernel, which publishes only closed solids, so the
/// refusal is injected through the exporter the other formats use.
#[tokio::test]
async fn a_refused_export_shows_its_presented_reason() {
    let area = tempfile::tempdir().unwrap();
    let state = AppState::new(Arc::new(|| {
        let backend = Arc::new(PendingBackend);
        (
            backend.clone(),
            backend.clone(),
            backend.clone(),
            Arc::new(Refusing),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend,
        )
    }));
    let ports = Arc::new(Host {
        picks: Mutex::new(Vec::new()),
    });
    let host = HostContext {
        paths: HostPaths {
            app_data: Some(area.path().join("data")),
            app_config: Some(area.path().join("config")),
        },
        events: ports.clone(),
        dialogs: ports,
    };
    api::new_document(&state, host.clone()).await.unwrap();
    for (format, name) in [
        (ExportFormat::Step, "part.step"),
        (ExportFormat::Stl, "part.stl"),
        (ExportFormat::Obj, "part.obj"),
    ] {
        let path = area.path().join(name);
        let shown = export_to(&state, host.clone(), format, &path).await;
        assert_eq!(
            shown.err().as_deref(),
            Some(
                "3MF export refused: \"a body\" is not a closed solid. Repair it, or export STEP."
            )
        );
        assert!(!path.exists());
    }
}
