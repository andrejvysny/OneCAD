//! Lifecycle reads must remain available when geometry cannot be projected.

use tokio::sync::Mutex;

use crate::{
    document_runtime::DocumentRuntime,
    dto::DocumentState,
    error::ApiError,
    host::{AppEvent, HostContext},
    state::AppState,
};

const MAX_TITLE_BYTES: usize = 4096;
const MAX_PATH_BYTES: usize = 32768;

/// Reads only authoritative lifecycle fields under the document runtime lock.
pub async fn get_document_state(state: &AppState) -> Result<DocumentState, ApiError> {
    let guard = state.runtime.lock().await;
    Ok(guard.as_ref().map(state_of).unwrap_or_default())
}

/// Pushes the lifecycle state when the rebind after a publish refused ids, and
/// once more when a later one leaves none refused. That rebind ends after the
/// publish events went out, so a host that already read the state would otherwise
/// show or keep the notice until the user's next action.
pub(crate) async fn emit_refused_anchors(
    runtime: &Mutex<Option<DocumentRuntime>>,
    host: &HostContext,
) {
    let state = {
        let mut guard = runtime.lock().await;
        guard
            .as_mut()
            .and_then(|runtime| runtime.refused_notice_changed().then(|| state_of(runtime)))
    };
    if let Some(state) = state {
        let _ = host.emit(AppEvent::DocumentState(state));
    }
}

fn state_of(runtime: &DocumentRuntime) -> DocumentState {
    DocumentState {
        document_id: runtime.document_id(),
        runtime_session: runtime.runtime_session(),
        revision: runtime.revision().0,
        dirty: runtime.is_dirty(),
        title: bounded_text(runtime.title(), MAX_TITLE_BYTES),
        path: runtime
            .path()
            .map(|path| bounded_text(&path.to_string_lossy(), MAX_PATH_BYTES)),
        notices: runtime.document_notices(),
    }
}

/// The steps since the last save, for a close prompt. Empty when nothing is open.
pub async fn unsaved_changes(
    state: &AppState,
) -> Result<crate::document_runtime::UnsavedChanges, ApiError> {
    let guard = state.runtime.lock().await;
    Ok(guard
        .as_ref()
        .map(crate::document_runtime::DocumentRuntime::unsaved_changes)
        .unwrap_or_default())
}

fn bounded_text(value: &str, limit: usize) -> String {
    let mut end = value.len().min(limit);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

#[cfg(test)]
mod tests;
