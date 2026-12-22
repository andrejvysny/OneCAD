//! ONECAD-391A failure lanes: a partial write, a refused publish or an abandoned
//! caller leaves the previous file intact and no staged file behind.
use super::*;
use crate::{
    dto::PrismProfileAnswerDto,
    export::{GeometryExporter, StepExportAttributes},
    host::HostPaths,
    worker::{BakedGeometry, PendingBackend},
};
use onecad_core::regen::EngineError;
use std::sync::Arc;
use tokio::sync::Notify;

const OLD: &[u8] = b"previous export";

/// Writes half a file, then fails; or waits there until it is released.
#[derive(Default)]
struct PartialExporter {
    block: bool,
    started: Notify,
    release: Notify,
    finished: Notify,
}

impl PartialExporter {
    async fn write(&self, path: &str) -> Result<(), EngineError> {
        std::fs::write(path, b"half a fi").unwrap();
        if !self.block {
            return Err(EngineError::Crashed {
                message: "injected after partial output".into(),
            });
        }
        self.started.notify_one();
        self.release.notified().await;
        // A sidecar opens the path itself, so it can recreate a removed file.
        std::fs::write(path, b"a whole file").unwrap();
        self.finished.notify_one();
        Ok(())
    }
}

#[async_trait::async_trait]
impl GeometryExporter for PartialExporter {
    async fn export_step(
        &self,
        path: &str,
        _: &[BodyId],
        _: &str,
        _: &StepExportAttributes,
        _: Option<SnapshotId>,
    ) -> Result<(), EngineError> {
        self.write(path).await
    }
    async fn export_stl(
        &self,
        path: &str,
        _: &[BodyId],
        _: bool,
        _: &str,
        _: Option<SnapshotId>,
    ) -> Result<(), EngineError> {
        self.write(path).await
    }
    async fn export_obj(
        &self,
        path: &str,
        _: &[BodyId],
        _: &str,
        _: Option<SnapshotId>,
    ) -> Result<(), EngineError> {
        self.write(path).await
    }
    async fn export_geometry(
        &self,
        _: &str,
        _: &[BodyId],
        _: &str,
        _: bool,
        _: Option<SnapshotId>,
    ) -> Result<BakedGeometry, EngineError> {
        unreachable!("not a file export")
    }
    async fn extract_prism_profile(
        &self,
        _: SnapshotId,
        _: BodyId,
        _: Option<&str>,
        _: Option<[f64; 3]>,
    ) -> Result<PrismProfileAnswerDto, EngineError> {
        unreachable!("not a file export")
    }
}

fn host(root: &Path) -> HostContext {
    HostContext {
        paths: HostPaths {
            app_data: Some(root.join("data")),
            app_config: Some(root.join("config")),
        },
        events: Arc::new(recovery_identity_tests::Quiet),
        dialogs: Arc::new(recovery_identity_tests::Quiet),
    }
}

async fn with_exporter(root: &Path, exporter: Arc<PartialExporter>) -> (AppState, HostContext) {
    let state = AppState::new(Arc::new(move || {
        let backend = Arc::new(PendingBackend);
        (
            backend.clone(),
            backend.clone(),
            backend.clone(),
            exporter.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend.clone(),
            backend,
        )
    }));
    let host = host(root);
    new_document(&state, host.clone()).await.unwrap();
    (state, host)
}

async fn export(
    state: &AppState,
    host: &HostContext,
    format: &str,
    path: &Path,
) -> Result<Option<String>, ApiError> {
    let path = Some(path.to_string_lossy().into_owned());
    match format {
        "step" => export_step_file(state, host.clone(), path).await,
        "stl" => export_stl_file(state, host.clone(), path).await,
        "obj" => export_obj_file(state, host.clone(), path).await,
        _ => export_3mf_file(state, host.clone(), path).await,
    }
}

/// A directory of its own, so a leftover staged file is visible.
fn occupied(root: &Path, format: &str) -> PathBuf {
    let directory = root.join(format!("{format} out"));
    std::fs::create_dir(&directory).unwrap();
    let target = directory.join(format!("old.{format}"));
    std::fs::write(&target, OLD).unwrap();
    target
}

fn assert_untouched(target: &Path, what: &str) {
    assert_eq!(std::fs::read(target).unwrap(), OLD, "{what}: old bytes");
    let entries = std::fs::read_dir(target.parent().unwrap()).unwrap().count();
    assert_eq!(entries, 1, "{what}: temporary left behind");
}

#[tokio::test]
async fn a_failed_worker_write_keeps_the_previous_file() {
    let area = tempfile::tempdir().unwrap();
    let (state, host) = with_exporter(area.path(), Arc::default()).await;
    let before = get_projection(&state).await.unwrap();
    for format in ["step", "stl", "obj"] {
        let target = occupied(area.path(), format);
        let failed = export(&state, &host, format, &target).await;
        assert!(
            matches!(failed, Err(ApiError::Worker(ref m)) if m.contains("injected")),
            "{format}: {failed:?}"
        );
        assert_untouched(&target, format);
    }
    assert_eq!(get_projection(&state).await.unwrap(), before);
}

#[tokio::test]
async fn an_abandoned_export_publishes_nothing() {
    let area = tempfile::tempdir().unwrap();
    for format in ["step", "stl", "obj"] {
        let exporter = Arc::new(PartialExporter {
            block: true,
            ..Default::default()
        });
        let (state, host) = with_exporter(&area.path().join(format), exporter.clone()).await;
        let target = occupied(area.path(), format);
        let caller = {
            let target = target.clone();
            tokio::spawn(async move { export(&state, &host, format, &target).await })
        };
        exporter.started.notified().await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        exporter.release.notify_one();
        // The worker still finishes its request; only then is the staged file gone.
        let done = std::time::Duration::from_secs(5);
        let finished = tokio::time::timeout(done, exporter.finished.notified()).await;
        assert!(finished.is_ok(), "{format}: worker write was dropped");
        for _ in 0..200 {
            if std::fs::read_dir(target.parent().unwrap()).unwrap().count() == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_untouched(&target, format);
    }
}

async fn published(state: &AppState) -> bool {
    let runtime = state.runtime.lock().await;
    let head = runtime.as_ref().and_then(|rt| rt.head_snapshot_id());
    head.is_some_and(|snapshot| snapshot.0 > 0)
}

/// The production worker writes a complete staged file for every format; the
/// failure comes between that and the rename.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_publish_keeps_the_previous_file_in_every_format() {
    if std::env::var_os("ONECAD_WORKER_PATH").is_none() {
        assert!(
            std::env::var("ONECAD_REQUIRE_WORKER").as_deref() != Ok("1"),
            "ONECAD_WORKER_PATH is required"
        );
        return;
    }
    let area = tempfile::tempdir().unwrap();
    let document = area.path().join("plate.onecad");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qa_plate_hole.onecad");
    std::fs::copy(fixture, &document).unwrap();
    let state = AppState::default();
    let host = host(area.path());
    state.start(host.clone()).unwrap();
    let path = document.to_string_lossy().into_owned();
    open_document(&state, host.clone(), path, None)
        .await
        .unwrap();
    let ready = std::time::Duration::from_secs(20);
    tokio::time::timeout(ready, async {
        while !published(&state).await {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the plate regenerates");
    let before = get_projection(&state).await.unwrap();
    for format in ["step", "stl", "obj", "3mf"] {
        let target = occupied(area.path(), format);
        crate::export_publish::test_hook::fail_next(&target);
        let failed = export(&state, &host, format, &target).await;
        assert!(
            matches!(failed, Err(ApiError::Io(ref m)) if m.contains("injected")),
            "{format}: {failed:?}"
        );
        assert_untouched(&target, format);
        export(&state, &host, format, &target).await.unwrap();
        assert!(std::fs::read(&target).unwrap() != OLD, "{format}: retry");
    }
    assert_eq!(get_projection(&state).await.unwrap(), before);
    close_document(&state, host).await.unwrap();
    state.retire_all();
}
