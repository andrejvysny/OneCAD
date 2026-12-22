//! ONECAD-391A on the production worker: every file export replaces its target
//! by rename, so the previous file is never truncated or rewritten in place.
//!
//! A hard link to the old target is the witness: an in-place write shows through
//! it, a replacement leaves it holding the old bytes.
#![cfg(unix)]
#[allow(dead_code)]
#[path = "native_plate_support/host.rs"]
mod host;

use host::Harness;
use onecad_app::{api, error::ApiError};
use std::{
    io::Read,
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
};

const OLD: &[u8] = b"previous export";
const FORMATS: [&str; 4] = ["step", "stl", "obj", "3mf"];

async fn plate(root: &Path) -> Harness {
    host::required_worker();
    let harness = Harness::new(&root.join("host")).await;
    let document = root.join("plate.onecad");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/qa_plate_hole.onecad");
    std::fs::copy(fixture, &document).unwrap();
    api::open_document(&harness.state, harness.host.clone(), text(&document), None)
        .await
        .unwrap();
    let opened = harness.projection().await;
    harness.settled(&opened).await;
    harness
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

async fn export(h: &Harness, format: &str, path: &Path) -> Result<Option<String>, ApiError> {
    let (host, path) = (h.host.clone(), Some(text(path)));
    match format {
        "step" => api::export_step_file(&h.state, host, path).await,
        "stl" => api::export_stl_file(&h.state, host, path).await,
        "obj" => api::export_obj_file(&h.state, host, path).await,
        "3mf" => api::export_3mf_file(&h.state, host, path).await,
        other => panic!("unknown format {other}"),
    }
}

/// Opens the written file with a reader that does not share the exporter's code.
async fn assert_opens(h: &Harness, format: &str, path: &Path) {
    let bytes = std::fs::read(path).unwrap();
    match format {
        "step" => {
            let step = h.state.step_import().inspect_step(path, false).await;
            assert_eq!(step.unwrap().solid_count, 1);
            let text = String::from_utf8(bytes).unwrap();
            assert!(!text.contains(".onecad-export-"), "staged name leaked");
        }
        "stl" => {
            let triangles = u32::from_le_bytes(bytes[80..84].try_into().unwrap()) as usize;
            assert!(triangles >= 12);
            assert_eq!(bytes.len(), 84 + 50 * triangles);
        }
        "obj" => {
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.lines().filter(|l| l.starts_with("v ")).count() >= 8);
            assert!(text.lines().filter(|l| l.starts_with("f ")).count() >= 12);
        }
        _ => {
            let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
            let mut model = String::new();
            let mut part = archive.by_name("3D/3dmodel.model").unwrap();
            part.read_to_string(&mut model).unwrap();
            assert!(model.ends_with("</model>"));
        }
    }
}

fn names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Compared as a bool: a failure must not print a whole export.
fn holds_old(path: &Path) -> bool {
    std::fs::read(path).unwrap() == OLD
}

fn mode(path: &Path) -> u32 {
    path.metadata().unwrap().permissions().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

/// An empty directory holding `old.<format>` and its hard-linked witness.
fn occupied(root: &Path, name: &str, format: &str) -> (PathBuf, PathBuf) {
    let directory = root.join(name);
    std::fs::create_dir(&directory).unwrap();
    let target = directory.join(format!("old.{format}"));
    let witness = root.join(format!("{name}.witness"));
    std::fs::write(&target, OLD).unwrap();
    std::fs::hard_link(&target, &witness).unwrap();
    (target, witness)
}

#[tokio::test(flavor = "multi_thread")]
async fn success_replaces_the_target_and_keeps_its_mode() {
    let area = tempfile::tempdir().unwrap();
    let h = plate(area.path()).await;
    let before = h.projection().await;
    let mut rewritten = Vec::new();
    for format in FORMATS {
        let (target, witness) = occupied(area.path(), &format!("my {format} files"), format);
        set_mode(&target, 0o640);
        assert_eq!(
            export(&h, format, &target).await.unwrap(),
            Some(text(&target))
        );
        if !holds_old(&witness) {
            rewritten.push(format);
        }
        assert_opens(&h, format, &target).await;
        assert_eq!(mode(&target), 0o640, "{format}: existing mode");
        let directory = target.parent().unwrap();
        assert_eq!(names(directory), [format!("old.{format}")]);

        // A new file gets what any other program would create here.
        let fresh = directory.join(format!("fresh.{format}"));
        let plain = directory.join("plain");
        std::fs::write(&plain, b"").unwrap();
        export(&h, format, &fresh).await.unwrap();
        assert_eq!(mode(&fresh), mode(&plain), "{format}: default mode");
        assert_opens(&h, format, &fresh).await;
    }
    assert!(rewritten.is_empty(), "written in place: {rewritten:?}");
    assert_eq!(h.projection().await, before, "export is not an edit");
    h.close().await;
}

/// The service writes through a symlink, as it did before: the link stays a link
/// and the file it names is replaced. (The desktop path policy refuses symlinked
/// destinations before this point.)
#[tokio::test(flavor = "multi_thread")]
async fn a_symlinked_target_is_replaced_at_its_destination() {
    let area = tempfile::tempdir().unwrap();
    let h = plate(area.path()).await;
    let mut rewritten = Vec::new();
    for format in FORMATS {
        let (target, witness) = occupied(area.path(), format, format);
        let links = area.path().join(format!("{format}-links"));
        std::fs::create_dir(&links).unwrap();
        let link = links.join(format!("link.{format}"));
        symlink(format!("../{format}/old.{format}"), &link).unwrap();
        export(&h, format, &link).await.unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        if !holds_old(&witness) {
            rewritten.push(format);
        }
        assert_opens(&h, format, &target).await;

        let missing = target.with_file_name(format!("missing.{format}"));
        let dangling = links.join(format!("dangling.{format}"));
        symlink(&missing, &dangling).unwrap();
        export(&h, format, &dangling).await.unwrap();
        assert_opens(&h, format, &missing).await;

        let looped = links.join(format!("loop.{format}"));
        symlink(&looped, &looped).unwrap();
        assert!(export(&h, format, &looped).await.is_err());
        assert_eq!(names(&links).len(), 3, "{format}: no temporary by the link");
        assert_eq!(names(target.parent().unwrap()).len(), 2);
    }
    assert!(rewritten.is_empty(), "written in place: {rewritten:?}");
    h.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_destination_keeps_the_old_file() {
    let area = tempfile::tempdir().unwrap();
    let h = plate(area.path()).await;
    let before = h.projection().await;
    for format in FORMATS {
        let (target, _) = occupied(area.path(), format, format);
        let directory = target.parent().unwrap().to_path_buf();
        // Replacement needs the directory, so an unwritable one is an error even
        // though the file itself could be truncated in place.
        set_mode(&directory, 0o555);
        let refused = export(&h, format, &target).await;
        set_mode(&directory, 0o755);
        assert!(
            matches!(refused, Err(ApiError::Io(_))),
            "{format}: {refused:?}"
        );
        assert!(holds_old(&target), "{format}: old file");

        // Rename ignores the target's own mode; a read-only file stays refused.
        set_mode(&target, 0o444);
        let refused = export(&h, format, &target).await;
        assert!(refused.is_err(), "{format}: read-only target");
        assert!(holds_old(&target), "{format}: old file");

        assert!(export(&h, format, &directory).await.is_err());
        assert!(export(&h, format, &directory.join("no/such.dir"))
            .await
            .is_err());
        assert_eq!(names(&directory), [format!("old.{format}")]);
    }
    assert_eq!(h.projection().await, before);
    h.close().await;
}
