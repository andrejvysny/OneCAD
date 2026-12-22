//! ONECAD-537: `anchorStale` is additive persisted element state. Older files load
//! as fresh, `true` round-trips byte-identically, an explicit `false` is the
//! canonical omission, and a malformed value is refused rather than dropped.
use onecad_core::{
    document::{element_index::ElementEntry, refs::ElementKind, Document},
    ids::{BodyId, DocumentId, ElementId},
    io::document_io::{document_from_value, serialize_document},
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

#[test]
fn a_malformed_flag_is_refused_never_read_as_fresh() {
    for bad in [Value::Null, json!("true"), json!(1), json!({})] {
        assert!(
            document_from_value(source(Some(bad.clone()))).is_err(),
            "{bad}"
        );
    }
}
