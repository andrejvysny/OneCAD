//! File intents resolve on the bounded service actor; application services own mutations.
use crate::{
    bridge::{Backend, Message},
    document_flow::{ExportFormat, Outcome, Request},
    path_policy::{PathPolicy, target_path},
    reason_text,
};
use onecad_app::{api, host::FileDialog};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
};
use tokio::sync::OwnedSemaphorePermit;

pub async fn execute(
    backend: &mut Backend,
    request: Request,
    permit: OwnedSemaphorePermit,
    sender: &mpsc::Sender<Message>,
) {
    tracing::info!(?request, "Native document request started");
    if let Request::Extension(request) = request {
        let result = crate::native_extensions::execute(backend, request)
            .await
            .map(Outcome::Extension);
        let _ = sender.send(Message::Document {
            result,
            _permit: permit,
        });
        backend.shared.wake();
        return;
    }
    let mut result = run(backend, request).await;
    backend.events.finish();
    crate::document_state::refresh(backend).await;
    if backend.startup_opened {
        match crate::services::load_ready_display(backend).await {
            Ok(captured) => {
                tracing::info!(document_id = %captured.projection.document_id, runtime_session = %captured.projection.runtime_session,
                    revision = captured.projection.revision, snapshot_id = %captured.context.snapshot_id.0, "Native document captured");
                backend.shared.publish_display(captured);
            }
            Err(error) => {
                tracing::warn!(%error, "Native document capture failed");
                crate::services::invalidate(
                    &backend.shared,
                    format!("Scene refresh failed: {error}"),
                );
                if let Ok(Outcome::Replaced { warning } | Outcome::Inserted { warning }) =
                    &mut result
                {
                    *warning = Some(match warning.take() {
                        Some(previous) => format!("{previous}; {error}"),
                        None => error,
                    });
                }
            }
        }
    }
    tracing::info!(?result, "Native document request finished");
    refresh_recents(backend);
    let _ = sender.send(Message::Document {
        result,
        _permit: permit,
    });
    backend.shared.wake();
}

/// One list per window, shared by active, parked and newly created hosts.
#[derive(Default)]
pub(crate) struct RecentProjects {
    refresh: Mutex<()>,
    current: Mutex<Arc<RecentSnapshot>>,
}

#[derive(Default)]
pub(crate) struct RecentSnapshot {
    pub generation: u64,
    pub entries: Vec<onecad_app::dto::RecentProjectDto>,
}

impl RecentProjects {
    pub fn snapshot(&self) -> Arc<RecentSnapshot> {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn refresh(&self, load: impl FnOnce() -> Vec<onecad_app::dto::RecentProjectDto>) {
        // Serialize read through publication so a slow previous read cannot win.
        // Frames only take the snapshot lock, never the lock held across disk I/O.
        let _refresh = self.refresh.lock().unwrap_or_else(|e| e.into_inner());
        let entries = load();
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if entries != current.entries {
            *current = Arc::new(RecentSnapshot {
                generation: current.generation + 1,
                entries,
            });
        }
    }
}

impl RecentSnapshot {
    pub fn path_for_menu(&self, generation: u64, index: u8) -> Option<&str> {
        // A queued menu click must never open the new occupant of an old row.
        if self.generation != generation {
            return None;
        }
        self.entries
            .get(usize::from(index))
            .map(|entry| entry.path.as_str())
    }
}

pub fn refresh_recents(backend: &Backend) {
    backend.shared.recents.refresh(|| {
        let root = backend.paths.documents.clone();
        let mut entries = onecad_app::recents::list(&backend.host);
        entries.retain(|entry| {
            Path::new(&entry.path).canonicalize().is_ok_and(|path| {
                backend.paths.policy == PathPolicy::Desktop || path.starts_with(&root)
            })
        });
        entries.truncate(10);
        for entry in &mut entries {
            entry.thumbnail = None;
            entry.has_recovery = backend
                .state
                .has_pending_recovery_for_path(Path::new(&entry.path));
        }
        entries
    });
}

async fn run(backend: &mut Backend, request: Request) -> Result<Outcome, String> {
    let recovery_ready = backend
        .shared
        .recovery
        .lock()
        .is_ok_and(|recovery| recovery.ready());
    if !recovery_ready {
        return Err("Resolve startup recovery before using file actions".into());
    }
    let (request, discard) = match request {
        Request::DiscardAndReplace(request)
            if matches!(
                *request,
                Request::New | Request::Open(_) | Request::Import(_)
            ) =>
        {
            let ticket = api::prepare_replacement_discard(&backend.state)
                .await
                .map_err(|error| error.to_string())?;
            (*request, Some(ticket))
        }
        Request::DiscardAndReplace(_) => {
            return Err("Discard requires a single document replacement intent".into());
        }
        request => (request, None),
    };
    let result = run_intent(backend, request).await;
    finish_discard(&backend.state, backend.host.clone(), discard, result).await
}

async fn finish_discard(
    state: &onecad_app::state::AppState,
    host: onecad_app::host::HostContext,
    discard: Option<api::ReplacementDiscard>,
    result: Result<Outcome, String>,
) -> Result<Outcome, String> {
    let mut outcome = result?;
    if let (Some(discard), Outcome::Replaced { warning }) = (discard, &mut outcome) {
        let projection = api::get_projection(state)
            .await
            .map_err(|error| error.to_string())?;
        if let Err(error) =
            api::discard_replaced_document(state, host, discard, &projection.runtime_session).await
        {
            let message = format!("Previous recovery retained: {error}");
            *warning = Some(warning.take().map_or_else(
                || message.clone(),
                |previous| format!("{previous}; {message}"),
            ));
        }
    }
    Ok(outcome)
}

async fn run_intent(backend: &mut Backend, request: Request) -> Result<Outcome, String> {
    if matches!(request, Request::Save { .. } | Request::Export(_))
        && api::get_document_state(&backend.state)
            .await
            .map_err(|error| error.to_string())?
            .runtime_session
            .is_empty()
    {
        return Err("Create or open a document before saving or exporting".into());
    }
    match request {
        Request::DiscardAndReplace(_) => Err("Nested discard replacement is unsupported".into()),
        Request::Extension(_) => Err("extension request reached file dispatcher".into()),
        Request::Save { save_as } => save(backend, save_as).await,
        Request::Export(format) => export(backend, format).await,
        Request::New => {
            api::new_document(&backend.state, backend.host.clone())
                .await
                .map_err(|e| e.to_string())?;
            backend.startup_opened = true;
            Ok(Outcome::Replaced { warning: None })
        }
        Request::Open(path) => {
            let path = match path {
                Some(path) => Some(path),
                None => api::open_file_dialog(backend.host.clone())
                    .await
                    .map_err(|e| e.to_string())?
                    .map(PathBuf::from),
            };
            let Some(path) = path else {
                return Ok(Outcome::Cancelled);
            };
            open(backend, &path, false).await
        }
        Request::Import(path) => {
            let path = match path {
                Some(path) => path,
                None => match api::import_file_dialog(backend.host.clone()).await {
                    Ok(Some(path)) => PathBuf::from(path),
                    Ok(None) => return Ok(Outcome::Cancelled),
                    Err(e) => return Err(e.to_string()),
                },
            };
            open(backend, &path, true).await
        }
        Request::InsertStep => insert_step(backend).await,
    }
}

/// Mutates the active document through the application lane; its regen is awaited
/// like any edit so the display capture that follows sees the inserted bodies.
async fn insert_step(backend: &mut Backend) -> Result<Outcome, String> {
    let before = api::get_projection(&backend.state)
        .await
        .map_err(|e| e.to_string())?;
    if before.runtime_session.is_empty() {
        return Err("Open a document before inserting a STEP file".into());
    }
    backend.events.begin(crate::event_mailbox::Expected::Known {
        session: before.runtime_session,
        revision: before.revision + 1,
    });
    let Some(projection) = api::insert_step(&backend.state, backend.host.clone())
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(Outcome::Cancelled);
    };
    backend
        .events
        .retarget(&projection.runtime_session, projection.revision);
    let regen = match crate::services::wait_regen(
        backend,
        &projection.runtime_session,
        projection.revision,
    )
    .await
    {
        Ok(completion) if matches!(completion.outcome.as_str(), "published" | "noop") => None,
        Ok(completion) => Some(format!(
            "STEP file inserted; regeneration {}",
            completion.outcome
        )),
        Err(error) => Some(format!("STEP file inserted; geometry unavailable: {error}")),
    };
    let earlier: std::collections::HashSet<_> = before.features.iter().map(|f| &f.id).collect();
    let inserted = projection
        .features
        .iter()
        .filter(|f| !earlier.contains(&f.id));
    Ok(Outcome::Inserted {
        warning: joined(regen.into_iter().chain(reason_text::import_loss(inserted))),
    })
}

fn joined(messages: impl Iterator<Item = String>) -> Option<String> {
    let messages: Vec<_> = messages.collect();
    (!messages.is_empty()).then(|| messages.join("; "))
}

async fn open(backend: &mut Backend, source: &Path, import: bool) -> Result<Outcome, String> {
    let extension = source
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let step = import && matches!(extension.as_str(), "step" | "stp");
    if !step && extension != "onecad" {
        return Err("Open supports .onecad; Import supports .onecad, .step and .stp".into());
    }
    // Check the original as well as its QA copy so copying cannot evade recovery protection.
    if backend.state.has_pending_recovery_for_path(source) {
        return Err("Resolve pending recovery before opening this document".into());
    }
    // The isolated QA copy gets a fresh path, so ownership is decided on the source.
    if let Some(host) = backend
        .state
        .services()
        .reservations()
        .path_owner(source)
        .filter(|host| *host != backend.state.host_id())
    {
        return Ok(Outcome::AlreadyOpen { host });
    }
    let before = api::get_projection(&backend.state)
        .await
        .map_err(|e| e.to_string())?;
    backend
        .events
        .begin(crate::event_mailbox::Expected::Replacement {
            previous: before.runtime_session,
        });
    let path = if step {
        source.to_owned()
    } else {
        backend.paths.open_source(source)?
    };
    let notices = match replace_from_path(backend, &path, step).await {
        Err(onecad_app::error::ApiError::DuplicateDocument { host, .. }) => {
            return Ok(Outcome::DuplicateDocument { host });
        }
        Err(onecad_app::error::ApiError::AlreadyOpen { host, .. }) => {
            return Ok(Outcome::AlreadyOpen { host });
        }
        Err(error) => return Err(error.to_string()),
        Ok(notices) => notices,
    };
    if path != source {
        // The source is what the user opened: it stays owned while the copy is open.
        backend.state.add_claim(
            backend
                .state
                .claim_path(source)
                .map_err(|e| e.to_string())?,
        );
    }
    if path != source {
        onecad_app::recents::relocate(&backend.host, source, &path);
    }
    backend.startup_opened = true;
    let mut outcome = replacement_outcome(backend).await?;
    if let Outcome::Replaced { warning } = &mut outcome {
        let loss = if step {
            let imported = api::get_projection(&backend.state).await;
            imported.map_or(None, |p| reason_text::import_loss(&p.features))
        } else {
            None
        };
        *warning = joined(warning.take().into_iter().chain(notices).chain(loss));
    }
    Ok(outcome)
}

async fn replace_from_path(
    backend: &Backend,
    path: &Path,
    step: bool,
) -> Result<Vec<String>, onecad_app::error::ApiError> {
    let snapshot = if step {
        api::import_step(
            &backend.state,
            backend.host.clone(),
            path.to_string_lossy().into_owned(),
        )
        .await
    } else {
        api::open_assembly_document(
            &backend.state,
            backend.host.clone(),
            path.to_string_lossy().into_owned(),
            None,
        )
        .await
    }?;
    Ok(snapshot.notices)
}

async fn replacement_outcome(backend: &mut Backend) -> Result<Outcome, String> {
    let projection = api::get_projection(&backend.state)
        .await
        .map_err(|e| e.to_string())?;
    backend
        .events
        .retarget(&projection.runtime_session, projection.revision);
    let warning = match crate::services::wait_regen(
        backend,
        &projection.runtime_session,
        projection.revision,
    )
    .await
    {
        Ok(completion) if matches!(completion.outcome.as_str(), "published" | "noop") => None,
        Ok(completion) => Some(format!(
            "Document opened; regeneration {}",
            completion.outcome
        )),
        Err(error) => Some(format!("Document opened; geometry unavailable: {error}")),
    };
    Ok(Outcome::Replaced { warning })
}

async fn save(backend: &Backend, save_as: bool) -> Result<Outcome, String> {
    save_with_policy(
        &backend.state,
        backend.host.clone(),
        backend.paths.policy,
        &backend.paths.documents,
        save_as,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn save_to_qa(
    state: &onecad_app::state::AppState,
    host: onecad_app::host::HostContext,
    documents: &Path,
    save_as: bool,
) -> Result<Outcome, String> {
    save_with_policy(state, host, PathPolicy::Qa, documents, save_as).await
}

async fn save_with_policy(
    state: &onecad_app::state::AppState,
    host: onecad_app::host::HostContext,
    policy: PathPolicy,
    documents: &Path,
    save_as: bool,
) -> Result<Outcome, String> {
    let current = state
        .runtime
        .lock()
        .await
        .as_ref()
        .and_then(|runtime| runtime.path().map(Path::to_owned));
    let needs_path = current
        .as_ref()
        .is_none_or(|path| target_path(policy, documents, path).is_err());
    let target = if save_as || needs_path {
        let request = save_dialog(state, current.as_deref()).await;
        let paths = host.dialogs.pick(request).await;
        let Some(path) = paths.first() else {
            return Ok(Outcome::Cancelled);
        };
        PathBuf::from(path)
    } else {
        current.ok_or("No save path")?
    };
    let target = target_path(policy, documents, &target)?;
    if !target
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("onecad"))
    {
        return Err("Save requires a .onecad filename".into());
    }
    api::save_document(
        state,
        host.clone(),
        Some(target.to_string_lossy().into_owned()),
        None,
    )
    .await
    .map(Outcome::Saved)
    .map_err(|e| e.to_string())
}

async fn save_dialog(state: &onecad_app::state::AppState, current: Option<&Path>) -> FileDialog {
    let runtime = state.runtime.lock().await;
    let title = runtime.as_ref().map_or("", |runtime| runtime.title());
    let mut request = FileDialog::new("OneCAD", &["onecad"], true);
    request.suggested_filename = Some(save_filename(current, title));
    request
}

fn save_filename(current: Option<&Path>, title: &str) -> String {
    let mut name = current
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .unwrap_or(title)
        .trim();
    while let Some((stem, extension)) = name.rsplit_once('.') {
        if !extension.eq_ignore_ascii_case("onecad") {
            break;
        }
        name = stem;
    }
    export_filename(name, "onecad")
}

async fn export(backend: &Backend, format: ExportFormat) -> Result<Outcome, String> {
    let (label, extension) = match format {
        ExportFormat::Step => ("STEP", "step"),
        ExportFormat::Stl => ("STL", "stl"),
        ExportFormat::Obj => ("OBJ", "obj"),
        ExportFormat::ThreeMf => ("3MF", "3mf"),
    };
    let request = export_dialog(&backend.state, label, extension).await;
    let paths = backend.host.dialogs.pick(request).await;
    let Some(path) = paths.first() else {
        return Ok(Outcome::Cancelled);
    };
    let path = backend.paths.target(Path::new(path))?;
    validate_export_extension(format, &path)?;
    export_to(&backend.state, backend.host.clone(), format, &path).await
}

/// Exports to a validated destination; a refusal reads as its presented reason.
async fn export_to(
    state: &onecad_app::state::AppState,
    host: onecad_app::host::HostContext,
    format: ExportFormat,
    path: &Path,
) -> Result<Outcome, String> {
    let target = Some(path.to_string_lossy().into_owned());
    let result = match format {
        ExportFormat::Step => api::export_step_file(state, host, target).await,
        ExportFormat::Stl => api::export_stl_file(state, host, target).await,
        ExportFormat::Obj => api::export_obj_file(state, host, target).await,
        ExportFormat::ThreeMf => api::export_3mf_file(state, host, target).await,
    }
    .map_err(|e| crate::reason_text::api_error(&e))?;
    Ok(result.map_or(Outcome::Cancelled, |path| {
        Outcome::Exported(PathBuf::from(path))
    }))
}

async fn export_dialog(
    state: &onecad_app::state::AppState,
    label: &str,
    extension: &str,
) -> FileDialog {
    let runtime = state.runtime.lock().await;
    let title = runtime.as_ref().map_or("", |runtime| runtime.title());
    let label = if extension == "step"
        && runtime
            .as_ref()
            .is_some_and(|runtime| runtime.has_assembly_occurrences())
    {
        "STEP posed solids (mm; no hierarchy, joints or appearance)"
    } else {
        label
    };
    let mut request = FileDialog::new(label, &[extension], true);
    request.suggested_filename = Some(export_filename(title, extension));
    request
}

fn export_filename(title: &str, extension: &str) -> String {
    let title = title.trim();
    let title = if title.is_empty() { "Untitled" } else { title };
    let name: String = title
        .chars()
        .map(|character| match character {
            '/' | '\\' | ':' => '_',
            character if character.is_control() => '_',
            character => character,
        })
        .collect();
    format!("{name}.{extension}")
}

fn validate_export_extension(format: ExportFormat, path: &Path) -> Result<(), String> {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let valid = match format {
        ExportFormat::Step => matches!(extension.as_str(), "step" | "stp"),
        ExportFormat::Stl => extension == "stl",
        ExportFormat::Obj => extension == "obj",
        ExportFormat::ThreeMf => extension == "3mf",
    };
    if valid {
        Ok(())
    } else {
        Err("Export filename extension must match the selected format".into())
    }
}

#[cfg(test)]
fn confined_target(documents: &Path, target: &Path) -> Result<PathBuf, String> {
    target_path(PathPolicy::Qa, documents, target)
}

pub(crate) fn copy_for_open(documents: &Path, source: &Path) -> Result<PathBuf, String> {
    let source = source.canonicalize().map_err(|e| e.to_string())?;
    let documents = documents.canonicalize().map_err(|e| e.to_string())?;
    if source.starts_with(&documents) {
        return crate::imported_documents::migrate(&documents, &source);
    }
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    let target = documents.join(format!("{stem}-{}.onecad", uuid::Uuid::new_v4()));
    let limit = onecad_core::io::container::MAX_TOTAL_BYTES;
    let input = fs::File::open(&source).map_err(|e| e.to_string())?;
    let metadata = input.metadata().map_err(|e| e.to_string())?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err("QA project copy exceeds container admission limits".into());
    }
    let mut output = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&target)
        .map_err(|e| e.to_string())?;
    let result =
        std::io::copy(&mut std::io::Read::take(input, limit + 1), &mut output).and_then(|bytes| {
            if bytes > limit {
                Err(std::io::Error::other(
                    "QA project copy exceeds container admission limits",
                ))
            } else {
                Ok(bytes)
            }
        });
    if let Err(error) = result {
        let _ = fs::remove_file(&target);
        return Err(error.to_string());
    }
    Ok(target)
}

#[cfg(test)]
#[path = "document_services_tests.rs"]
mod tests;
