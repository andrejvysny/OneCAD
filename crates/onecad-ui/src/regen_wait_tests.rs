//! The host's regen waiter when the job it waits for was cancelled (ONECAD-547).
//! A skipped job emits nothing and a begun one emits `superseded`: the waiter ends
//! on the successor, or on shutdown when there is none.
use super::*;
use crate::bridge::{BackendEvent, EventMailbox, Shared};

async fn backend(root: &Path) -> Backend {
    let (state, host) = test_document(root).await;
    let paths = crate::qa::QaPaths::from_args(
        ["--qa-root".into(), root.join("qa").into_os_string()].into_iter(),
    )
    .unwrap();
    Backend {
        state: Arc::new(state),
        host,
        paths,
        events: Arc::new(EventMailbox::default()),
        shared: Arc::new(Shared::new(
            egui::Context::default(),
            onecad_render::PreparationBudget::cpu_validation(),
        )),
        startup_opened: false,
        scene_revision: 0,
        previous_scene: None,
    }
}

fn terminal(source_revision: u64, outcome: &str) -> BackendEvent {
    BackendEvent::Regen(onecad_app::dto::RegenFinished {
        runtime_session: "open".into(),
        revision: source_revision,
        source_revision,
        worker_unavailable: false,
        outcome: outcome.into(),
        message: None,
        diagnostics: vec![],
        failed_steps: vec![],
        repair_steps: vec![],
        affected_bodies: Default::default(),
    })
}

#[tokio::test]
async fn a_superseded_commit_ends_on_its_successor() {
    let area = tempfile::tempdir().unwrap();
    let mut backend = backend(area.path()).await;
    let events = backend.events.clone();
    let wait = crate::services::wait_regen(&mut backend, "open", 7);
    tokio::pin!(wait);
    events.emit(terminal(7, "superseded")).unwrap();
    assert!(futures_pending(wait.as_mut()).await, "not its own terminal");
    events.emit(terminal(8, "published")).unwrap();
    assert_eq!(wait.await.unwrap().source_revision, 8);
}

#[tokio::test]
async fn shutdown_ends_a_wait_nobody_will_answer() {
    let area = tempfile::tempdir().unwrap();
    let mut backend = backend(area.path()).await;
    let shared = backend.shared.clone();
    let wait = crate::services::wait_regen(&mut backend, "open", 7);
    tokio::pin!(wait);
    assert!(futures_pending(wait.as_mut()).await);
    shared.shutdown.notify_one();
    assert!(wait.await.unwrap_err().contains("shutdown"));
}

/// Polls once and reports whether the future is still pending.
async fn futures_pending<F: Future>(mut future: std::pin::Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| std::task::Poll::Ready(future.as_mut().poll(cx).is_pending())).await
}
