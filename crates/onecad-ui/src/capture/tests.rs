//! Committed captures with the production worker; only CPU preparation, so no GPU is needed.
use super::*;
use crate::{
    bridge::{BackendEvent, EventMailbox, Shared},
    budget::Kind,
};
use onecad_app::{
    host::{AppEvent, DialogPort, EventSink, FileDialog, HostContext, HostPaths},
    state::AppState,
};
use onecad_core::{
    document::{
        Document,
        component::{
            ComponentDef, ComponentDefId, Occurrence, OccurrenceId, Quat, RigidTransform, Vec3d,
        },
    },
    edit::{AssemblyEdit, EditCommand},
    ids::DocumentId,
    io::container::{ContainerCaches, ContainerReader, ContainerWriter, SaveMeta},
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::Duration,
};

const DEFINITIONS: u128 = 3;

struct Host(Arc<EventMailbox>);
impl EventSink for Host {
    fn emit(&self, event: AppEvent) -> Result<(), String> {
        match event {
            AppEvent::ProjectionUpdated(projection) => self
                .0
                .observe_projection(&projection.runtime_session, projection.revision),
            AppEvent::RegenFinished(report) => self.0.emit(BackendEvent::Regen(report))?,
            _ => {}
        }
        Ok(())
    }
}
#[async_trait::async_trait]
impl DialogPort for Host {
    async fn pick(&self, _: FileDialog) -> Vec<String> {
        Vec::new()
    }
}

fn worker_available() -> bool {
    let available = onecad_app::worker::resolve_worker_path().is_some();
    assert!(
        available || std::env::var("ONECAD_REQUIRE_WORKER").as_deref() != Ok("1"),
        "ONECAD_REQUIRE_WORKER=1 but no real worker is available"
    );
    if !available {
        eprintln!("SKIP committed capture: build the worker or set ONECAD_WORKER_PATH");
    }
    available
}

/// Whether this is the test's own process. If not, runs the test in one: there is room for
/// one component worker per process, and concurrent assembly tests are refused a second.
fn in_own_process(test: &str) -> bool {
    const CHILD: &str = "ONECAD_CAPTURE_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        return true;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    // A filter that matches nothing succeeds too.
    let ran = output.status.success() && stdout.contains("test result: ok. 1 passed");
    assert!(ran, "{}: {stdout}{stderr}", output.status);
    false
}

fn plate() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../onecad-app/tests/fixtures/qa_plate_hole.onecad")
}

/// The plate as the root model and as separate definitions that occur twice each.
fn assembly(path: &Path) {
    let source = ContainerReader::open(&plate()).unwrap();
    let source = source.document();
    let mut document = Document::new(DocumentId(uuid::Uuid::from_u128(0x102)));
    document.variables = source.variables.clone();
    document.sketches = source.sketches.clone();
    document.sketch_visibility = source.sketch_visibility.clone();
    document.datum_planes = source.datum_planes.clone();
    document.timeline = source.timeline.clone();
    document.bodies = source.bodies.clone();
    for d in 0..DEFINITIONS {
        let definition = ComponentDefId(uuid::Uuid::from_u128(0x1000 + d));
        let mut component = ComponentDef::new(definition, "Plate");
        component.variables = source.variables.clone();
        component.sketches = source.sketches.clone();
        component.sketch_visibility = source.sketch_visibility.clone();
        component.datum_planes = source.datum_planes.clone();
        component.timeline = source.timeline.clone();
        document.definitions.insert(definition, component);
        for n in 0..2u128 {
            let occurrence = Occurrence {
                id: OccurrenceId(uuid::Uuid::from_u128(0x2000 + 2 * d + n)),
                def: definition,
                parent: None,
                local: at(200.0 + n as f64 * 50.0, d as f64 * 50.0),
                grounded: false,
                name: format!("Plate {n}"),
            };
            document.assembly.occurrences.insert(occurrence).unwrap();
        }
    }
    let caches = ContainerCaches::none();
    ContainerWriter::save(path, &document, &caches, &SaveMeta::default()).unwrap();
}

fn at(x: f64, y: f64) -> RigidTransform {
    RigidTransform::new(Quat::IDENTITY, Vec3d::new(x, y, 0.0))
}

async fn open(root: &Path, document: &Path) -> Backend {
    let qa = ["--qa-root".into(), root.join("qa").into_os_string()];
    let paths = crate::qa::QaPaths::from_args(qa.into_iter()).unwrap();
    let events = Arc::new(EventMailbox::default());
    let host = HostContext {
        paths: HostPaths {
            app_data: Some(paths.data.clone()),
            app_config: Some(paths.config.clone()),
        },
        events: Arc::new(Host(events.clone())),
        dialogs: Arc::new(Host(events.clone())),
    };
    let shared = Shared::new(
        egui::Context::default(),
        onecad_render::PreparationBudget::cpu_validation(),
    );
    let state = Arc::new(AppState::default());
    state.start(host.clone()).unwrap();
    api::new_document(&state, host.clone()).await.unwrap();
    assert!(state.readiness().wait_ready(Duration::from_secs(30)).await);
    let mut backend = Backend {
        state,
        host,
        paths,
        events,
        shared: Arc::new(shared),
        startup_opened: true,
        scene_revision: 0,
        previous_scene: None,
    };
    let path = document.to_string_lossy().into_owned();
    api::open_assembly_document(&backend.state, backend.host.clone(), path, None)
        .await
        .unwrap();
    regenerated(&mut backend).await;
    backend
}

async fn regenerated(backend: &mut Backend) {
    let head = api::get_projection(&backend.state).await.unwrap();
    let ended = crate::services::wait_regen(backend, &head.runtime_session, head.revision).await;
    assert_eq!(ended.unwrap().outcome, "published");
}

async fn close(backend: Backend) {
    api::close_document(&backend.state, backend.host.clone())
        .await
        .unwrap();
    backend.state.retire_all();
}

fn admissions(backend: &Backend, kind: Kind) -> BTreeSet<u64> {
    let portions = backend.shared.host_budget.snapshot().portions;
    portions
        .iter()
        .filter(|portion| portion.kind == kind)
        .map(|portion| portion.id)
        .collect()
}

fn cpu_bytes(display: &Display) -> u64 {
    let prepared = display.prepared.lock().unwrap();
    prepared.as_ref().unwrap().cpu_bytes()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_an_occurrence_reuses_every_checked_indexed_and_packed_geometry() {
    const NAME: &str =
        "capture::tests::moving_an_occurrence_reuses_every_checked_indexed_and_packed_geometry";
    if !worker_available() || !in_own_process(NAME) {
        return;
    }
    let area = tempfile::tempdir().unwrap();
    let path = area.path().join("assembly.onecad");
    assembly(&path);
    let mut backend = open(area.path(), &path).await;
    let before = load_display(&mut backend).await.unwrap();
    let kinds = [Kind::DisplayGeometry, Kind::PreparedGeometry];
    let admitted = kinds.map(|kind| admissions(&backend, kind));
    assert_eq!(before.scene.bodies().len() as u128, 1 + 2 * DEFINITIONS);

    let session = before.context.runtime_session.clone();
    let edit = AssemblyEdit::SetPose {
        occurrence: OccurrenceId(uuid::Uuid::from_u128(0x2001)),
        pose: at(300.0, 0.0),
    };
    api::apply_assembly_edit(&backend.state, &session, edit)
        .await
        .unwrap();
    let after = load_display(&mut backend).await.unwrap();
    let mut moved = 0;
    for (new, old) in after.scene.bodies().iter().zip(before.scene.bodies()) {
        assert_eq!(new.body_id(), old.body_id());
        assert_eq!(new.source_body_id(), old.source_body_id());
        assert_eq!(new.occurrence_path(), old.occurrence_path());
        assert_eq!(new.bytes(), old.bytes());
        assert!(
            before
                .scene
                .bodies()
                .iter()
                .any(|old| old.shares_geometry(new))
        );
        assert!(new.has_pick_index());
        moved += usize::from(new.model() != old.model());
    }
    assert_eq!(after.scene.bodies().len(), before.scene.bodies().len());
    assert_eq!(moved, 1);
    // Nothing was admitted for the reload: neither checked nor packed geometry.
    for (kind, admitted) in kinds.into_iter().zip(&admitted) {
        assert!(admissions(&backend, kind).is_subset(admitted), "{kind:?}");
    }
    drop((before, after));
    close(backend).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_edit_is_displayed_when_only_one_generation_of_geometry_fits() {
    if !worker_available() {
        return;
    }
    let area = tempfile::tempdir().unwrap();
    let path = area.path().join("plate.onecad");
    std::fs::copy(plate(), &path).unwrap();
    let mut backend = open(area.path(), &path).await;
    let before = load_display(&mut backend).await.unwrap();
    let limit = cpu_bytes(&before);
    let limits = &backend.shared.test_cpu_preparation_limit;
    limits.store(limit, Ordering::Release);

    // Without its last feature the only body is new and smaller geometry.
    let last = before.projection.features.last().unwrap();
    let command = EditCommand::SetOperationSuppression {
        record: record_id(&last.id).unwrap(),
        suppressed: true,
        cascade: false,
    };
    api::apply_edit_command(&backend.state, backend.host.clone(), command)
        .await
        .unwrap();
    regenerated(&mut backend).await;
    let after = load_display(&mut backend).await.unwrap();
    let [old, new] = [&before, &after].map(|display| &display.scene.bodies()[0]);
    assert_eq!(old.body_id(), new.body_id());
    assert!(!new.shares_geometry(old));
    assert!(cpu_bytes(&after) <= limit);
    drop((before, after));
    close(backend).await;
}
