//! ONECAD-537: `anchorStale` is additive persisted element state. Older files load
//! as fresh, `true` round-trips byte-identically, an explicit `false` is the
//! canonical omission, and a malformed value is refused rather than dropped.
use onecad_core::{
    document::{element_index::ElementEntry, refs::ElementKind, Document},
    ids::{BodyId, DocumentId, ElementId},
    io::document_io::{document_from_value, serialize_document},
    regen::history_prefix_hash,
};
use serde_json::{json, Value};
use uuid::Uuid;

const ELEMENT: &str = "el_00000000000000000000000000000537";

fn source(stale: Option<Value>) -> Value {
    let mut document = Document::new(DocumentId(Uuid::from_u128(1)));
    document.elements.insert(
        ElementId::new(ELEMENT),
        ElementEntry::new(BodyId(Uuid::from_u128(2)), ElementKind::Face).with_evidence(
            Some(serde_json::from_value(json!({"worldPoint": [1.0, 2.0, 3.0]})).unwrap()),
            Some(json!({"opaque": "retained"})),
        ),
    );
    let mut value = serde_json::to_value(document).unwrap();
    if let Some(stale) = stale {
        value["rootDefinition"]["elements"][ELEMENT]["anchorStale"] = stale;
    }
    value
}

fn stale_of(document: &Document) -> bool {
    document
        .elements
        .get(&ElementId::new(ELEMENT))
        .unwrap()
        .anchor_stale
}

#[test]
fn a_file_without_the_flag_loads_fresh() {
    let value = source(None);
    assert!(value["rootDefinition"]["elements"][ELEMENT]
        .get("anchorStale")
        .is_none());
    assert!(!stale_of(&document_from_value(value).unwrap()));
}

#[test]
fn a_stale_anchor_round_trips_byte_identically() {
    let value = source(Some(json!(true)));
    let document = document_from_value(value.clone()).unwrap();
    assert!(stale_of(&document));
    let back: Value = serde_json::from_slice(&serialize_document(&document).unwrap()).unwrap();
    assert_eq!(back, value);
}

#[test]
fn an_explicit_false_is_the_canonical_omission() {
    let document = document_from_value(source(Some(json!(false)))).unwrap();
    assert!(!stale_of(&document));
    let back: Value = serde_json::from_slice(&serialize_document(&document).unwrap()).unwrap();
    assert_eq!(back, source(None));
}

/// Independent review of ONECAD-537/542: the mark of an operation whose inputs an
/// edit outdated is additive too, and no plan or history hash reads it.
#[test]
fn a_refused_input_mark_round_trips_and_is_omitted_otherwise() {
    let marked = |inputs: Option<Value>| {
        let mut value = source(None);
        let mut record = json!({
            "recordId": Uuid::from_u128(3), "recordSchemaVersion": 1, "stepIndex": 0,
            "name": "Shell", "opType": "Shell",
            "params": {"thickness": {"value": 2.0}, "openFaces": ["el_a"]},
            "inputs": {"bodies": [], "sketches": [], "elements": ["el_a"]}, "outputs": [], "determinism": {}, "suppressed": false
        });
        if let Some(inputs) = inputs {
            record["refusedInputs"] = inputs;
        }
        value["rootDefinition"]["timeline"] = json!({"records": [record], "cursor": 1});
        value
    };
    let hash = |document: &Document| history_prefix_hash(document.timeline.records());
    let plain = hash(&document_from_value(marked(None)).unwrap());
    for inputs in [None, Some(json!([])), Some(json!([0, 2]))] {
        let document = document_from_value(marked(inputs.clone())).unwrap();
        assert_eq!(hash(&document), plain);
        let back: Value = serde_json::from_slice(&serialize_document(&document).unwrap()).unwrap();
        let record = &back["rootDefinition"]["timeline"]["records"][0];
        assert_eq!(record.get("refusedInputs"), inputs.as_ref());
        let again = document_from_value(back.clone()).unwrap();
        let bytes = serialize_document(&again).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), back);
    }
    for bad in [Value::Null, json!("0"), json!(0), json!([-1]), json!(["0"])] {
        assert!(
            document_from_value(marked(Some(bad.clone()))).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn a_malformed_flag_is_refused_never_read_as_fresh() {
    for bad in [Value::Null, json!("true"), json!(1), json!({})] {
        assert!(
            document_from_value(source(Some(bad.clone()))).is_err(),
            "{bad}"
        );
    }
}
