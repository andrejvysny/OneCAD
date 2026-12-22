//! ONECAD-540: a STEP file that loses surface geometry says so in the status line and
//! on the import's inspector row, through the real worker.
use crate::{
    diagnostics::{FileAction, Source, State},
    document_flow::Request,
    headless_app_tests::Headless,
};
use std::path::PathBuf;

const LOSS: &str = "STEP import kept only solids and skipped surface geometry: transferred \
                    shape 1: omitted 1 open shell(s) and 0 free face(s); only solids are imported";

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../onecad-app/tests/fixtures")
        .join(name)
}

fn bodies(app: &crate::app::App) -> usize {
    let display = app.doc.display.as_ref();
    display.map_or(0, |display| display.projection.bodies.len())
}

fn insert(host: &mut Headless, name: &str, expected_bodies: usize) {
    let path = fixture(name).to_string_lossy().into_owned();
    *host.dialogs.0.lock().unwrap() = Some(path);
    host.app.document_request(Request::InsertStep);
    host.until("inserted bodies", |app| {
        !app.busy() && bodies(app) == expected_bodies
    });
}

#[test]
fn an_import_that_skips_an_open_shell_warns_and_a_clean_one_does_not() {
    let mut host = Headless::with_document();
    for (name, count, status, state) in [
        ("solid_and_open_shell.step", 1, LOSS, State::Warning),
        ("colored_boxes.step", 2, "Document opened", State::Succeeded),
    ] {
        host.app
            .document_request(Request::Import(Some(fixture(name))));
        host.until("imported bodies", |app| !app.busy() && bodies(app) == count);
        assert_eq!(host.app.doc.status, status, "{name}");
        assert!(
            host.app
                .doc
                .diagnostics
                .contains(Source::File(FileAction::Import), state, ""),
            "{name}"
        );
    }
}

#[test]
fn an_insert_warns_about_its_own_file_only_and_its_row_keeps_the_text() {
    let mut host = Headless::with_document();
    insert(&mut host, "solid_and_open_shell.step", 1);
    assert_eq!(host.app.doc.status, LOSS);
    let row = host.app.doc.display.as_ref().unwrap().projection.features[0].clone();
    assert_eq!(
        crate::reason_text::feature_advisory(&row).as_deref(),
        Some(LOSS)
    );

    insert(&mut host, "colored_boxes.step", 3);
    assert_eq!(host.app.doc.status, "STEP file inserted");
}
