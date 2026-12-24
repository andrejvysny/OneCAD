//! Starting the host logging installs the crash lane. The subscriber and the panic
//! hook are process-wide, so this suite owns its process and holds one test.
use onecad_app::logging::init_with_default_directory;
use std::panic::{catch_unwind, set_hook, take_hook};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

static PREVIOUS_HOOK_CALLS: AtomicUsize = AtomicUsize::new(0);

fn panic_records(log: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|record: &serde_json::Value| record["target"] == "panic")
        .collect()
}

#[test]
fn a_contained_panic_is_logged_once_and_still_reaches_its_guard() {
    std::env::remove_var("ONECAD_LOG_DIR");
    std::env::remove_var("RUST_LOG");
    let default = take_hook();
    set_hook(Box::new(move |info| {
        let payload = info.payload().downcast_ref::<String>();
        if payload.is_some_and(|text| text.starts_with("frame ")) {
            PREVIOUS_HOOK_CALLS.fetch_add(1, SeqCst);
        } else {
            default(info);
        }
    }));
    let directory = tempfile::tempdir().unwrap();
    let guard = init_with_default_directory(directory.path());
    // The iPad host can create its app a second time in one process.
    let _recreated = init_with_default_directory(&directory.path().join("again"));

    for call in 1..=2 {
        // The guard of the iPad C ABI: it needs the payload for `last_error`.
        let payload = catch_unwind(move || panic!("frame {call} failed")).unwrap_err();
        assert_eq!(
            payload.downcast_ref::<String>().unwrap(),
            &format!("frame {call} failed")
        );
        assert_eq!(PREVIOUS_HOOK_CALLS.load(SeqCst), call);
    }

    drop(guard);
    let records = panic_records(&directory.path().join("dev.jsonl"));
    assert_eq!(records.len(), 2, "one record per panic: {records:?}");
    assert_eq!(records[0]["payload"], "frame 1 failed");
    assert_eq!(records[1]["payload"], "frame 2 failed");
    assert!(records[0]["location"]
        .as_str()
        .unwrap()
        .contains("panic_hook.rs"));
    assert!(!records[0]["backtrace"].as_str().unwrap().is_empty());
}
