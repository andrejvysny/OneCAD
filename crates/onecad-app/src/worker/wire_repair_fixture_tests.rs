//! ONECAD-31: the canonical `needsRepair` payloads read through the production
//! readers.
//!
//! The harnesses match an `expect` as a SUBSET of the worker's frame, so a fixture
//! may leave out a field Rust requires and still pass both lanes. Here the expected
//! payload itself is the input, so it has to be a payload Rust accepts.

use super::*;

/// `(name, text, needsRepair items it pins)`.
const FIXTURES: [(&str, &str, usize); 6] = [
    (
        "chamfer_reference_face_legacy_needsrepair",
        include_str!(
            "../../../../protocol/fixtures/chamfer_reference_face_legacy_needsrepair.ndjson"
        ),
        4,
    ),
    (
        "resolve_refs",
        include_str!("../../../../protocol/fixtures/resolve_refs.ndjson"),
        1,
    ),
    (
        "resolve_refs_snapshot_echo",
        include_str!("../../../../protocol/fixtures/resolve_refs_snapshot_echo.ndjson"),
        1,
    ),
    (
        "resolve_refs_edit_context",
        include_str!("../../../../protocol/fixtures/resolve_refs_edit_context.ndjson"),
        1,
    ),
    (
        "feature_pattern_repair",
        include_str!("../../../../protocol/fixtures/feature_pattern_repair.ndjson"),
        2,
    ),
    (
        "feature_pattern_unknown_origin",
        include_str!("../../../../protocol/fixtures/feature_pattern_unknown_origin.ndjson"),
        1,
    ),
];

/// One expected payload that carries at least one repair item.
enum Pinned {
    Step { step: usize, items: Value },
    Resolve { args: Value, result: Value },
}

fn pinned(text: &str) -> Vec<Pinned> {
    let mut args = Value::Null;
    let mut out = Vec::new();
    for line in text.lines().filter(|l| !l.trim_start().starts_with('#')) {
        let line: Value = serde_json::from_str(line).expect("directive");
        if let Some(send) = line.get("send") {
            args = send["args"].clone();
            continue;
        }
        let expect = &line["expect"];
        let items = &expect["payload"]["needsRepair"];
        let resolutions = expect["result"]["resolutions"].as_array();
        if items.as_array().is_some_and(|i| !i.is_empty()) {
            out.push(Pinned::Step {
                step: expect["stepIndex"].as_u64().expect("stepIndex") as usize,
                items: items.clone(),
            });
        } else if resolutions.is_some_and(|r| r.iter().any(|r| r.get("needsRepair").is_some())) {
            out.push(Pinned::Resolve {
                args: args.clone(),
                result: expect["result"].clone(),
            });
        }
    }
    out
}

impl Pinned {
    /// Every repair item of the payload, for a control to damage.
    fn items_mut(&mut self) -> Vec<&mut Value> {
        match self {
            Self::Step { items, .. } => items.as_array_mut().unwrap().iter_mut().collect(),
            Self::Resolve { result, .. } => result["resolutions"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .filter_map(|r| r.get_mut("needsRepair"))
                .collect(),
        }
    }

    /// The payload through the reader production uses for it.
    fn read(&self) -> Result<Vec<RepairItem>, String> {
        match self {
            Self::Step { step, items } => parse_needs_repair(Some(items), *step),
            Self::Resolve { args, result } => {
                validate_resolve_refs_result(&request(args), result)?;
                Ok(parse_resolve_refs(result)
                    .into_iter()
                    .filter_map(|r| match r.outcome {
                        ResolveOutcome::NeedsRepair(item) => Some(item),
                        _ => None,
                    })
                    .collect())
            }
        }
    }
}

/// The request the fixture sent. Its short body names are not document ids, so the
/// refs carry no `primary`: the body echo must be present but is not compared.
fn request(args: &Value) -> ResolveRequest {
    ResolveRequest {
        snapshot_id: SnapshotId(args["snapshotId"].as_u64().unwrap_or(1)),
        refs: args["refs"]
            .as_array()
            .expect("refs")
            .iter()
            .map(|r| onecad_core::regen::ResolveRef {
                ref_id: r["refId"].as_str().expect("refId").to_string(),
                element: ElementRef {
                    import_source_identity: None,
                    primary: None,
                    intent: None,
                    anchor: None,
                    extra: Default::default(),
                },
            })
            .collect(),
    }
}

/// A matcher placeholder is a string, so it would satisfy a string-typed field.
fn assert_no_placeholder(name: &str, value: &Value) {
    match value {
        Value::String(s) => assert!(!s.starts_with('$'), "{name}: placeholder {s} in a repair"),
        Value::Array(items) => items.iter().for_each(|v| assert_no_placeholder(name, v)),
        Value::Object(map) => map.values().for_each(|v| assert_no_placeholder(name, v)),
        _ => {}
    }
}

#[test]
fn canonical_repair_payloads_read_through_the_strict_readers() {
    for (name, text, expected) in FIXTURES {
        let mut count = 0;
        for mut payload in pinned(text) {
            let items = payload.read().unwrap_or_else(|e| panic!("{name}: {e}"));
            let wire = payload.items_mut();
            assert_eq!(items.len(), wire.len(), "{name}");
            for (item, wire) in items.iter().zip(wire) {
                assert_no_placeholder(name, wire);
                let read = serde_json::to_value(item).unwrap();
                for key in [
                    "refId",
                    "ladderFailed",
                    "reason",
                    "scoringVersion",
                    "uiLabel",
                ] {
                    assert_eq!(wire.get(key), read.get(key), "{name}: {key}");
                }
                let candidates = wire["candidates"].as_array().map(Vec::len);
                assert_eq!(candidates, Some(item.candidates.len()), "{name}");
                count += 1;
            }
        }
        assert_eq!(count, expected, "{name}: repair items pinned");
    }
}

/// Negative control: the same payloads fail once a required field is missing.
#[test]
fn a_repair_payload_without_a_required_field_is_refused() {
    for (name, text, _) in FIXTURES {
        for index in 0..pinned(text).len() {
            for key in ["ladderFailed", "reason"] {
                let mut damaged = pinned(text).swap_remove(index);
                for item in damaged.items_mut() {
                    let removed = item.as_object_mut().unwrap().remove(key);
                    assert!(removed.is_some(), "{name}: {key} is not pinned");
                }
                assert!(damaged.read().is_err(), "{name}: read without {key}");
            }
        }
    }
}
