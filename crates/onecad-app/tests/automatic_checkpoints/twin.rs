//! Two documents under the same edits: `warm` runs the production regen driver and so
//! mints and restores checkpoints; `cold` replays every plan from step 0, which is what
//! the product did before ONECAD-374.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use onecad_app::document_runtime::{DocumentRuntime, RegenReport};
use onecad_app::dto::{DocumentProjection, PreviewResultDto};
use onecad_app::worker::manager::SupervisorConfig;
use onecad_app::worker::{
    resolve_worker_path, ElementQuery, MeshProvider, PreviewEngine, SolverEngine, WorkerManager,
    WorkerState,
};
use onecad_app::{regen_driver_with_emitter, RegenEmitter};
use onecad_core::document::record::OperationRecord;
use onecad_core::document::refs::{AnchorIntent, ElementKind};
use onecad_core::edit::{CommandOutcome, EditCommand, RegenHint};
use onecad_core::ids::{BodyId, ElementId, JobId, SnapshotId, TopoKey};
use onecad_core::io::container::SaveMeta;
use onecad_core::regen::{
    BindElementIdsRequest, CancelToken, ElementBinding, EngineError, GeometryEngine, Lod, Outcome,
    RegenDirective, RegenRequest,
};
use tokio::sync::{watch, Mutex};

use super::model;

pub fn real_worker() -> Option<PathBuf> {
    if let Some(path) = resolve_worker_path() {
        return Some(path);
    }
    assert!(
        std::env::var("ONECAD_REQUIRE_WORKER").as_deref() != Ok("1"),
        "ONECAD_REQUIRE_WORKER=1 but no worker binary resolved"
    );
    None
}

type Driven = std::pin::Pin<Box<dyn std::future::Future<Output = Outcome> + Send>>;

/// One document with its own worker.
pub struct Side {
    pub wm: WorkerManager,
    pub runtime: Arc<Mutex<Option<DocumentRuntime>>>,
    /// The production driver; `None` replays from step 0.
    driver: Option<Box<dyn Fn(RegenDirective) -> Driven + Send + Sync>>,
    settled: Arc<SyncMutex<Vec<String>>>,
    picked: BTreeMap<&'static str, (BodyId, ElementId)>,
    /// How many steps the last regen executed.
    pub replayed: usize,
}

/// What the user can tell apart in a finished regen.
fn terminal(report: &RegenReport) -> String {
    format!(
        "{} failed={:?} repair={:?} affected={:?} removed={:?}",
        report.outcome_str(),
        report.failed_steps,
        report.needs_repair,
        report.affected_bodies,
        report.removed,
    )
}

impl Side {
    pub async fn open(bin: &Path, checkpoints: bool) -> Self {
        Self::over(bin, checkpoints, DocumentRuntime::new_blank).await
    }

    /// Saves, and opens the file with a worker that never saw the document.
    async fn reopen(self, bin: &Path) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("part.onecad");
        self.with(|rt| rt.save(&path, save_meta()).unwrap()).await;
        self.wm.retire();
        let open = |engine, meshes, solver| {
            DocumentRuntime::open(&path, engine, meshes, solver).expect("reopens")
        };
        let checkpoints = self.driver.is_some();
        let mut reopened = Self::over(bin, checkpoints, open).await;
        reopened.picked = self.picked;
        reopened
    }

    async fn over(
        bin: &Path,
        checkpoints: bool,
        document: impl FnOnce(
            Arc<dyn GeometryEngine>,
            Arc<dyn MeshProvider>,
            Arc<dyn SolverEngine>,
        ) -> DocumentRuntime,
    ) -> Self {
        let wm = WorkerManager::spawn(SupervisorConfig::production(bin.to_path_buf()));
        assert!(
            wm.wait_ready(Duration::from_secs(30)).await,
            "worker startup"
        );
        let engine = Arc::new(wm.clone());
        let document = document(engine.clone(), engine.clone(), engine);
        let runtime = Arc::new(Mutex::new(Some(document)));
        let settled = Arc::new(SyncMutex::new(Vec::new()));
        let driver = checkpoints.then(|| {
            let sink = settled.clone();
            let emit: RegenEmitter =
                Arc::new(move |report: &RegenReport, _: &DocumentProjection| {
                    sink.lock().unwrap().push(terminal(report));
                });
            let tick = Arc::new(watch::channel(0u64).0);
            let driver = regen_driver_with_emitter(runtime.clone(), emit, tick);
            Box::new(move |directive| Box::pin(driver(directive)) as Driven) as Box<_>
        });
        Self {
            wm,
            runtime,
            driver,
            settled,
            picked: BTreeMap::new(),
            replayed: 0,
        }
    }

    pub async fn with<T>(&self, f: impl FnOnce(&mut DocumentRuntime) -> T) -> T {
        f(self.runtime.lock().await.as_mut().expect("document open"))
    }

    /// Runs one regen to its end, mint and re-bind included.
    pub async fn regen(&mut self, request: RegenRequest) -> Outcome {
        let cancel = CancelToken::new();
        let outcome = match &self.driver {
            Some(driver) => {
                driver(RegenDirective {
                    job_id: JobId(uuid::Uuid::nil()),
                    request,
                    cancel,
                    runtime_session: None,
                })
                .await
            }
            None => {
                let mut guard = self.runtime.lock().await;
                let rt = guard.as_mut().expect("document open");
                let report = rt.run_regen(request, cancel).await;
                self.settled.lock().unwrap().push(terminal(&report));
                if report.published() && rt.has_unbound_persisted_elements() {
                    rt.rebind_persisted_elements().await;
                }
                report.outcome
            }
        };
        self.replayed = match &outcome {
            Outcome::Published(head) => head.step_states.len(),
            _ => 0,
        };
        outcome
    }

    /// Applies `commands` as one undo step and runs the regen they ask for.
    pub async fn commit(&mut self, commands: Vec<EditCommand>) -> Outcome {
        let outcome = self
            .with(|rt| match <[EditCommand; 1]>::try_from(commands) {
                Ok([command]) => rt.apply(command),
                Err(commands) => rt.apply_transaction("edit", commands),
            })
            .await
            .expect("edit");
        self.regen(request_of(&outcome)).await
    }

    async fn preview(&self, record: OperationRecord) -> Result<PreviewResultDto, EngineError> {
        let head = self.with(|rt| rt.head_snapshot_id()).await;
        let id = record.record_id.to_string();
        self.wm
            .preview_op(record.op, id, None, head, Lod::Coarse)
            .await
    }

    /// Kills the worker and lets the document adopt the next one, as the restart hook does.
    pub async fn restart(&mut self) -> Outcome {
        let before = self.wm.epoch();
        self.wm.shutdown().await;
        for _ in 0..600 {
            if self.wm.epoch() > before && self.wm.state() == WorkerState::Ready {
                let epoch = self.wm.epoch();
                let owed = self.with(|rt| rt.on_worker_restart(epoch)).await;
                return self.regen(owed.expect("the new worker has no head")).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the worker did not come back");
    }

    /// Selects the face or edge of `body` centred at `at`, as a click does.
    pub async fn pick(&mut self, name: &'static str, body: BodyId, at: [f64; 3], point: [f64; 3]) {
        let kind = if name == "edge" { "e" } else { "f" };
        let snapshot = self
            .with(|rt| rt.head_snapshot_id())
            .await
            .expect("published");
        let mut found = None;
        for n in 1..=64 {
            let key = format!("{kind}:{n}");
            let element = self.wm.query_element_by_topo_key(snapshot, body, &key);
            let Some(info) = element.await.expect("query") else {
                break;
            };
            let off = info.center.iter().zip(at).map(|(a, b)| (a - b).abs());
            if off.fold(0.0, f64::max) < 1e-6 {
                found = Some(TopoKey::new(key));
                break;
            }
        }
        let key = found.unwrap_or_else(|| panic!("no {kind} centred at {at:?}"));
        let element = ElementId::new(format!("el_{:032x}", self.picked.len() + 1));
        self.promote_as(&element, snapshot, body, key, model::anchor(point))
            .await;
        self.picked.insert(name, (body, element));
    }

    /// Promotion mints a random id only for an element that has none, so binding one
    /// first gives both documents the same.
    async fn promote_as(
        &self,
        element: &ElementId,
        snapshot: SnapshotId,
        body: BodyId,
        key: TopoKey,
        anchor: AnchorIntent,
    ) {
        let binding = ElementBinding {
            import_source_identity: None,
            element_id: element.clone(),
            topo_key: key.clone(),
            body,
            kind: match key.as_str().starts_with('e') {
                true => ElementKind::Edge,
                false => ElementKind::Face,
            },
            anchor: Some(anchor.clone()),
        };
        let bindings = BindElementIdsRequest {
            snapshot_id: snapshot,
            bindings: vec![binding],
        };
        self.wm.bind_element_ids(bindings).await.expect("bound");
        let mut guard = self.runtime.lock().await;
        let rt = guard.as_mut().expect("document open");
        let picks = vec![(key, Some(anchor))];
        let promoted = rt.promote_selection(snapshot, body, picks).await;
        assert_eq!(promoted.expect("promoted")[0].element_id, element.as_str());
    }

    pub fn element(&self, name: &str) -> ElementId {
        self.picked[name].1.clone()
    }

    /// Everything a user, an export or a reopen could read, by name.
    async fn state(&mut self) -> BTreeMap<String, Vec<u8>> {
        let mut state = BTreeMap::new();
        let settled = std::mem::take(&mut *self.settled.lock().unwrap());
        state.insert("terminals".into(), format!("{settled:#?}").into_bytes());
        let (snapshot, bodies, projected, repair, saved) = self
            .with(|rt| {
                let projection = rt.projection();
                let snapshot = rt.head_snapshot_id();
                let bodies: Vec<String> = projection.bodies.keys().cloned().collect();
                let repair = format!("{:#?} {:#?}", rt.repair_items(), rt.document_notices());
                let projected = serde_json::to_string_pretty(&projection).unwrap();
                (snapshot, bodies, projected, repair, saved_entries(rt))
            })
            .await;
        let random = self.random_ids(&saved["document.json"]).await;
        let named = |text: String| {
            random
                .iter()
                .fold(text, |text, (id, name)| text.replace(id, name))
                .into_bytes()
        };
        state.insert("projection".into(), named(projected));
        state.insert("repair".into(), named(repair));
        for (name, bytes) in saved {
            let content = match String::from_utf8(bytes) {
                Ok(text) if name == "manifest.json" => named(without_digests(&text)),
                Ok(text) => named(text),
                Err(binary) => binary.into_bytes(),
            };
            state.insert(format!("saved {name}"), content);
        }
        for id in bodies {
            let body = BodyId(uuid::Uuid::parse_str(&id).unwrap());
            for lod in [Lod::Coarse, Lod::Fine] {
                let mut guard = self.runtime.lock().await;
                let mesh = guard.as_mut().unwrap().get_mesh(body, lod, None).await;
                let mesh = mesh.expect("a live body has a mesh");
                state.insert(format!("mesh {id} {lod:?}"), mesh.to_vec());
            }
        }
        for (name, (body, element)) in &self.picked {
            let Some(snapshot) = snapshot else { continue };
            let query = self.wm.query_element(snapshot, *body, element.as_str());
            let info = query.await.expect("query");
            state.insert(format!("element {name}"), named(format!("{info:#?}")));
        }
        state
    }

    async fn random_ids(&self, document: &[u8]) -> Vec<(String, String)> {
        let saved: serde_json::Value = serde_json::from_slice(document).unwrap();
        let text = |value: &serde_json::Value| value.as_str().unwrap().to_string();
        vec![
            (text(&saved["id"]), "<document>".into()),
            (text(&saved["rootDefinition"]["id"]), "<root>".into()),
            (
                self.with(|rt| rt.runtime_session()).await,
                "<session>".into(),
            ),
        ]
    }
}

/// Without the digests of the entries that hold the document id. Every entry is compared
/// on its own.
fn without_digests(manifest: &str) -> String {
    let lines = manifest.lines().filter(|line| !line.contains("\"sha256\""));
    lines.collect::<Vec<_>>().join("\n")
}

fn save_meta() -> SaveMeta {
    SaveMeta {
        app_version: "automatic-checkpoints-test".into(),
        occt_fingerprint: None,
        created: "2026-12-23T00:00:00Z".into(),
        modified: "2026-12-23T00:00:00Z".into(),
    }
}

fn saved_entries(rt: &mut DocumentRuntime) -> BTreeMap<String, Vec<u8>> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("part.onecad");
    rt.save(&path, save_meta()).unwrap();
    let mut archive = zip::ZipArchive::new(Cursor::new(std::fs::read(&path).unwrap())).unwrap();
    let mut entries = BTreeMap::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).unwrap();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        entries.insert(entry.name().to_string(), bytes);
    }
    entries
}

pub fn request_of(outcome: &CommandOutcome) -> RegenRequest {
    match outcome.regen {
        RegenHint::PreviewTo(step) => RegenRequest::ToStep(step),
        _ => RegenRequest::ToEnd {
            from: outcome.dirty.map_or(0, |dirty| dirty.from),
        },
    }
}

pub struct Twins {
    pub warm: Side,
    pub cold: Side,
}

impl Twins {
    pub async fn open(bin: &Path) -> Self {
        let (warm, cold) = tokio::join!(Side::open(bin, true), Side::open(bin, false));
        Self { warm, cold }
    }

    /// The same edit on both, then every readable result compared.
    pub async fn edit(&mut self, what: &str, commands: impl Fn(&Side) -> Vec<EditCommand>) {
        let (warm, cold) = (commands(&self.warm), commands(&self.cold));
        let outcomes = tokio::join!(self.warm.commit(warm), self.cold.commit(cold));
        self.compare(what, &outcomes).await;
    }

    /// How many steps the last edit executed on each side.
    pub fn ran(&self, what: &str, warm: usize, cold: usize) {
        assert_eq!(
            (self.warm.replayed, self.cold.replayed),
            (warm, cold),
            "{what}"
        );
    }

    pub async fn undo(&mut self, what: &str) {
        let warm = self.warm.with(|rt| rt.undo()).await;
        let cold = self.cold.with(|rt| rt.undo()).await;
        self.revert(what, warm.unwrap().regen, cold.unwrap().regen)
            .await;
    }

    pub async fn redo(&mut self, what: &str) {
        let warm = self.warm.with(|rt| rt.redo().unwrap()).await;
        let cold = self.cold.with(|rt| rt.redo().unwrap()).await;
        self.revert(what, warm.unwrap().regen, cold.unwrap().regen)
            .await;
    }

    async fn revert(&mut self, what: &str, warm: Option<RegenRequest>, cold: Option<RegenRequest>) {
        assert_eq!(warm, cold, "{what}");
        let request = warm.expect("the revert touches the timeline");
        let outcomes = tokio::join!(self.warm.regen(request), self.cold.regen(request));
        self.compare(what, &outcomes).await;
    }

    pub async fn restart(&mut self) {
        let outcomes = tokio::join!(self.warm.restart(), self.cold.restart());
        self.compare("worker restart", &outcomes).await;
    }

    pub async fn reopen(self, bin: &Path) -> Self {
        let (warm, cold) = tokio::join!(self.warm.reopen(bin), self.cold.reopen(bin));
        let mut twins = Self { warm, cold };
        let replay = RegenRequest::RevertToEnd { from: 0 };
        let outcomes = tokio::join!(twins.warm.regen(replay), twins.cold.regen(replay));
        twins.compare("reopen", &outcomes).await;
        twins
    }

    pub async fn pick(&mut self, name: &'static str, at: [f64; 3], point: [f64; 3]) {
        self.pick_on(model::PRISM, name, at, point).await;
    }

    pub async fn pick_on(&mut self, on: u128, name: &'static str, at: [f64; 3], point: [f64; 3]) {
        let body = model::body(on);
        self.warm.pick(name, body, at, point).await;
        self.cold.pick(name, body, at, point).await;
    }

    /// Previews `record` on both heads, as an open tool does. Whether both refused it.
    pub async fn preview_is_refused(&self, record: impl Fn(&Side) -> OperationRecord) -> bool {
        let warm = self.warm.preview(record(&self.warm)).await;
        let cold = self.cold.preview(record(&self.cold)).await;
        warm.is_err() && cold.is_err()
    }

    async fn compare(&mut self, what: &str, outcomes: &(Outcome, Outcome)) {
        let (Outcome::Published(warm), Outcome::Published(cold)) = outcomes else {
            panic!("{what}: {outcomes:?}");
        };
        assert_eq!(warm.step_index, cold.step_index, "{what}");
        assert_eq!(warm.stopped_reason, cold.stopped_reason, "{what}");
        assert_eq!(warm.signatures, cold.signatures, "{what}");
        assert_eq!(warm.diagnostics, cold.diagnostics, "{what}");
        assert_eq!(warm.diagnostics_by_step, cold.diagnostics_by_step, "{what}");
        let (warm, cold) = tokio::join!(self.warm.state(), self.cold.state());
        assert_eq!(
            warm.keys().collect::<Vec<_>>(),
            cold.keys().collect::<Vec<_>>(),
            "{what}"
        );
        for (name, warm) in &warm {
            assert!(!name.starts_with("saved checkpoints/"), "{what}: {name}");
            assert_same(what, name, warm, &cold[name]);
        }
    }

    pub async fn close(self) {
        self.warm.wm.retire();
        self.cold.wm.retire();
    }
}

/// Names the first differences instead of printing two whole meshes.
fn assert_same(what: &str, name: &str, warm: &[u8], cold: &[u8]) {
    if warm == cold {
        return;
    }
    let (warm, cold) = (String::from_utf8_lossy(warm), String::from_utf8_lossy(cold));
    let lines = warm.lines().zip(cold.lines()).enumerate();
    let different: Vec<String> = lines
        .filter(|(_, (warm, cold))| warm != cold)
        .take(12)
        .map(|(n, (warm, cold))| format!("  {n}: warm {warm:.200}\n  {n}: cold {cold:.200}"))
        .collect();
    panic!(
        "{what}: {name} differs from a replay\n{}",
        different.join("\n")
    );
}
