//! ONECAD-540: surface geometry a STEP read skipped reaches the host on the import's
//! own feature row, in both STEP lanes, with the worker's type and count.

use super::*;
use onecad_core::regen::{Diagnostic, Severity};

const OMITTED: &str = "omitted 1 open shell(s) and 0 free face(s)";

fn copied(root: &Path, name: &str) -> PathBuf {
    let copy = root.join(name);
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name),
        &copy,
    )
    .unwrap();
    copy
}

/// The omissions of the newest `ImportStep` row.
fn omissions(projection: &DocumentProjection) -> Vec<Diagnostic> {
    let row = projection
        .features
        .iter()
        .rfind(|feature| feature.op_type == "ImportStep")
        .expect("an import row");
    row.diagnostics
        .iter()
        .filter(|d| d.code == "STEP_GEOMETRY_OMITTED")
        .cloned()
        .collect()
}

fn assert_named(projection: &DocumentProjection) {
    let omitted = omissions(projection);
    assert_eq!(omitted.len(), 1, "{omitted:?}");
    assert_eq!(omitted[0].severity, Severity::Warning);
    assert!(omitted[0].message.contains(OMITTED), "{omitted:?}");
}

impl Harness {
    /// The projection event the host received for `revision` of `session`.
    fn projected(&self, source: &DocumentProjection) -> DocumentProjection {
        let events = self.events.0.lock().unwrap();
        events
            .iter()
            .find_map(|event| match event {
                AppEvent::ProjectionUpdated(p)
                    if p.runtime_session == source.runtime_session
                        && p.features.len() == source.features.len() =>
                {
                    Some(p.clone())
                }
                _ => None,
            })
            .expect("the lane emits its projection")
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn importing_a_solid_beside_an_open_shell_names_the_loss() {
    if !worker_available() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let h = Harness::new(&root.path().join("host")).await;
    let mixed = copied(root.path(), "solid_and_open_shell.step");
    api::import_step(
        &h.state,
        h.host.clone(),
        mixed.to_string_lossy().into_owned(),
    )
    .await
    .unwrap();
    let imported = h.projection().await;
    assert_named(&imported);
    assert_named(&h.projected(&imported));
    // The regen replays the converted solids, so its own result cannot repeat it.
    let settled = h.settled(&imported).await;
    assert_eq!(settled.bodies.len(), 1, "surfaces never become bodies");
    assert_named(&settled);

    let clean = copied(root.path(), "colored_boxes.step");
    api::import_step(
        &h.state,
        h.host.clone(),
        clean.to_string_lossy().into_owned(),
    )
    .await
    .unwrap();
    let clean = h.projection().await;
    assert_eq!(
        omissions(&clean),
        vec![],
        "a solids-only file loses nothing"
    );
    assert_eq!(omissions(&h.settled(&clean).await), vec![]);
    h.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inserting_a_solid_beside_an_open_shell_names_the_loss_through_history() {
    if !worker_available() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let h = Harness::new(&root.path().join("host")).await;
    api::new_document(&h.state, h.host.clone()).await.unwrap();
    h.ready().await;

    h.pick(&copied(root.path(), "colored_boxes.step"));
    let clean = api::insert_step(&h.state, h.host.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(omissions(&clean), vec![]);
    h.settled(&clean).await;

    h.pick(&copied(root.path(), "solid_and_open_shell.step"));
    let inserted = api::insert_step(&h.state, h.host.clone())
        .await
        .unwrap()
        .unwrap();
    assert_named(&inserted);
    assert_named(&h.projected(&inserted));
    assert_named(&h.settled(&inserted).await);

    // The row, and so its warning, goes with the import and comes back with it.
    let undone = api::undo(&h.state, h.host.clone()).await.unwrap();
    assert_eq!(omissions(&undone), vec![]);
    h.settled(&undone).await;
    let redone = api::redo(&h.state, h.host.clone()).await.unwrap();
    assert_named(&redone);
    h.settled(&redone).await;
    h.close().await;
}
