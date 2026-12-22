//! Shared application state for native and headless hosts.
//!
//! V1 = a single open document behind an async [`tokio::sync::Mutex`] — the
//! single-writer lock the [`DocumentRuntime`] and the regen driver share (plan
//! "DocumentSession single writer"). Commands and the scheduler's
//! [`RegenDriver`](onecad_core::regen::RegenDriver) both lock this one runtime, so
//! writes serialize deterministically.
//!
//! ## Backend factory (R-WP11)
//!
//! [`AppState::default`] builds a factory that spawns a real
//! [`WorkerManager`]-backed backend when the worker binary resolves
//! ([`crate::worker::resolve_worker_path`]), wiring its **restart hook** to bump the document's
//! epoch + enqueue a replay (SCHEMA §8 crash → restart + replay). When no binary
//! is present it falls back to [`PendingBackend`] so the app still boots. The
//! factory also produces the [`GeometryExporter`] (the same `WorkerManager` Arc) that
//! `export_step_file` drives, and spawns a **worker-status forwarder** that relays
//! [`WorkerLifecycle`] transitions to the webview as `worker-status` events.
//!
//! ## Worker slots: `warm` + `live`
//!
//! Two slots own every worker process the app ever spawns, and between them they
//! give each sidecar a bounded lifetime:
//!
//! * **`warm`** — a worker spawned at app start ([`AppState::prewarm`]) and again
//!   after a close, handshaking in the background while the user is still at the
//!   start screen. The factory **adopts** it at the next document open, so the open
//!   pays no cold start. An unusable (`Failed`/`Retired`) warm worker is retired and
//!   the factory cold-spawns instead — a corpse is never adopted.
//! * **`live`** — the OPEN document's worker. A new backend displaces it, and
//!   [`AppState::commit_backend`] retires it once the new document is really open.
//!   That is the fix for the process leak: before it, `WorkerManager::shutdown` had
//!   zero callers, so every new/open spawned a sidecar and orphaned the previous one
//!   for the lifetime of the app.
//!
//! Both are retired together on quit ([`AppState::retire_all`]).
//!
//! ### The swap is two-phase, and that is load-bearing
//!
//! `new_document` / `open_document` / `import_step` / `recover_document` all call
//! [`make_backend`](AppState::make_backend) **before** the work that can fail
//! (reading the container, probing a STEP file) and while the PREVIOUS document is
//! still the live one. So the swap only stages: `make_backend` installs the new
//! backend and holds the displaced one in [`DisplacedBackend`], and the caller then
//! reaches exactly one of
//!
//! * [`commit_backend`](AppState::commit_backend) — after `*guard = Some(rt)`: the
//!   old document is gone, retire its worker;
//! * [`rollback_backend`](AppState::rollback_backend) — on the error path: restore
//!   the previous backend *whole* (worker + all six side seams) and retire the one
//!   the failed open built.
//!
//! Retiring inside `make_backend` would kill a surviving document's worker every
//! time a user picked an unreadable file — and `importStep` explicitly keeps the
//! user on their current document when the probe fails.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use crate::host::{AppEvent, HostContext};
use tokio::sync::{watch, Mutex};

use onecad_core::ids::DocumentId;
use onecad_core::io::recovery::RecoveryOffer;
use onecad_core::regen::{GeometryEngine, RegenRequest, SchedulerHandle};

use crate::document_runtime::DocumentRuntime;
use crate::dto::WorkerStatusDto;
use crate::export::GeometryExporter;
use crate::process::{take_warm, HostId, ProcessServices, WorkerSlot};
use crate::worker::{
    CircuitControl, ElementQuery, FaceBoundaryProjection, MeshProvider, PendingBackend,
    PreviewEngine, SolverEngine, StepImport, WorkerBackend, WorkerLifecycle, WorkerManager,
    WorkerReadiness, WorkerRole, WorkerState,
};

/// Minimum gap between two blur-triggered autosave flushes
/// ([`AppState::claim_blur_flush`]). Short enough that leaving the app for a coffee
/// is always covered, long enough that alt-tab churn cannot turn a 16 MiB import
/// into a write storm.
const BLUR_FLUSH_THROTTLE: Duration = Duration::from_secs(5);

/// Bound on waiting for a closed host's worker process to be reaped. Retirement
/// force-kills after its own grace, so this only guards a wedged supervisor.
const WORKER_REAP_TIMEOUT: Duration = Duration::from_secs(10);

/// The geometry backend split into its three facets (the executor drives the
/// [`GeometryEngine`]; the mesh cache pulls bytes from the [`MeshProvider`]; the
/// sketch flow drives the [`SolverEngine`] lane, SCHEMA §7.4).
pub type BackendPair = (
    Arc<dyn GeometryEngine>,
    Arc<dyn MeshProvider>,
    Arc<dyn SolverEngine>,
);
pub type RuntimeBackend = (
    Arc<dyn GeometryEngine>,
    Arc<dyn MeshProvider>,
    Arc<dyn SolverEngine>,
    Arc<dyn ElementQuery>,
);

/// A backend bundle: the [`BackendPair`] facets plus the read-only side seams for
/// the same worker — [`GeometryExporter`] (`export_step_file`), [`ElementQuery`]
/// (`face_sketch_plane` / `element_info`), [`PreviewEngine`] (`preview_op`),
/// [`FaceBoundaryProjection`] (`add_sketch_on_face`), [`StepImport`]
/// (`import_step` / `insert_step`), [`CircuitControl`] (`clear_worker_circuit`)
/// and [`WorkerReadiness`] (the cold-worker regen-race gate). Same `WorkerManager`
/// Arc throughout.
pub type BackendBundle = (
    Arc<dyn GeometryEngine>,
    Arc<dyn MeshProvider>,
    Arc<dyn SolverEngine>,
    Arc<dyn GeometryExporter>,
    Arc<dyn ElementQuery>,
    Arc<dyn PreviewEngine>,
    Arc<dyn FaceBoundaryProjection>,
    Arc<dyn StepImport>,
    Arc<dyn CircuitControl>,
    Arc<dyn WorkerReadiness>,
);

/// Builds a fresh backend bundle for a newly opened document.
pub type BackendFactory = Arc<dyn Fn() -> BackendBundle + Send + Sync>;

/// Everything one [`AppState::make_backend`] call displaced, held until the open
/// resolves. [`AppState::commit_backend`] throws it away (retiring its worker);
/// [`AppState::rollback_backend`] puts it all back.
///
/// It exists because the open commands do their fallible work — `ContainerReader`,
/// the STEP probe — *after* the swap, while the previous document is still live. A
/// failed open must leave that document exactly as it was.
struct DisplacedBackend {
    /// The previous document's worker (`None` on the [`PendingBackend`] lane).
    worker: Option<WorkerManager>,
    exporter: Arc<dyn GeometryExporter>,
    element_query: Arc<dyn ElementQuery>,
    preview: Arc<dyn PreviewEngine>,
    face_projection: Arc<dyn FaceBoundaryProjection>,
    step_import: Arc<dyn StepImport>,
    circuit: Arc<dyn CircuitControl>,
    readiness: Arc<dyn WorkerReadiness>,
}

/// A shared, set-once regen scheduler handle (startup wires it; the factory's
/// restart hook reads it to enqueue a replay).
pub type SharedScheduler = Arc<OnceLock<SchedulerHandle>>;

/// A shared, set-once [`HostContext`] — startup fills it so the factory's
/// worker-status forwarder can emit events (it is built before the handle exists).
pub type SharedHost = Arc<OnceLock<HostContext>>;

/// Root application state handed to every command.
pub struct AppState {
    pub(crate) library_initialization:
        OnceLock<tokio::sync::watch::Receiver<Option<Result<(), String>>>>,
    archive_budget: OnceLock<crate::resource_admission::ArchiveBudget>,
    pub(crate) native_gestures: crate::document_runtime::native_gestures::control::Registry,
    /// The single open document (V1), or `None` when nothing is open. The regen
    /// driver and every command lock this one runtime (single writer).
    pub runtime: Arc<Mutex<Option<DocumentRuntime>>>,
    /// One session-fenced placement capture; released on commit or cancellation.
    pub(crate) captured_library_draft: StdMutex<Option<crate::library::CapturedDraft>>,
    pub(crate) captured_library_generation: std::sync::atomic::AtomicU64,
    /// Exact manager/runtime pair allowed to react to a restart. Updated only
    /// while holding `runtime`; callbacks use the same runtime -> owner order.
    restart_owner: Arc<StdMutex<Option<(u64, String)>>>,
    /// Serializes document writes and recovery lifecycle changes for this host.
    /// Never await lane admission while holding `runtime`. An admitted transaction
    /// may briefly lock `runtime` to capture or fence state, then performs I/O
    /// without that lock. Admitted I/O retains lane ownership independently of its
    /// caller. See `docs/persistence-transactions.md`.
    pub persistence: Arc<Mutex<()>>,
    /// The active transient component worker, fenced by runtime session.
    pub(crate) component_worker: Arc<StdMutex<Option<(String, WorkerManager)>>>,
    pub(crate) joint_ticket: std::sync::atomic::AtomicU64,
    pub(crate) joint_gate: StdMutex<()>,
    pub(crate) joint_lane: Arc<tokio::sync::Mutex<()>>,
    pub(crate) joint_slots: Arc<tokio::sync::Semaphore>,
    #[cfg(test)]
    pub(crate) joint_before_commit: StdMutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    pub(crate) save_io_hook: StdMutex<Option<crate::autosave::SaveHook>>,
    #[cfg(test)]
    pub(crate) save_before_admission: StdMutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    pub(crate) open_before_publish: StdMutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    pub(crate) open_after_publish: StdMutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    pub(crate) component_before_commit: StdMutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    pub(crate) component_after_commit: StdMutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
    /// The regen scheduler control surface, set once in `AppState::start`.
    pub scheduler: SharedScheduler,
    /// The app handle, set once in `AppState::start` (the worker-status
    /// forwarder + any late event emitter read it).
    pub host: SharedHost,
    /// A monotonic "document mutated" tick the autosave driver debounces on. Every
    /// document-mutating command bumps it via [`note_mutation`](Self::note_mutation);
    /// the driver subscribes in `AppState::start` (the autosave signal seam).
    pub autosave_tick: Arc<watch::Sender<u64>>,
    /// Process-wide services shared with every other open document host: the
    /// worker pool, the crash-recovery offers and the maintenance claim.
    ///
    /// The recovery offers surfaced by [`check_recovery`](crate::api::check_recovery)
    /// live there, keyed by document and consumed one at a time by
    /// [`recover_document`](crate::api::recover_document). A map rather than a single
    /// slot because several sessions can have crashed: surfacing only the first left
    /// the rest invisible AND unswept. It is also read by
    /// [`open_document`](crate::api::open_document), which must refuse to open a path
    /// an unresolved offer names.
    services: Arc<ProcessServices>,
    /// This host's identity within the process.
    host_id: HostId,
    /// The lanes [`AppState::start`] spawned, stopped by
    /// [`shutdown_host`](crate::api::shutdown_host).
    pub(crate) tasks: crate::host_tasks::HostTasks,
    /// This host's committed path and document-identity leases (see
    /// [`crate::reservations`]); released when the host shuts down.
    pub(crate) claims: Arc<StdMutex<Vec<crate::reservations::Claim>>>,
    /// When the last *blur-triggered* autosave flush ran, for
    /// [`AppState::claim_blur_flush`].
    ///
    /// Only the blur path needs this. The driver loop is self-limiting — its
    /// debounce and deadline already bound it to one write per quiet window — but a
    /// focus-loss flush is driven by the window manager, and alt-tabbing across a
    /// multi-monitor setup can fire it arbitrarily fast. An autosave never clears
    /// `dirty` (only a real save does), so nothing else would stop those repeats
    /// from re-serializing and re-deflating the whole document, import blobs
    /// included.
    blur_flush_at: StdMutex<Option<Instant>>,
    /// The current document's STEP exporter (the same `WorkerManager` Arc the
    /// backend uses, or [`PendingBackend`] when no worker). Swapped by
    /// [`make_backend`](AppState::make_backend) on every new/open.
    exporter: RwLock<Arc<dyn GeometryExporter>>,
    /// The current document's element-geometry reader (same `WorkerManager` Arc),
    /// used by `face_sketch_plane`. Swapped alongside the exporter.
    element_query: RwLock<Arc<dyn ElementQuery>>,
    /// The current document's drag-time preview engine (same `WorkerManager` Arc).
    preview: RwLock<Arc<dyn PreviewEngine>>,
    /// The current document's host-face boundary projector (same `WorkerManager`
    /// Arc), used by `add_sketch_on_face`. Swapped alongside the exporter.
    face_projection: Arc<RwLock<Arc<dyn FaceBoundaryProjection>>>,
    /// The current document's STEP import probe (same `WorkerManager` Arc), used by
    /// `import_step` / `insert_step`. Swapped alongside the exporter.
    step_import: RwLock<Arc<dyn StepImport>>,
    /// The current document's crash-circuit control (same `WorkerManager` Arc), used
    /// by `clear_worker_circuit`. Swapped alongside the exporter.
    circuit: RwLock<Arc<dyn CircuitControl>>,
    /// The current document's worker-readiness gate (same `WorkerManager` Arc),
    /// used to hold a freshly opened/imported/recovered document's first regen
    /// request until the worker can actually serve it. Swapped alongside the
    /// exporter.
    readiness: RwLock<Arc<dyn WorkerReadiness>>,
    backend_factory: BackendFactory,
    /// The OPEN document's worker, retired once a newer one is COMMITTED.
    live: WorkerSlot,
    /// The in-flight backend swap's displaced half — `Some` between
    /// [`make_backend`](AppState::make_backend) and its commit/rollback.
    displaced: StdMutex<Option<DisplacedBackend>>,
    // Stage tokens prevent an abandoned import from disposing a newer replacement.
    backend_swap: StdMutex<Arc<()>>,
}

impl AppState {
    /// Starts the same scheduler, autosave, and worker lifecycle for every host.
    pub fn start(&self, host: HostContext) -> Result<(), &'static str> {
        crate::lifecycle::start(self, host)
    }

    /// Wait for this host's library seed and index transaction to finish.
    pub async fn await_library_initialization(&self) -> Result<(), String> {
        let Some(receiver) = self.library_initialization.get() else {
            return if self.host.get().is_some() {
                Err("library initialization has not been registered".into())
            } else {
                Ok(())
            };
        };
        let mut receiver = receiver.clone();
        loop {
            if let Some(result) = receiver.borrow_and_update().clone() {
                return result;
            }
            receiver
                .changed()
                .await
                .map_err(|_| "library initialization ended without a result".to_string())?;
        }
    }

    pub(crate) fn projection_provider(&self) -> Arc<RwLock<Arc<dyn FaceBoundaryProjection>>> {
        self.face_projection.clone()
    }

    /// Bind the currently published runtime to the live worker. Caller must hold
    /// `runtime`, preserving the global runtime -> restart_owner lock order.
    pub fn bind_restart_owner(&self, runtime: &DocumentRuntime) {
        *self.restart_owner.lock().unwrap() = self
            .live_worker()
            .map(|worker| (worker.identity_token(), runtime.runtime_session()));
    }

    /// Clear restart ownership while holding `runtime` during document close.
    pub fn clear_restart_owner(&self) {
        *self.restart_owner.lock().unwrap() = None;
    }

    #[cfg(feature = "composition-test")]
    pub fn composition_worker_hello(&self) -> Option<onecad_protocol::messages::HelloResult> {
        self.live
            .lock()
            .expect("live worker slot poisoned")
            .as_ref()
            .and_then(WorkerManager::hello)
    }

    /// Builds state over an explicit backend factory (tests inject a scripted
    /// backend). Production uses [`AppState::default`].
    ///
    /// The `warm`/`live` slots exist but stay empty: only the production factory
    /// populates them, so a scripted backend has no worker lifecycle to manage and
    /// [`prewarm`](Self::prewarm) / [`retire_all`](Self::retire_all) are no-ops.
    #[must_use]
    pub fn new(backend_factory: BackendFactory) -> Self {
        Self::new_with_services(backend_factory, Arc::new(ProcessServices::new()))
    }

    /// [`AppState::new`] over process services shared with other hosts.
    #[must_use]
    pub fn new_with_services(
        backend_factory: BackendFactory,
        services: Arc<ProcessServices>,
    ) -> Self {
        Self {
            library_initialization: OnceLock::new(),
            archive_budget: OnceLock::new(),
            host_id: services.next_host_id(),
            services,
            tasks: Default::default(),
            claims: Arc::new(StdMutex::new(Vec::new())),
            captured_library_draft: StdMutex::new(None),
            captured_library_generation: std::sync::atomic::AtomicU64::new(0),
            live: Arc::new(StdMutex::new(None)),
            displaced: StdMutex::new(None),
            backend_swap: StdMutex::new(Arc::new(())),
            runtime: Arc::new(Mutex::new(None)),
            native_gestures: Arc::new(StdMutex::new(None)),
            restart_owner: Arc::new(StdMutex::new(None)),
            persistence: Arc::new(Mutex::new(())),
            component_worker: Arc::new(StdMutex::new(None)),
            joint_ticket: std::sync::atomic::AtomicU64::new(0),
            joint_gate: StdMutex::new(()),
            joint_lane: Arc::new(tokio::sync::Mutex::new(())),
            joint_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            #[cfg(test)]
            joint_before_commit: StdMutex::new(None),
            #[cfg(test)]
            save_before_admission: StdMutex::new(None),
            #[cfg(test)]
            save_io_hook: StdMutex::new(None),
            #[cfg(test)]
            open_before_publish: StdMutex::new(None),
            #[cfg(test)]
            open_after_publish: StdMutex::new(None),
            #[cfg(test)]
            component_before_commit: StdMutex::new(None),
            #[cfg(test)]
            component_after_commit: StdMutex::new(None),
            scheduler: Arc::new(OnceLock::new()),
            host: Arc::new(OnceLock::new()),
            autosave_tick: Arc::new(watch::channel(0u64).0),
            blur_flush_at: StdMutex::new(None),
            exporter: RwLock::new(Arc::new(PendingBackend)),
            element_query: RwLock::new(Arc::new(PendingBackend)),
            preview: RwLock::new(Arc::new(PendingBackend)),
            face_projection: Arc::new(RwLock::new(Arc::new(PendingBackend))),
            step_import: RwLock::new(Arc::new(PendingBackend)),
            circuit: RwLock::new(Arc::new(PendingBackend)),
            readiness: RwLock::new(Arc::new(PendingBackend)),
            backend_factory,
        }
    }

    /// Signals the autosave driver that the open document changed (every
    /// document-mutating command calls this — the autosave debounce seam).
    pub fn note_mutation(&self) {
        self.autosave_tick.send_modify(|v| *v = v.wrapping_add(1));
    }

    /// Replaces the pending crash-recovery offers with a freshly-scanned set.
    pub fn set_pending_recovery(&self, offers: impl IntoIterator<Item = RecoveryOffer>) {
        let mut pending = self.pending_recovery();
        *pending = offers.into_iter().map(|o| (o.document_id, o)).collect();
    }

    /// The pending offer for `document`, if any — a COPY, so the caller can act on
    /// it without holding the lock. The offer stays pending: only
    /// [`take_pending_recovery`](Self::take_pending_recovery) removes it, and a
    /// restore must not remove it until the container has actually opened.
    #[must_use]
    pub fn peek_pending_recovery(&self, document: DocumentId) -> Option<RecoveryOffer> {
        self.pending_recovery().get(&document).cloned()
    }

    /// Removes and returns the pending offer for `document` — the decision is final.
    pub fn take_pending_recovery(&self, document: DocumentId) -> Option<RecoveryOffer> {
        self.pending_recovery().remove(&document)
    }

    /// The pending offer whose recorded on-disk path is `path`, if any.
    ///
    /// Presentation lookup for recents and the early saved-path guard. Paths are
    /// compared as recorded, so aliases and renamed copies may miss here.
    /// `open_document` separately checks the bounded container's decoded document
    /// UUID before publishing its runtime, including offers without a marker.
    #[must_use]
    pub fn pending_recovery_for_path(&self, path: &std::path::Path) -> Option<RecoveryOffer> {
        self.pending_recovery()
            .values()
            .find(|o| {
                o.marker
                    .as_ref()
                    .and_then(|m| m.opened_path.as_deref())
                    .is_some_and(|p| p == path)
            })
            .cloned()
    }

    /// Whether any pending offer names `path` — the `has_recovery` flag on a recent.
    #[must_use]
    pub fn has_pending_recovery_for_path(&self, path: &std::path::Path) -> bool {
        self.pending_recovery_for_path(path).is_some()
    }

    /// The process-wide pending-offer map, poison-tolerant.
    fn pending_recovery(&self) -> std::sync::MutexGuard<'_, BTreeMap<DocumentId, RecoveryOffer>> {
        self.services.pending_recovery()
    }

    /// Claims the right to run a blur-triggered autosave flush, at most once per
    /// [`BLUR_FLUSH_THROTTLE`]. Returns `false` when a flush ran too recently.
    ///
    /// The lock is poison-tolerant on purpose: a panic elsewhere must degrade the
    /// throttle (an extra autosave), never take the crash-protection path down with
    /// it.
    pub fn claim_blur_flush(&self) -> bool {
        let now = Instant::now();
        let mut last = self
            .blur_flush_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some_and(|t| now.duration_since(t) < BLUR_FLUSH_THROTTLE) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// A fresh backend pair for a new/open document. Also swaps in the matching
    /// [`GeometryExporter`] so a later `export_step_file` routes to this document's
    /// worker.
    ///
    /// **This is the FIRST half of a two-phase swap and it is not complete on its
    /// own.** Every caller must reach exactly one of
    /// [`commit_backend`](Self::commit_backend) (after the new runtime is published)
    /// or [`rollback_backend`](Self::rollback_backend) (if the open fails). The
    /// displaced backend is held intact until then, because the open commands all do
    /// their fallible work — reading the container, probing a STEP file — *after*
    /// this call while the PREVIOUS document is still the live one. Retiring its
    /// worker here would leave a perfectly good document with a dead sidecar every
    /// time a user picked an unreadable file.
    #[must_use]
    pub fn make_backend(&self) -> BackendPair {
        let (engine, meshes, solver, _) = self.make_backend_with_query();
        (engine, meshes, solver)
    }

    /// Stages one backend and returns its runtime facets plus the query facet from
    /// that exact factory result, immune to overlapping global-slot replacement.
    #[must_use]
    pub fn make_backend_with_query(&self) -> RuntimeBackend {
        self.make_backend_with_owner().0
    }

    pub(crate) fn make_backend_with_owner(
        &self,
    ) -> (
        RuntimeBackend,
        Arc<()>,
        Arc<dyn WorkerReadiness>,
        Arc<dyn StepImport>,
    ) {
        let mut owner = self.backend_swap.lock().unwrap();
        *owner = Arc::new(());
        let displaced = self.snapshot_backend();
        let (
            engine,
            meshes,
            solver,
            exporter,
            elements,
            preview,
            face_projection,
            step_import,
            circuit,
            readiness,
        ) = (self.backend_factory)();
        let readiness_gate = readiness.clone();
        let import_probe = step_import.clone();
        if let Ok(mut slot) = self.exporter.write() {
            *slot = exporter;
        }
        if let Ok(mut slot) = self.element_query.write() {
            *slot = elements.clone();
        }
        if let Ok(mut slot) = self.preview.write() {
            *slot = preview;
        }
        if let Ok(mut slot) = self.face_projection.write() {
            *slot = face_projection;
        }
        if let Ok(mut slot) = self.step_import.write() {
            *slot = step_import;
        }
        if let Ok(mut slot) = self.circuit.write() {
            *slot = circuit;
        }
        if let Ok(mut slot) = self.readiness.write() {
            *slot = readiness;
        }
        *self.displaced.lock().unwrap() = Some(displaced);
        (
            (engine, meshes, solver, elements),
            owner.clone(),
            readiness_gate,
            import_probe,
        )
    }

    /// Captures the current backend — worker plus all six side seams — so a failed
    /// open can restore it wholesale.
    ///
    /// Snapshotting the six facets also closes a **pre-existing** half-break: they
    /// were already swapped out from under a document that survived a failed open, so
    /// `export_step_file` / `preview_op` / `insert_step` on it silently routed to the
    /// next document's worker.
    fn snapshot_backend(&self) -> DisplacedBackend {
        DisplacedBackend {
            worker: self.live_worker(),
            exporter: self.exporter(),
            element_query: self.element_query(),
            preview: self.preview(),
            face_projection: self.face_projection(),
            step_import: self.step_import(),
            circuit: self.circuit(),
            readiness: self.readiness(),
        }
    }

    /// Second half of the swap, on the SUCCESS path: the new runtime is published, so
    /// the document the old worker served is gone and that worker is retired. This is
    /// the point the process leak actually closes.
    ///
    /// No-op when nothing is pending (so a double call, or a caller that never
    /// swapped, is harmless).
    pub fn commit_backend(&self) {
        let mut owner = self.backend_swap.lock().unwrap();
        self.commit_backend_inner();
        *owner = Arc::new(());
    }

    pub(crate) fn commit_backend_if_current<T>(
        &self,
        expected: &Arc<()>,
        publish: impl FnOnce() -> T,
    ) -> Option<T> {
        let mut owner = self.backend_swap.lock().unwrap();
        if !Arc::ptr_eq(&owner, expected) {
            return None;
        }
        let result = publish();
        self.commit_backend_inner();
        *owner = Arc::new(());
        Some(result)
    }

    fn commit_backend_inner(&self) {
        let Some(displaced) = self.displaced.lock().unwrap().take() else {
            return;
        };
        let Some(previous) = displaced.worker else {
            return; // the PendingBackend lane — no worker to retire.
        };
        // Defensive: never retire the manager that is currently live (a factory that
        // handed back the same one would otherwise kill the new document's worker).
        if self
            .live_worker()
            .is_some_and(|live| live.is_same(&previous))
        {
            return;
        }
        previous.retire();
    }

    /// Second half of the swap, on the FAILURE path: the open never published a
    /// runtime, so the PREVIOUS document is still the live one and must be handed
    /// back exactly what it had — worker included. The backend the failed open built
    /// is retired instead, and a replacement is pre-warmed so the user's next attempt
    /// is still instant.
    ///
    /// No-op when nothing is pending.
    pub fn rollback_backend(&self) {
        let mut owner = self.backend_swap.lock().unwrap();
        self.rollback_backend_inner();
        *owner = Arc::new(());
    }

    pub(crate) fn invalidate_backend_stage(&self) {
        *self.backend_swap.lock().unwrap() = Arc::new(());
    }

    pub(crate) fn rollback_backend_if_current(&self, expected: &Arc<()>) {
        let mut owner = self.backend_swap.lock().unwrap();
        if Arc::ptr_eq(&owner, expected) {
            self.rollback_backend_inner();
            *owner = Arc::new(());
        }
    }

    fn rollback_backend_inner(&self) {
        let Some(displaced) = self.displaced.lock().unwrap().take() else {
            return;
        };
        let incoming = self.live_worker();
        // Restore all seven side seams (`export_step_file`, `face_sketch_plane`,
        // `preview_op`, `add_sketch_on_face`, `insert_step`, `clear_worker_circuit`,
        // the readiness gate) plus the live worker, so the surviving document is
        // whole again.
        *self.exporter.write().unwrap() = displaced.exporter;
        *self.element_query.write().unwrap() = displaced.element_query;
        *self.preview.write().unwrap() = displaced.preview;
        *self.face_projection.write().unwrap() = displaced.face_projection;
        *self.step_import.write().unwrap() = displaced.step_import;
        *self.circuit.write().unwrap() = displaced.circuit;
        *self.readiness.write().unwrap() = displaced.readiness;
        *self.live.lock().unwrap() = displaced.worker.clone();

        if let Some(incoming) = incoming {
            if displaced
                .worker
                .is_some_and(|previous| previous.is_same(&incoming))
            {
                return; // nothing was actually swapped.
            }
            // The failed open's worker is unreachable now. Retire rather than return
            // it to `warm`: the open may well have failed *because* of it, and a fresh
            // pre-warm costs one spawn on a path the user rarely hits.
            incoming.retire();
            self.prewarm();
        }
    }

    /// The current document's STEP exporter (see [`make_backend`](Self::make_backend)).
    #[must_use]
    pub fn exporter(&self) -> Arc<dyn GeometryExporter> {
        self.exporter.read().unwrap().clone()
    }

    /// The current document's element-geometry reader (see [`make_backend`](Self::make_backend)).
    #[must_use]
    pub fn element_query(&self) -> Arc<dyn ElementQuery> {
        self.element_query.read().unwrap().clone()
    }

    /// The current document's preview engine (see [`make_backend`](Self::make_backend)).
    #[must_use]
    pub fn preview(&self) -> Arc<dyn PreviewEngine> {
        self.preview.read().unwrap().clone()
    }

    /// The current document's host-face boundary projector
    /// (see [`make_backend`](Self::make_backend)).
    #[must_use]
    pub fn face_projection(&self) -> Arc<dyn FaceBoundaryProjection> {
        self.face_projection.read().unwrap().clone()
    }

    /// The current document's STEP import probe (see [`make_backend`](Self::make_backend)).
    #[must_use]
    pub fn step_import(&self) -> Arc<dyn StepImport> {
        self.step_import.read().unwrap().clone()
    }

    /// The current document's crash-circuit control (see [`make_backend`](Self::make_backend)).
    #[must_use]
    pub fn circuit(&self) -> Arc<dyn CircuitControl> {
        self.circuit.read().unwrap().clone()
    }

    /// The current document's worker-readiness gate (see [`make_backend`](Self::make_backend)).
    #[must_use]
    pub fn readiness(&self) -> Arc<dyn WorkerReadiness> {
        self.readiness.read().unwrap().clone()
    }

    /// Pre-warms the process worker pool so the NEXT document open — in this host
    /// or any other sharing its [`ProcessServices`] — adopts a sidecar that is
    /// already through (or well into) its OCW1 handshake instead of paying cold
    /// start. Returns immediately.
    ///
    /// No-op when a warm worker already exists (so it can never stack processes) or
    /// when no worker binary resolves. Must be called from a Tokio context: the
    /// supervisor is a spawned task.
    pub fn prewarm(&self) {
        self.services.prewarm();
    }

    /// Installs this host's archive admission before opening or creating documents.
    pub fn install_archive_budget(
        &self,
        budget: crate::resource_admission::ArchiveBudget,
    ) -> Result<(), &'static str> {
        let guard = self
            .runtime
            .try_lock()
            .map_err(|_| "document runtime is busy")?;
        if guard.is_some() {
            return Err("archive budget must be installed before opening a document");
        }
        self.archive_budget
            .set(budget)
            .map_err(|_| "archive budget already installed")
    }

    #[must_use]
    pub fn archive_budget(&self) -> crate::resource_admission::ArchiveBudget {
        self.archive_budget.get().cloned().unwrap_or_default()
    }

    /// The process services this host shares with every other open document.
    #[must_use]
    pub fn services(&self) -> &Arc<ProcessServices> {
        &self.services
    }

    /// This host's identity within the process.
    #[must_use]
    pub fn host_id(&self) -> HostId {
        self.host_id
    }

    /// The `close_document` lane: retires the closed document's worker (it can serve
    /// nothing now) and pre-warms its replacement, so the next open is instant and
    /// exactly one sidecar is alive across the transition.
    pub fn rewarm(&self) {
        let mut owner = self.backend_swap.lock().unwrap();
        *owner = Arc::new(());
        self.retire_displaced_backend();
        retire_slot(&self.live);
        self.prewarm();
    }

    /// Terminal teardown of BOTH slots — the app-quit path. Idempotent.
    ///
    /// Deliberately does not wait: each worker gets its graceful `Shutdown` frame
    /// and, failing that, its stdin closes when this process exits, which every OCW1
    /// worker treats as "exit now". Blocking the quit on a wedged sidecar would buy
    /// nothing.
    pub fn retire_all(&self) {
        let mut owner = self.backend_swap.lock().unwrap();
        *owner = Arc::new(());
        self.retire_displaced_backend();
        self.services.retire_warm();
        retire_slot(&self.live);
    }

    /// Retires this host's own workers — live and any staged swap — and waits,
    /// bounded, until their processes are reaped. The process pool is untouched.
    pub async fn retire_host(&self) {
        Self::reap_host_workers(&self.retire_host_workers()).await;
    }

    pub(crate) async fn reap_host_workers(workers: &[WorkerManager]) {
        for worker in workers {
            if !worker.wait_torn_down(WORKER_REAP_TIMEOUT).await {
                tracing::warn!("closed host's worker was not reaped in time");
            }
        }
    }

    /// Retires this host's own workers without waiting for their reaping, and
    /// returns them so a caller can wait. Idempotent: a second call finds none.
    pub fn retire_host_workers(&self) -> Vec<WorkerManager> {
        let mut owner = self.backend_swap.lock().unwrap();
        *owner = Arc::new(());
        let displaced = self.displaced.lock().unwrap().take();
        let live = self.live.lock().unwrap().take();
        let workers: Vec<_> = displaced
            .and_then(|d| d.worker)
            .into_iter()
            .chain(live)
            .collect();
        for worker in &workers {
            worker.retire();
        }
        workers
    }

    fn retire_displaced_backend(&self) {
        if let Some(displaced) = self.displaced.lock().unwrap().take() {
            if let Some(worker) = displaced.worker {
                worker.retire();
            }
        }
    }

    /// The pre-warmed worker awaiting adoption, if any (introspection / tests).
    #[must_use]
    pub fn warm_worker(&self) -> Option<WorkerManager> {
        self.services.warm_worker()
    }

    /// The open document's worker, if any (introspection / tests).
    #[must_use]
    pub fn live_worker(&self) -> Option<WorkerManager> {
        self.live.lock().unwrap().clone()
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::with_services(Arc::new(ProcessServices::new()))
    }
}

impl AppState {
    /// The production host over the real worker factory, sharing `services` (its
    /// worker pool and recovery offers) with every other host built from them.
    #[must_use]
    pub fn with_services(services: Arc<ProcessServices>) -> Self {
        let runtime = Arc::new(Mutex::new(None));
        let scheduler: SharedScheduler = Arc::new(OnceLock::new());
        let app: SharedHost = Arc::new(OnceLock::new());
        let live: WorkerSlot = Arc::new(StdMutex::new(None));
        let restart_owner = Arc::new(StdMutex::new(None));
        let backend_factory = real_worker_factory(
            services.backend().clone(),
            runtime.clone(),
            scheduler.clone(),
            app.clone(),
            services.warm_slot(),
            live.clone(),
            restart_owner.clone(),
        );
        Self {
            library_initialization: OnceLock::new(),
            archive_budget: OnceLock::new(),
            host_id: services.next_host_id(),
            services,
            tasks: Default::default(),
            claims: Arc::new(StdMutex::new(Vec::new())),
            captured_library_draft: StdMutex::new(None),
            captured_library_generation: std::sync::atomic::AtomicU64::new(0),
            live,
            displaced: StdMutex::new(None),
            backend_swap: StdMutex::new(Arc::new(())),
            runtime,
            restart_owner,
            persistence: Arc::new(Mutex::new(())),
            component_worker: Arc::new(StdMutex::new(None)),
            joint_ticket: std::sync::atomic::AtomicU64::new(0),
            joint_gate: StdMutex::new(()),
            joint_lane: Arc::new(tokio::sync::Mutex::new(())),
            joint_slots: Arc::new(tokio::sync::Semaphore::new(2)),
            #[cfg(test)]
            joint_before_commit: StdMutex::new(None),
            #[cfg(test)]
            save_before_admission: StdMutex::new(None),
            #[cfg(test)]
            save_io_hook: StdMutex::new(None),
            #[cfg(test)]
            open_before_publish: StdMutex::new(None),
            #[cfg(test)]
            open_after_publish: StdMutex::new(None),
            #[cfg(test)]
            component_before_commit: StdMutex::new(None),
            #[cfg(test)]
            component_after_commit: StdMutex::new(None),
            scheduler,
            native_gestures: Arc::new(StdMutex::new(None)),
            host: app,
            autosave_tick: Arc::new(watch::channel(0u64).0),
            blur_flush_at: StdMutex::new(None),
            exporter: RwLock::new(Arc::new(PendingBackend)),
            element_query: RwLock::new(Arc::new(PendingBackend)),
            preview: RwLock::new(Arc::new(PendingBackend)),
            face_projection: Arc::new(RwLock::new(Arc::new(PendingBackend))),
            step_import: RwLock::new(Arc::new(PendingBackend)),
            circuit: RwLock::new(Arc::new(PendingBackend)),
            readiness: RwLock::new(Arc::new(PendingBackend)),
            backend_factory,
        }
    }
}

/// The production factory: **adopt** the pre-warmed worker when there is a usable
/// one, else spawn a fresh [`WorkerManager`] on the process's [`WorkerBackend`]
/// (the resolved sidecar binary, or the in-process kernel); else
/// [`PendingBackend`]. Either way the resulting manager is installed as `live`,
/// which retires the previous document's worker.
///
/// The restart hook captures the shared runtime + scheduler so a worker restart
/// re-drives geometry against the freshly-bumped epoch; each real worker also gets a
/// [`WorkerLifecycle`] forwarder emitting `worker-status`. Both are installed HERE,
/// at adoption, for warm and cold workers alike: the pool's worker is shared by
/// every host in the process, so only the adopting host may own its hooks.
fn real_worker_factory(
    backend: WorkerBackend,
    runtime: Arc<Mutex<Option<DocumentRuntime>>>,
    scheduler: SharedScheduler,
    app: SharedHost,
    warm: WorkerSlot,
    live: WorkerSlot,
    restart_owner: Arc<StdMutex<Option<(u64, String)>>>,
) -> BackendFactory {
    Arc::new(move || {
        let wm = match take_warm(&warm) {
            Some(adopted) => adopted,
            None => {
                let Some(wm) = backend.spawn(WorkerRole::Document) else {
                    return pending_bundle();
                };
                wm
            }
        };
        install_restart_hook(
            &wm,
            runtime.clone(),
            scheduler.clone(),
            restart_owner.clone(),
        );
        spawn_status_forwarder(&wm, app.clone());
        adopt_live(&live, &wm);
        bundle_from(wm)
    })
}

/// Installs `wm` as the open document's worker.
///
/// It deliberately does NOT retire whoever held the slot: at this point the open can
/// still fail, and the previous document would then be left with a dead sidecar. The
/// displaced manager is captured by [`AppState::make_backend`] and disposed of by
/// [`AppState::commit_backend`] / [`AppState::rollback_backend`].
fn adopt_live(live: &WorkerSlot, wm: &WorkerManager) {
    *live.lock().unwrap() = Some(wm.clone());
}

/// Retires and clears a slot. Idempotent (an empty slot is a no-op).
fn retire_slot(slot: &WorkerSlot) {
    let taken = slot.lock().unwrap().take();
    if let Some(wm) = taken {
        wm.retire();
    }
}

/// Wires a worker's restart hook to mark the open document dirty + enqueue a full
/// replay (SCHEMA §8 crash → restart + replay), and its ready hook to replay what a
/// regen owed while no worker was connected (ONECAD-536). With no document open the
/// hooks are no-ops, which is what makes it safe to install them on a
/// not-yet-adopted warm worker.
fn install_restart_hook(
    wm: &WorkerManager,
    runtime: Arc<Mutex<Option<DocumentRuntime>>>,
    scheduler: SharedScheduler,
    owner: Arc<StdMutex<Option<(u64, String)>>>,
) {
    let ready = ReadyTarget::bound_to(wm, runtime, scheduler, owner);
    let restart = ready.clone();
    wm.set_restart_hook(Arc::new(move |epoch| {
        restart.deliver(move |doc| doc.on_worker_restart(epoch));
    }));
    wm.set_ready_hook(Arc::new(move |_epoch| {
        ready.deliver(DocumentRuntime::on_worker_ready);
    }));
}

/// What a worker's Ready hooks may reach: the open runtime, only while it is bound
/// to exactly this manager.
#[derive(Clone)]
struct ReadyTarget {
    runtime: Arc<Mutex<Option<DocumentRuntime>>>,
    scheduler: SharedScheduler,
    owner: Arc<StdMutex<Option<(u64, String)>>>,
    manager_identity: u64,
}

impl ReadyTarget {
    fn bound_to(
        wm: &WorkerManager,
        runtime: Arc<Mutex<Option<DocumentRuntime>>>,
        scheduler: SharedScheduler,
        owner: Arc<StdMutex<Option<(u64, String)>>>,
    ) -> Self {
        Self {
            runtime,
            scheduler,
            owner,
            manager_identity: wm.identity_token(),
        }
    }

    /// Runs `on_ready` on the owned runtime and enqueues the replay it returns.
    /// The task resolves to whether the open runtime was this manager's.
    fn deliver<F>(&self, on_ready: F) -> tokio::task::JoinHandle<bool>
    where
        F: FnOnce(&mut DocumentRuntime) -> Option<RegenRequest> + Send + 'static,
    {
        let target = self.clone();
        tokio::spawn(async move {
            let mut guard = target.runtime.lock().await;
            let owned = guard.as_ref().is_some_and(|doc| {
                target
                    .owner
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|(manager, session)| {
                        *manager == target.manager_identity && session == &doc.runtime_session()
                    })
            });
            if owned {
                let doc = guard.as_mut().expect("owner requires runtime");
                let runtime_session = doc.runtime_session();
                // Enqueue while ownership is established; the runtime-session tag
                // independently rejects replacement before driver begin.
                if let (Some(request), Some(handle)) = (on_ready(doc), target.scheduler.get()) {
                    handle.request_for_runtime(request, Some(runtime_session));
                }
            }
            owned
        })
    }
}

/// The ten trait facets of one [`BackendBundle`], all over the SAME
/// `WorkerManager` Arc.
fn bundle_from(wm: WorkerManager) -> BackendBundle {
    let engine: Arc<dyn GeometryEngine> = Arc::new(wm.clone());
    let meshes: Arc<dyn MeshProvider> = Arc::new(wm.clone());
    let solver: Arc<dyn SolverEngine> = Arc::new(wm.clone());
    let exporter: Arc<dyn GeometryExporter> = Arc::new(wm.clone());
    let elements: Arc<dyn ElementQuery> = Arc::new(wm.clone());
    let preview: Arc<dyn PreviewEngine> = Arc::new(wm.clone());
    let face_projection: Arc<dyn FaceBoundaryProjection> = Arc::new(wm.clone());
    let step_import: Arc<dyn StepImport> = Arc::new(wm.clone());
    let circuit: Arc<dyn CircuitControl> = Arc::new(wm.clone());
    let readiness: Arc<dyn WorkerReadiness> = Arc::new(wm);
    (
        engine,
        meshes,
        solver,
        exporter,
        elements,
        preview,
        face_projection,
        step_import,
        circuit,
        readiness,
    )
}

/// The no-worker fallback bundle (no binary resolved) — the app still boots.
fn pending_bundle() -> BackendBundle {
    let backend = Arc::new(PendingBackend);
    let engine: Arc<dyn GeometryEngine> = backend.clone();
    let meshes: Arc<dyn MeshProvider> = backend.clone();
    let solver: Arc<dyn SolverEngine> = backend.clone();
    let exporter: Arc<dyn GeometryExporter> = backend.clone();
    let elements: Arc<dyn ElementQuery> = backend.clone();
    let preview: Arc<dyn PreviewEngine> = backend.clone();
    let face_projection: Arc<dyn FaceBoundaryProjection> = backend.clone();
    let step_import: Arc<dyn StepImport> = backend.clone();
    let circuit: Arc<dyn CircuitControl> = backend.clone();
    let readiness: Arc<dyn WorkerReadiness> = backend;
    (
        engine,
        meshes,
        solver,
        exporter,
        elements,
        preview,
        face_projection,
        step_import,
        circuit,
        readiness,
    )
}

/// Subscribes to a worker's [`WorkerLifecycle`] broadcast and relays each
/// transition to the webview as a `worker-status` event, plus one immediate emit
/// of the current state at subscription time (so a late-loading webview still
/// learns the state without a separate fetch).
fn spawn_status_forwarder(wm: &WorkerManager, app: SharedHost) {
    let mut rx = wm.subscribe();
    let initial = WorkerStatusDto {
        reason: wm.failure_reason(),
        journal_write_failures: wm.journal_write_failures(),
        ..status_from_state(wm.state(), wm.epoch().0)
    };
    tokio::spawn(async move {
        if let Some(handle) = app.get() {
            let _ = handle.emit(AppEvent::WorkerStatus(initial.clone()));
        }
        let mut journal_failures = initial.journal_write_failures;
        while let Ok(ev) = rx.recv().await {
            if let Some(dto) = status_with_journal(&ev, &mut journal_failures) {
                if let Some(handle) = app.get() {
                    let _ = handle.emit(AppEvent::WorkerStatus(dto.clone()));
                }
            }
        }
    });
}

/// Maps a current [`WorkerState`] to a `worker-status` payload (initial emit).
fn status_from_state(state: WorkerState, epoch: u64) -> WorkerStatusDto {
    let state = match state {
        WorkerState::Starting => "starting",
        WorkerState::Ready => "ready",
        WorkerState::Restarting => "restarting",
        // Retirement is deliberately NOT a new wire value: `WorkerStatusDto.state` is
        // a frozen four-value contract, and to the UI a retired worker is exactly a
        // worker that will not serve requests.
        WorkerState::Failed | WorkerState::Retired => "failed",
    };
    WorkerStatusDto {
        state: state.into(),
        epoch,
        reason: None,
        journal_write_failures: 0,
    }
}

/// [`status_from_lifecycle`] with the cumulative journal-failure count: once
/// degraded, every later status keeps saying so (a Ready after a restart must
/// not reset it to zero). `seen` carries the count between events.
fn status_with_journal(ev: &WorkerLifecycle, seen: &mut u64) -> Option<WorkerStatusDto> {
    let mut dto = status_from_lifecycle(ev)?;
    *seen = (*seen).max(dto.journal_write_failures);
    dto.journal_write_failures = *seen;
    Some(dto)
}

/// Maps a [`WorkerLifecycle`] transition to a `worker-status` payload. `CircuitOpen`
/// is a per-plan poison event (not a worker-level state), so it is not forwarded.
/// A failure carries its reason (an abandoned in-process worker's says
/// `relaunch-required`); a degraded crash journal is reported against the live
/// worker it belongs to, which is Ready while it runs jobs.
fn status_from_lifecycle(ev: &WorkerLifecycle) -> Option<WorkerStatusDto> {
    match ev {
        WorkerLifecycle::Ready { epoch, .. } => Some(status_from_state(WorkerState::Ready, *epoch)),
        WorkerLifecycle::Restarting { epoch, .. } => {
            Some(status_from_state(WorkerState::Restarting, *epoch))
        }
        WorkerLifecycle::Failed { reason } => Some(WorkerStatusDto {
            reason: Some(reason.clone()),
            ..status_from_state(WorkerState::Failed, 0)
        }),
        WorkerLifecycle::JournalDegraded { epoch, failures } => Some(WorkerStatusDto {
            journal_write_failures: *failures,
            ..status_from_state(WorkerState::Ready, *epoch)
        }),
        WorkerLifecycle::CircuitOpen { .. } => None,
    }
}

#[cfg(all(test, feature = "sidecar"))]
mod slot_tests {
    //! The `warm`/`live` slot mechanics — adoption, rejection of an unusable warm
    //! worker, and the retire-the-previous-live rule that closes the process leak.
    //!
    //! Driven over managers whose binary path cannot exist: every assertion here is
    //! about the slots, so a real sidecar would only add a spawn race. `Starting` /
    //! `Restarting` are the states such a manager passes through, and both are
    //! adoptable — which is the point (a warm worker mid-handshake is still the one
    //! the next open should take).

    use super::*;
    use crate::worker::SupervisorConfig;
    use std::path::PathBuf;
    use std::time::Duration;

    /// A manager over a nonexistent binary. `backoff` is effectively infinite so it
    /// parks in `Restarting` instead of racing toward `Failed` mid-assertion.
    fn unstartable() -> WorkerManager {
        let mut config = SupervisorConfig::production(PathBuf::from("/nonexistent/onecad-worker"));
        config.backoff = vec![Duration::from_secs(3600)];
        config.max_rapid_deaths = u32::MAX;
        WorkerManager::spawn(config)
    }

    /// A manager that reaches `Failed` on its first failed spawn (budget 0).
    async fn failed() -> WorkerManager {
        let mut config = SupervisorConfig::production(PathBuf::from("/nonexistent/onecad-worker"));
        config.backoff = vec![Duration::from_millis(1)];
        config.max_rapid_deaths = 0;
        let wm = WorkerManager::spawn(config);
        for _ in 0..200 {
            if wm.state() == WorkerState::Failed {
                return wm;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("a nonexistent binary with a zero flap budget must reach Failed");
    }

    #[tokio::test]
    async fn adoption_takes_the_warm_worker_exactly_once() {
        let warm: WorkerSlot = Arc::new(StdMutex::new(Some(unstartable())));
        let adopted = take_warm(&warm).expect("a usable warm worker is adopted");
        assert!(!adopted.is_retired(), "adoption must not retire the worker");
        assert!(
            warm.lock().unwrap().is_none(),
            "the warm slot is consumed, so a second open cold-spawns"
        );
        assert!(take_warm(&warm).is_none(), "adoption is not repeatable");
        adopted.retire();
    }

    #[tokio::test]
    async fn a_failed_warm_worker_is_retired_instead_of_adopted() {
        let dead = failed().await;
        let warm: WorkerSlot = Arc::new(StdMutex::new(Some(dead.clone())));
        assert!(
            take_warm(&warm).is_none(),
            "a Failed warm worker must never be handed to a new document"
        );
        assert!(dead.is_retired(), "and it is retired rather than leaked");
        assert!(warm.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn an_already_retired_warm_worker_is_rejected() {
        let wm = unstartable();
        wm.retire();
        let warm: WorkerSlot = Arc::new(StdMutex::new(Some(wm)));
        assert!(take_warm(&warm).is_none());
    }

    /// Stages a backend swap exactly as [`AppState::make_backend`] does, so both
    /// resolution halves can be tested without driving a real factory.
    fn stage_swap(state: &AppState, incoming: &WorkerManager) {
        let displaced = state.snapshot_backend();
        adopt_live(&state.live, incoming);
        *state.displaced.lock().unwrap() = Some(displaced);
    }

    #[tokio::test]
    async fn committing_a_swap_retires_the_previous_documents_worker() {
        let state = AppState::new(Arc::new(pending_bundle));
        let first = unstartable();
        let second = unstartable();

        stage_swap(&state, &first);
        state.commit_backend();
        assert!(!first.is_retired(), "the first open has nothing to retire");

        stage_swap(&state, &second);
        assert!(
            !first.is_retired(),
            "STAGING must not retire — the open can still fail from here"
        );
        state.commit_backend();
        assert!(
            first.is_retired(),
            "THE leak fix: committing a new document retires the previous one's worker"
        );
        assert!(!second.is_retired(), "the incoming worker stays live");
        assert!(state.live_worker().is_some_and(|wm| wm.is_same(&second)));

        state.commit_backend(); // idempotent — nothing pending
        assert!(!second.is_retired());
        state.retire_all();
    }

    #[tokio::test]
    async fn rolling_a_swap_back_restores_the_previous_worker_and_retires_the_incoming() {
        let state = AppState::new(Arc::new(pending_bundle));
        let previous = unstartable();
        *state.live.lock().unwrap() = Some(previous.clone());
        let incoming = unstartable();

        stage_swap(&state, &incoming);
        state.rollback_backend();

        assert!(
            state.live_worker().is_some_and(|wm| wm.is_same(&previous)),
            "a failed open hands the surviving document its own worker back"
        );
        assert!(
            !previous.is_retired(),
            "and that worker must still be usable — this is the regression being pinned"
        );
        assert!(
            incoming.is_retired(),
            "the worker the failed open built is the one that goes away"
        );

        state.rollback_backend(); // idempotent — nothing pending
        assert!(!previous.is_retired());
        state.retire_all();
    }

    #[tokio::test]
    async fn restart_hook_mutates_only_the_exact_bound_worker_and_runtime() {
        let state = AppState::new(Arc::new(pending_bundle));
        let owner = unstartable();
        let foreign = unstartable();
        assert_ne!(owner.identity_token(), foreign.identity_token());
        install_restart_hook(
            &owner,
            state.runtime.clone(),
            state.scheduler.clone(),
            state.restart_owner.clone(),
        );
        install_restart_hook(
            &foreign,
            state.runtime.clone(),
            state.scheduler.clone(),
            state.restart_owner.clone(),
        );
        *state.live.lock().unwrap() = Some(owner.clone());
        let (engine, meshes, solver, ..) = bundle_from(owner.clone());
        {
            let mut guard = state.runtime.lock().await;
            *guard = Some(DocumentRuntime::new_blank(engine, meshes, solver));
            state.bind_restart_owner(guard.as_ref().unwrap());
        }

        foreign.invoke_restart_hook(onecad_core::ids::WorkerEpoch(9));
        tokio::task::yield_now().await;
        assert!(!state.runtime.lock().await.as_ref().unwrap().is_dirty());

        owner.invoke_restart_hook(onecad_core::ids::WorkerEpoch(10));
        tokio::task::yield_now().await;
        assert!(state.runtime.lock().await.as_ref().unwrap().is_dirty());

        let (engine, meshes, solver, ..) = bundle_from(owner.clone());
        {
            let mut guard = state.runtime.lock().await;
            *guard = Some(DocumentRuntime::new_blank(engine, meshes, solver));
        }
        owner.invoke_restart_hook(onecad_core::ids::WorkerEpoch(11));
        tokio::task::yield_now().await;
        assert!(
            !state.runtime.lock().await.as_ref().unwrap().is_dirty(),
            "even the same manager cannot mutate a replacement runtime before atomic binding"
        );
        state.retire_all();
    }

    #[tokio::test]
    async fn rolling_back_restores_every_side_seam_too() {
        // The pre-existing half-break: `export_step_file` / `face_sketch_plane` /
        // `preview_op` / `add_sketch_on_face` / `insert_step` / `clear_worker_circuit`
        // / the readiness gate all read slots the staged swap overwrites, and a
        // surviving document was left pointing at the NEXT document's backend.
        let state = AppState::new(Arc::new(pending_bundle));
        let (exporter, elements, preview, faces, imports, circuit, readiness) = (
            state.exporter(),
            state.element_query(),
            state.preview(),
            state.face_projection(),
            state.step_import(),
            state.circuit(),
            state.readiness(),
        );

        let _incoming = state.make_backend(); // installs a fresh facet set
        state.rollback_backend();

        assert!(Arc::ptr_eq(&exporter, &state.exporter()));
        assert!(Arc::ptr_eq(&elements, &state.element_query()));
        assert!(Arc::ptr_eq(&preview, &state.preview()));
        assert!(Arc::ptr_eq(&faces, &state.face_projection()));
        assert!(Arc::ptr_eq(&imports, &state.step_import()));
        assert!(Arc::ptr_eq(&circuit, &state.circuit()));
        assert!(Arc::ptr_eq(&readiness, &state.readiness()));
    }

    #[test]
    fn runtime_query_from_factory_is_not_replaced_with_global_slot() {
        let state = AppState::new(Arc::new(pending_bundle));
        let (_, _, _, first_query) = state.make_backend_with_query();
        state.commit_backend();
        let _second = state.make_backend();
        assert!(
            !Arc::ptr_eq(&first_query, &state.element_query()),
            "runtime-owned query must remain the exact original factory facet"
        );
        state.rollback_backend();
    }

    #[tokio::test]
    async fn retire_slot_is_idempotent_and_clears() {
        let slot: WorkerSlot = Arc::new(StdMutex::new(None));
        retire_slot(&slot); // empty — no-op
        let wm = unstartable();
        *slot.lock().unwrap() = Some(wm.clone());
        retire_slot(&slot);
        assert!(wm.is_retired());
        assert!(slot.lock().unwrap().is_none());
        retire_slot(&slot);
    }

    #[tokio::test]
    async fn retire_all_empties_both_slots() {
        let state = AppState::new(Arc::new(pending_bundle));
        *state.services.warm_slot().lock().unwrap() = Some(unstartable());
        *state.live.lock().unwrap() = Some(unstartable());
        let (warm, live) = (
            state.warm_worker().expect("warm"),
            state.live_worker().expect("live"),
        );

        state.retire_all();
        assert!(warm.is_retired() && live.is_retired());
        assert!(state.warm_worker().is_none() && state.live_worker().is_none());
        state.retire_all(); // idempotent
    }

    #[test]
    fn a_retired_worker_reports_as_failed_on_the_wire() {
        // `WorkerStatusDto.state` stays a four-value contract.
        assert_eq!(status_from_state(WorkerState::Retired, 7).state, "failed");
    }
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn a_degraded_journal_stays_reported_after_ready_and_restarting() {
        let mut seen = 0;
        let degraded = WorkerLifecycle::JournalDegraded {
            epoch: 2,
            failures: 3,
        };
        let dto = status_with_journal(&degraded, &mut seen).unwrap();
        assert_eq!(
            (dto.state.as_str(), dto.journal_write_failures),
            ("ready", 3)
        );
        let restarting = WorkerLifecycle::Restarting {
            epoch: 3,
            reason: "worker exited/crashed".into(),
        };
        let dto = status_with_journal(&restarting, &mut seen).unwrap();
        assert_eq!(
            (dto.state.as_str(), dto.journal_write_failures),
            ("restarting", 3)
        );
        let ready = WorkerLifecycle::Ready {
            epoch: 3,
            fingerprint: "f".into(),
        };
        assert_eq!(
            status_with_journal(&ready, &mut seen)
                .unwrap()
                .journal_write_failures,
            3
        );
        let failed = WorkerLifecycle::Failed {
            reason: "relaunch-required: x".into(),
        };
        let dto = status_with_journal(&failed, &mut seen).unwrap();
        assert_eq!(dto.reason.as_deref(), Some("relaunch-required: x"));
        assert_eq!(dto.journal_write_failures, 3);
    }
}

#[cfg(test)]
mod recovery_state_tests {
    //! The pending-offer map and the blur throttle. Both stand between the user and
    //! their unsaved work, and both used to be a single `unwrap()` away from a panic.

    use super::*;
    use onecad_core::io::recovery::{RecoveryOffer, SessionMarker};
    use std::path::{Path, PathBuf};

    fn offer(seed: u128, path: Option<&str>, modified_ms: u64) -> RecoveryOffer {
        let document_id = DocumentId(uuid::Uuid::from_u128(seed));
        RecoveryOffer {
            document_id,
            autosave_path: PathBuf::from(format!("/autosave/{document_id}.onecad")),
            marker: Some(SessionMarker {
                document_id,
                pid: 4321,
                opened_path: path.map(PathBuf::from),
                runtime_session: None,
                persisted_generation: None,
                last_autosave: String::new(),
                title: Some("Bracket".into()),
            }),
            modified_ms,
        }
    }

    #[test]
    fn offers_are_addressable_and_survive_a_peek() {
        let state = AppState::default();
        let a = offer(1, Some("/p/a.onecad"), 100);
        let b = offer(2, None, 200);
        state.set_pending_recovery([a.clone(), b.clone()]);

        // A peek must NOT consume: a restore that fails has to leave the offer
        // behind, or the banner outlives the only thing that could answer it.
        assert_eq!(state.peek_pending_recovery(a.document_id), Some(a.clone()));
        assert_eq!(state.peek_pending_recovery(a.document_id), Some(a.clone()));

        assert_eq!(state.take_pending_recovery(a.document_id), Some(a.clone()));
        assert_eq!(state.take_pending_recovery(a.document_id), None, "consumed");
        assert_eq!(
            state.peek_pending_recovery(b.document_id),
            Some(b),
            "the other offer is untouched"
        );
    }

    #[test]
    fn a_path_lookup_finds_only_the_offer_that_names_it() {
        let state = AppState::default();
        state.set_pending_recovery([
            offer(1, Some("/p/Bracket.onecad"), 100),
            offer(2, None, 200), // never-saved: names no path
        ]);

        assert!(state.has_pending_recovery_for_path(Path::new("/p/Bracket.onecad")));
        assert!(!state.has_pending_recovery_for_path(Path::new("/p/Other.onecad")));
        assert_eq!(
            state
                .pending_recovery_for_path(Path::new("/p/Bracket.onecad"))
                .map(|o| o.document_id),
            Some(DocumentId(uuid::Uuid::from_u128(1)))
        );
    }

    /// A rescan replaces the set wholesale — an offer the user already resolved must
    /// not come back because a stale entry lingered.
    #[test]
    fn a_rescan_replaces_the_previous_set() {
        let state = AppState::default();
        state.set_pending_recovery([offer(1, None, 100)]);
        state.set_pending_recovery([offer(2, None, 200)]);
        assert_eq!(
            state.peek_pending_recovery(DocumentId(uuid::Uuid::from_u128(1))),
            None
        );
        assert!(state
            .peek_pending_recovery(DocumentId(uuid::Uuid::from_u128(2)))
            .is_some());
    }

    #[test]
    fn the_blur_flush_is_throttled() {
        let state = AppState::default();
        assert!(state.claim_blur_flush(), "the first blur flushes");
        assert!(
            !state.claim_blur_flush(),
            "alt-tab churn must not re-serialize the document per focus change"
        );
    }

    /// A panic elsewhere must not put crash recovery behind a poisoned lock — that
    /// would make the user's only copy of their work unreachable.
    #[test]
    fn a_poisoned_pending_lock_still_serves() {
        let state = Arc::new(AppState::default());
        state.set_pending_recovery([offer(1, Some("/p/a.onecad"), 100)]);

        let poisoner = state.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoner.services.pending_recovery_lock().lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        assert!(
            state.services.pending_recovery_lock().is_poisoned(),
            "precondition"
        );

        assert!(state
            .peek_pending_recovery(DocumentId(uuid::Uuid::from_u128(1)))
            .is_some());
        assert!(state.has_pending_recovery_for_path(Path::new("/p/a.onecad")));
    }
}

#[cfg(all(test, feature = "sidecar"))]
#[path = "state_ready_replay_tests.rs"]
mod ready_replay_tests;
