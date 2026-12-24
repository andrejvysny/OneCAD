//! The registry of a host built without the guest runtime (iPadOS). A workspace
//! build turns `sandbox` on, so run this with `--no-default-features`
//! (scripts/tests/ios-dependencies.test.sh).
#![cfg(not(feature = "sandbox"))]
use onecad_extension_host::{api, ExtensionRegistry, HostError, PackageState};
use std::{fs, path::Path};

const ID: &str = "test.addon";
const COMMAND: &str = "test.addon.send";

fn write_package(directory: &Path) {
    fs::create_dir_all(directory).unwrap();
    let manifest = serde_json::json!({
        "schema_version": api::SCHEMA_VERSION, "id": ID, "name": "Test", "version": "1.0",
        "runtime": "portable_component", "entry": "extension.wasm",
        "contributions": {"commands": [{"id": COMMAND, "title": "Send", "locations": ["menu"]}]}
    });
    fs::write(
        directory.join("manifest.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(directory.join("extension.wasm"), b"\0asm").unwrap();
}

fn is_unavailable<T>(result: Result<T, HostError>) -> bool {
    matches!(result, Err(HostError::Unavailable(_)))
}

#[test]
fn an_empty_catalog_opens_and_refreshes() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = ExtensionRegistry::open(root.path().join("extensions")).unwrap();
    registry.refresh().unwrap();
    assert!(registry.packages().is_empty());
    assert!(registry.commands().is_empty());
    assert!(registry.discovery_errors().is_empty());
}

#[test]
fn a_guest_package_is_refused_without_installing_files() {
    let directory = tempfile::tempdir().unwrap();
    let (source, root) = (
        directory.path().join("source"),
        directory.path().join("root"),
    );
    write_package(&source);
    let mut registry = ExtensionRegistry::open(&root).unwrap();
    assert!(is_unavailable(registry.install_package(&source)));
    assert!(registry.packages().is_empty());
    assert!(!root.join(ID).exists());
}

/// A profile written by a host with the runtime keeps its packages and approvals.
#[test]
fn refusing_to_run_a_guest_leaves_its_saved_approval_untouched() {
    let root = tempfile::tempdir().unwrap();
    write_package(&root.path().join(ID));
    let fingerprint = ExtensionRegistry::open(root.path()).unwrap().packages()[0]
        .fingerprint
        .clone();
    let store = root.path().join(".approvals.json");
    let saved = serde_json::json!({ID: {"enabled": true, "failure": null, "approval": {
        "fingerprint": fingerprint, "capabilities": [], "applications": [], "trust_native": false
    }}});
    fs::write(&store, serde_json::to_vec(&saved).unwrap()).unwrap();

    let mut registry = ExtensionRegistry::open(root.path()).unwrap();
    assert_eq!(registry.packages()[0].state, PackageState::Enabled);
    let before = fs::read(&store).unwrap();
    let context = api::CommandContext {
        has_document: true,
        has_selection: true,
    };
    assert!(is_unavailable(registry.execute(COMMAND, &context)));
    assert_eq!(registry.packages()[0].state, PackageState::Enabled);
    assert_eq!(fs::read(&store).unwrap(), before);
}
