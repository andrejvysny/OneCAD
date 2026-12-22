use super::*;
use onecad_app::dto::{FailedStep, FeatureKind, FeatureStatus};
use serde_json::json;

fn diag(severity: Severity, code: &str, message: &str, evidence: Option<Value>) -> Diagnostic {
    Diagnostic {
        severity,
        code: code.into(),
        message: message.into(),
        stage: Some("classify".into()),
        reason_code: None,
        evidence,
    }
}

fn error(code: &str, evidence: Value) -> Diagnostic {
    diag(Severity::Error, code, "kernel text", Some(evidence))
}

fn feature(status_message: Option<&str>, diagnostics: Vec<Diagnostic>) -> FeatureDto {
    FeatureDto {
        id: "f1".into(),
        kind: FeatureKind::Extrude,
        op_type: "Extrude".into(),
        label: "Extrude".into(),
        value_text: String::new(),
        primary_value: None,
        primary_value_kind: None,
        primary_expr: None,
        status: if status_message.is_some() {
            FeatureStatus::Error
        } else {
            FeatureStatus::Ok
        },
        status_message: status_message.map(Into::into),
        suppressed: false,
        diagnostics,
    }
}

fn shown(d: &Diagnostic) -> String {
    let text = text(d).expect("presented code");
    // The toast shows `summary`; a presented reason must survive it whole.
    assert_eq!(crate::diagnostics::summary(&text), text);
    text
}

#[test]
fn revolve_near_axis_names_gap_and_resolution() {
    let d = error(
        "REVOLVE_PROFILE_NEAR_AXIS",
        json!({ "revolve": { "minAxisDistance": 2.0e-5, "onAxisTolerance": 1.0e-7,
                             "authoringResolution": 0.001 } }),
    );
    assert_eq!(
        shown(&d),
        "Revolve profile comes closer to the axis than 0.001 mm without touching it \
         (closest 2.0e-5 mm). Move the profile onto the axis or at least 0.001 mm away."
    );
}

#[test]
fn extrude_wrong_side_names_leg_and_depth() {
    let d = error(
        "EXTRUDE_TWO_DIRECTION_LEG_WRONG_SIDE",
        json!({ "extrude": { "leg": 2, "endCondition": "ToFace", "resolvedDistance": -20.0 } }),
    );
    assert_eq!(
        shown(&d),
        "Extrude direction 2 reaches its target on the other side, 20.000 mm behind the \
         sketch plane. Choose a target on that direction's own side."
    );
}

#[test]
fn shell_construction_names_offset_error() {
    let d = error(
        "SHELL_CONSTRUCTION_FAILED",
        json!({ "shell": { "offsetError": "UnknownError" } }),
    );
    assert_eq!(
        shown(&d),
        "Kernel could not build this shell (offset error UnknownError). A through hole \
         crossing the opening can cause this; shell before cutting the hole."
    );
    // Longest `offset_error_name` in worker/src/ops/ShellOp.cpp still fits the toast.
    for name in [
        "BadNormalsOnGeometry",
        "CannotFuseVertices",
        "MixedConnectivity",
    ] {
        shown(&error(
            "SHELL_CONSTRUCTION_FAILED",
            json!({ "shell": { "offsetError": name } }),
        ));
    }
}

// Real worker texts (ShellOp.cpp limits_clause): the toast must show the measured
// fact and the whole advice, not the generic hole advice, which is a dead end when
// the opening is also tangent to a fillet (ONECAD-243/244).
#[test]
fn shell_construction_prefers_the_measured_opening_facts() {
    let hole_and_fillet = "the selected opening is crossed by a hole and is tangent-continuous \
         to a kept face (for example a fillet); Shell does not support this opening. \
         Choose a different opening.";
    let hole = "the selected opening is crossed by a hole. Try a smaller thickness or a \
         different opening.";
    for clause in [hole_and_fillet, hole] {
        let message = format!("Shell operation failed: {clause}");
        let d = diag(
            Severity::Error,
            "SHELL_CONSTRUCTION_FAILED",
            &message,
            Some(json!({ "shell": { "offsetError": "UnknownError" } })),
        );
        assert_eq!(shown(&d), format!("T{}", &clause[1..]));
        let refused = onecad_app::error::ApiError::OpFailed {
            message: message.clone(),
            diagnostics: vec![d.clone()],
        };
        assert_eq!(api_error(&refused), shown(&d));
        assert_eq!(
            feature_status(&feature(Some(&message), vec![d.clone()])),
            text(&d)
        );
    }
    // No clause: the generic text stays.
    for message in ["Shell operation failed", "Shell operation failed: "] {
        let d = diag(Severity::Error, "SHELL_CONSTRUCTION_FAILED", message, None);
        assert!(shown(&d).starts_with("Kernel could not build this shell. "));
    }
}

#[test]
fn a_mapped_warning_never_replaces_an_unmapped_failure() {
    let invalid = error("GEOMETRY_INVALID", json!({}));
    let legacy = diag(
        Severity::Warning,
        "PROFILE_CURVES_POLYGONIZED",
        "k",
        Some(json!({ "entityIds": ["e1"] })),
    );
    let row = feature(
        Some("Extrude failed"),
        vec![invalid.clone(), legacy.clone()],
    );
    assert_eq!(feature_status(&row).as_deref(), Some("Extrude failed"));
    let refused = onecad_app::error::ApiError::OpFailed {
        message: "Extrude failed".into(),
        diagnostics: vec![invalid, legacy],
    };
    assert_eq!(api_error(&refused), refused.to_string());
}

#[test]
fn step_omission_keeps_worker_type_and_count() {
    let d = diag(
        Severity::Warning,
        "STEP_GEOMETRY_OMITTED",
        "transferred shape 0: omitted 1 open shell(s) and 2 free face(s); only solids are imported",
        None,
    );
    assert_eq!(
        shown(&d),
        "STEP import kept only solids and skipped surface geometry: transferred shape 0: \
         omitted 1 open shell(s) and 2 free face(s); only solids are imported"
    );
}

#[test]
fn polygonized_profile_counts_curves_and_offers_repick() {
    let d = diag(
        Severity::Warning,
        "PROFILE_CURVES_POLYGONIZED",
        "kernel text",
        Some(json!({ "entityIds": ["e1", "e2"] })),
    );
    assert_eq!(
        shown(&d),
        "This legacy profile approximates 2 curved edge(s) with straight segments. \
         Edit the feature and re-pick the region to build exact curves."
    );
}

#[test]
fn missing_evidence_still_presents_without_numbers() {
    let near = text(&diag(
        Severity::Error,
        "REVOLVE_PROFILE_NEAR_AXIS",
        "k",
        None,
    ))
    .unwrap();
    assert!(
        near.contains("than 0.001 mm without touching it."),
        "{near}"
    );
    let side = error(
        "EXTRUDE_TWO_DIRECTION_LEG_WRONG_SIDE",
        json!({ "extrude": "bad" }),
    );
    assert!(
        shown(&side).starts_with("One extrude direction reaches its target on the other side.")
    );
    let shell = text(&diag(
        Severity::Error,
        "SHELL_CONSTRUCTION_FAILED",
        "k",
        None,
    ))
    .unwrap();
    assert!(shell.starts_with("Kernel could not build this shell. "));
    let curves = text(&diag(
        Severity::Warning,
        "PROFILE_CURVES_POLYGONIZED",
        "k",
        None,
    ))
    .unwrap();
    assert!(curves.contains("approximates curved edges"));
}

#[test]
fn unknown_codes_keep_the_generic_worker_message() {
    let unknown = error("SOME_FUTURE_CODE", json!({}));
    assert!(text(&unknown).is_none());
    let row = feature(Some("Shell operation failed"), vec![unknown.clone()]);
    assert_eq!(
        feature_status(&row).as_deref(),
        Some("Shell operation failed")
    );
    assert!(feature_advisory(&feature(None, vec![unknown])).is_none());
}

#[test]
fn failed_step_and_feature_rows_read_the_presented_reason() {
    let shell = error(
        "SHELL_CONSTRUCTION_FAILED",
        json!({ "shell": { "offsetError": "C0Geometry" } }),
    );
    let mut completion = RegenFinished {
        runtime_session: "s".into(),
        revision: 2,
        source_revision: 1,
        outcome: "published".into(),
        message: None,
        worker_unavailable: false,
        diagnostics: vec![],
        failed_steps: vec![
            FailedStep {
                record_id: "a".into(),
                message: "Shell operation failed".into(),
                diagnostics: vec![shell.clone()],
            },
            FailedStep {
                record_id: "b".into(),
                message: "opaque".into(),
                diagnostics: vec![error("OTHER", json!({}))],
            },
        ],
        affected_bodies: Default::default(),
        repair_steps: vec![],
    };
    present(&mut completion);
    assert_eq!(completion.failed_steps[0].message, text(&shell).unwrap());
    assert_eq!(completion.failed_steps[1].message, "opaque");
    let row = feature(Some("Shell operation failed"), vec![shell.clone()]);
    assert_eq!(feature_status(&row), text(&shell));
    let warning = diag(
        Severity::Warning,
        "PROFILE_CURVES_POLYGONIZED",
        "k",
        Some(json!({ "entityIds": ["e1"] })),
    );
    let built = feature(None, vec![warning.clone()]);
    assert_eq!(feature_status(&built), None);
    assert_eq!(feature_advisory(&built), text(&warning));
}

#[test]
fn refused_preview_reads_the_presented_reason() {
    use onecad_app::error::ApiError;
    let near = error(
        "REVOLVE_PROFILE_NEAR_AXIS",
        json!({ "revolve": { "minAxisDistance": 2.0e-5, "authoringResolution": 0.001 } }),
    );
    let refused = ApiError::OpFailed {
        message: "Revolve profile comes closer to its axis".into(),
        diagnostics: vec![near.clone()],
    };
    assert_eq!(api_error(&refused), text(&near).unwrap());
    let opaque = ApiError::OpFailed {
        message: "kernel said no".into(),
        diagnostics: vec![error("OTHER", json!({}))],
    };
    assert_eq!(api_error(&opaque), opaque.to_string());
    let other = ApiError::InvalidCommand("bad".into());
    assert_eq!(api_error(&other), other.to_string());
}

#[test]
fn an_open_3mf_mesh_names_the_body_and_the_gap() {
    let refused = |name: Value, open: u32, shared: u32| {
        error(
            onecad_app::export_threemf::MESH_NOT_CLOSED,
            json!({ "mesh": { "bodyId": "body1", "bodyName": name, "openEdges": open,
                              "sharedEdges": shared, "flippedEdges": 0 } }),
        )
    };
    let d = refused(json!("Bracket"), 3, 0);
    assert_eq!(
        shown(&d),
        "3MF export refused: \"Bracket\" is not a closed solid (3 open edges). \
         Repair it, or export STEP."
    );
    assert_eq!(
        shown(&refused(Value::Null, 0, 1)),
        "3MF export refused: \"body1\" is not a closed solid (surfaces meet along 1 \
         edge). Repair it, or export STEP."
    );
    // The mesh is finer than f32 can place it: the solid is not to blame.
    let far = error(
        onecad_app::export_threemf::MESH_NOT_CLOSED,
        json!({ "mesh": { "bodyId": "body1", "bodyName": "Bracket", "openEdges": 0,
                          "sharedEdges": 6, "flippedEdges": 0, "coordinateSpacing": 0.001953125 } }),
    );
    assert_eq!(
        shown(&far),
        "3MF export refused: details of \"Bracket\" are finer than mesh coordinates can hold \
         that far from the origin (0.002 mm). Move it closer to the origin, or export STEP."
    );
    // A body name is free text; the toast must still show the whole advice.
    let long = format!("a {{b}} [c]\n{}", "d".repeat(200));
    assert!(shown(&refused(json!(long), 1, 0)).ends_with("or export STEP."));
    let refusal = onecad_app::error::ApiError::OpFailed {
        message: "raw".into(),
        diagnostics: vec![d.clone()],
    };
    assert_eq!(api_error(&refusal), shown(&d));
}

fn pattern_extent(value: Value) -> Diagnostic {
    let mut d = diag(
        Severity::Error,
        "OP_FAILED",
        "FeaturePattern instance 3 layout displacement exceeds 1000000000.000000 mm or is not finite",
        Some(json!({ "param": "layout", "instance": 3, "value": value, "max": 1.0e9 })),
    );
    d.stage = Some("preflight".into());
    d.reason_code = Some("FEATURE_PATTERN_EXTENT_OUT_OF_RANGE".into());
    d
}

#[test]
fn pattern_extent_names_the_instance_and_the_limit() {
    let advice = "past the 1e9 mm limit. Reduce the pattern spacing or count, or move its axis \
                  closer.";
    assert_eq!(
        shown(&pattern_extent(json!(4.5e12))),
        format!("Pattern instance 3 would move 4.5e12 mm, {advice}")
    );
    // The worker sends null when the displacement is not finite.
    assert_eq!(
        shown(&pattern_extent(Value::Null)),
        format!("Pattern instance 3 would move an unbounded distance, {advice}")
    );
}

#[test]
fn pattern_extent_without_evidence_still_names_the_limit() {
    let mut d = pattern_extent(Value::Null);
    d.evidence = None;
    assert!(
        shown(&d).starts_with("A pattern instance would move an unbounded distance, past the 1e9")
    );
}

#[test]
fn other_op_failed_diagnostics_stay_generic() {
    for reason in [None, Some("GEAR_PARAM_OUT_OF_RANGE")] {
        let mut d = pattern_extent(json!(4.5e12));
        d.reason_code = reason.map(Into::into);
        assert_eq!(text(&d), None, "{reason:?}");
    }
    let mut elsewhere = pattern_extent(json!(4.5e12));
    elsewhere.code = "GEOMETRY_INVALID".into();
    assert_eq!(text(&elsewhere), None);
}

#[test]
fn a_file_with_several_lossy_shapes_counts_the_others() {
    let omitted = |shape: u32| {
        let message = format!("transferred shape {shape}: omitted 1 open shell(s)");
        diag(Severity::Warning, "STEP_GEOMETRY_OMITTED", &message, None)
    };
    let mut import = feature(None, vec![omitted(1), omitted(2), omitted(4)]);
    import.op_type = "ImportStep".into();
    let one = text(&omitted(1)).unwrap();
    let all = format!("{one} (and 2 more)");
    assert_eq!(feature_advisory(&import).as_ref(), Some(&all));
    assert_eq!(import_loss([&import]), Some(all));
    // Notes without a presentation, and other features, name no loss.
    import.diagnostics = vec![diag(Severity::Warning, "STEP_HEALED", "k", None)];
    let other = feature(None, vec![omitted(1)]);
    assert_eq!(import_loss([&import, &other]), None);
}
