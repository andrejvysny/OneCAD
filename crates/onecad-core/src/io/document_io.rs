//! Read/write of `document.json` — the authoritative document body.
//!
//! Thin glue over [`Document`]'s own serde ([`crate::document`]): serialize to
//! pretty JSON on write; on read, parse to a [`serde_json::Value`] **first** so the
//! migration chain ([`super::migrate`]) can transform older payloads *before*
//! typed deserialization, then deserialize the (possibly migrated) value into a
//! [`Document`]. All parse/decode failures surface as [`IoError::Corrupt`] — the
//! authoritative payload is either well-formed or the container is unusable.

use serde_json::Value;

use crate::document::Document;

use super::{IoError, IoResult};

/// Serializes a [`Document`] to the pretty-printed `document.json` bytes.
///
/// # Errors
/// [`IoError::Corrupt`] if serialization fails (should not happen for a valid
/// in-memory document; surfaced rather than panicking).
pub fn serialize_document(document: &Document) -> IoResult<Vec<u8>> {
    serialize_document_bounded(document, super::container::MAX_DOCUMENT_BYTES)
}

pub(super) fn serialize_document_bounded(document: &Document, cap: u64) -> IoResult<Vec<u8>> {
    document
        .validate_topology_binding_states()
        .map_err(IoError::Corrupt)?;
    super::bounded::pretty(document, cap, "document.json")
}

/// Parses raw `document.json` bytes into a [`serde_json::Value`].
///
/// Nesting depth is bounded by `serde_json`'s default recursion limit (128); a
/// deeper document returns an `Err` (mapped to [`IoError::Corrupt`]) rather than
/// overflowing the stack.
///
/// # Errors
/// [`IoError::Corrupt`] if the bytes are not valid JSON.
pub fn parse_value(bytes: &[u8]) -> IoResult<Value> {
    serde_json::from_slice(bytes).map_err(|e| IoError::Corrupt(format!("document.json parse: {e}")))
}

/// Deserializes a (possibly migrated) JSON value into a typed [`Document`].
///
/// # Errors
/// [`IoError::Corrupt`] if the value does not match the document schema.
pub fn document_from_value(value: Value) -> IoResult<Document> {
    // A later repair must not trust absence of fields an earlier load discarded.
    let source = value
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .is_some_and(|version| version >= 5)
        .then(|| value.clone());
    if value.get("rootDefinition").is_some() {
        for key in [
            "variables",
            "sketches",
            "sketchVisibility",
            "datumPlanes",
            "timeline",
            "bodies",
            "elements",
            "repair",
            "namedSelections",
        ] {
            if value.get(key).is_some() {
                return Err(IoError::Corrupt(format!(
                    "ambiguous root definition field {key}"
                )));
            }
        }
    }
    if value
        .get("schemaVersion")
        .and_then(Value::as_u64)
        .is_some_and(|version| {
            version >= 4 && version <= u64::from(crate::document::DOCUMENT_SCHEMA_VERSION)
        })
    {
        super::import_identity::validate(&value).map_err(IoError::Corrupt)?;
    }
    let document: Document = serde_json::from_value(value)
        .map_err(|e| IoError::Corrupt(format!("document.json decode: {e}")))?;
    if let Some(source) = source {
        let decoded = serde_json::to_value(&document)
            .map_err(|error| IoError::Corrupt(format!("document field validation: {error}")))?;
        super::preserved_fields::validate(&source, &decoded).map_err(IoError::Corrupt)?;
    }
    for sketch in document.sketches.values().chain(
        document
            .definitions
            .values()
            .flat_map(|def| def.sketches.values()),
    ) {
        sketch
            .validate_endpoint_tangencies()
            .map_err(|e| IoError::Corrupt(format!("sketch {}: {e}", sketch.id)))?;
    }
    Ok(document)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::DocumentId;
    use uuid::Uuid;

    #[test]
    fn round_trips_through_value() {
        let doc = Document::new(DocumentId(Uuid::from_u128(42)));
        let bytes = serialize_document(&doc).unwrap();
        let value = parse_value(&bytes).unwrap();
        let back = document_from_value(value).unwrap();
        assert_eq!(back.id, doc.id);
        assert_eq!(back.schema_version, doc.schema_version);
    }

    /// ONECAD-30: a stored producer-binding repair reopens with its cause and its
    /// source context. The field validation above refuses a file whose keys the
    /// typed model would drop, so this is also what a build that lacks the fields
    /// does with such a file.
    #[test]
    fn producer_binding_repair_survives_save_and_reopen() {
        let saved = |extra: Value| {
            let doc = Document::new(DocumentId(Uuid::from_u128(43)));
            let mut value = parse_value(&serialize_document(&doc).unwrap()).unwrap();
            let mut item = serde_json::json!({
                "stepIndex": 5, "refId": "virtual.input0", "ladderFailed": "descriptor",
                "reason": "ownership-mismatch", "uiLabel": "pattern input"
            });
            item.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            value["rootDefinition"]["repair"] = serde_json::json!([item]);
            value
        };
        let context = serde_json::json!({
            "instance": 2, "sourceRecordId": "source_chamfer", "inputIndex": 1
        });
        for source in [saved(context), saved(serde_json::json!({}))] {
            let opened = document_from_value(source.clone()).expect("the file opens");
            let resaved = parse_value(&serialize_document(&opened).unwrap()).unwrap();
            assert_eq!(
                resaved["rootDefinition"]["repair"],
                source["rootDefinition"]["repair"]
            );
        }
        // A field no build knows is still refused, never dropped.
        let unknown = saved(serde_json::json!({"futureContext": 1}));
        assert!(document_from_value(unknown).is_err());
    }

    #[test]
    fn garbage_bytes_are_corrupt_not_panic() {
        assert!(matches!(
            parse_value(b"\xff\x00not json"),
            Err(IoError::Corrupt(_))
        ));
    }

    #[test]
    fn deeply_nested_json_errors_not_overflow() {
        // ~2000 levels of nesting — well past serde_json's default limit (128).
        let mut s = String::new();
        for _ in 0..2000 {
            s.push('[');
        }
        for _ in 0..2000 {
            s.push(']');
        }
        assert!(matches!(
            parse_value(s.as_bytes()),
            Err(IoError::Corrupt(_))
        ));
    }
}
