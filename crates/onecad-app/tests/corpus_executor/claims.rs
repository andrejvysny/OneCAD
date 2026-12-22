// ─────────────────────────────────────────────────────────────────────────────
// Reading `expected`: a claim is asserted, or listed here, or an error
// ─────────────────────────────────────────────────────────────────────────────

/// Keys that describe a claim instead of making one, wherever they stand. Citations
/// (`provenance*`) are checked by `claims_without_provenance`.
const ANNOTATIONS: [&str; 7] = [
    "note",
    "meaning",
    "confidence",
    "newStackMapping",
    "scenario",
    "setup",
    "dof_note",
];

fn is_annotation(key: &str) -> bool {
    key.starts_with("provenance") || ANNOTATIONS.contains(&key)
}

/// A frozen claim no runner asserts, and why. The gate prints this list, and an entry
/// that names nothing is an error, so it can neither grow nor rot unseen.
struct UnassertedClaim {
    case: &'static str,
    pointer: &'static str,
    why: &'static str,
}

const fn unasserted(
    case: &'static str,
    pointer: &'static str,
    why: &'static str,
) -> UnassertedClaim {
    UnassertedClaim { case, pointer, why }
}

const NO_OP: &str = "the case scripts no op for it";
const LEGACY: &str = "what the old stack did, not what is required now";
const PROSE: &str = "prose; the runner states the outcome it accepts";

const UNASSERTED_CLAIMS: [UnassertedClaim; 17] = {
    const B: &str = "b_extrude_throughall_symmetric_twodir";
    const C: &str = "c_boolean_cut_fuse_bodyid";
    const D: &str = "d_fillet_selected_edge";
    const E: &str = "e_naming_break_fillet_upstream_edit";
    const F: &str = "f_symmetric_ambiguity";
    [
        unasserted(B, "/toFace_sibling", NO_OP),
        unasserted(B, "/toNext_rejection", NO_OP),
        unasserted(C, "/fuse_exact_from_pattern", NO_OP),
        unasserted(C, "/unresolved_target_rejection", NO_OP),
        unasserted(D, "/guards", NO_OP),
        unasserted(
            D,
            "/fillet_result/topology",
            "the case marks it not-asserted",
        ),
        unasserted(E, "/oldStack_behaviorToday", LEGACY),
        unasserted(E, "/newStack_requiredOutcome", PROSE),
        unasserted(E, "/controlCase_noDownstreamRef", NO_OP),
        unasserted(F, "/oldStack", LEGACY),
        unasserted(
            F,
            "/newStack_requiredOutcome/candidates",
            "example scores, not captured",
        ),
        unasserted(F, "/newStack_requiredOutcome/policy", PROSE),
        unasserted(F, "/newStack_requiredOutcome/notAnError", PROSE),
        unasserted(F, "/newStack_requiredOutcome/scoresCaveat", PROSE),
        unasserted(F, "/farMatchControl", NO_OP),
        unasserted(
            "g_sketch_solver_drag_constraints",
            "/dragRollbackDeterminism",
            NO_OP,
        ),
        unasserted(
            "i_multiregion_loop_detection",
            "/ellipse/areaApprox",
            "the case records it for orientation only",
        ),
    ]
};

fn without_annotations(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|key, _| !is_annotation(key));
            fields.values_mut().for_each(without_annotations);
        }
        Value::Array(items) => items.iter_mut().for_each(without_annotations),
        _ => {}
    }
}

/// The claims of a case that a runner must assert.
fn asserted_claims(case: &CorpusCase) -> Result<Value, String> {
    let mut claims = case.expected.clone();
    for listed in UNASSERTED_CLAIMS.iter().filter(|c| c.case == case.id) {
        let (parent, key) = listed.pointer.rsplit_once('/').unwrap_or_default();
        claims
            .pointer_mut(parent)
            .and_then(Value::as_object_mut)
            .and_then(|fields| fields.remove(key))
            .ok_or_else(|| format!("{}: {} is listed but absent", case.id, listed.pointer))?;
    }
    without_annotations(&mut claims);
    Ok(claims)
}

/// The typed claims of a case. Every model denies unknown fields.
fn read_expected<T: serde::de::DeserializeOwned>(case: &CorpusCase) -> Result<T, String> {
    serde_json::from_value(asserted_claims(case)?)
        .map_err(|e| format!("{} expected schema: {e}", case.id))
}

/// Judged for every case without a worker, so a claim nobody reads fails everywhere.
fn check_expected_schema(case: &CorpusCase) -> Result<(), String> {
    match CaseKind::try_from(case.id.as_str())? {
        CaseKind::SketchExtrudeBlind => read_expected::<SketchExtrudeExpected>(case).map(drop),
        CaseKind::ExtrudeEndConditions => read_expected::<EndConditionExpected>(case).map(drop),
        CaseKind::BooleanBodyIdentity => read_expected::<BooleanExpected>(case).map(drop),
        CaseKind::FilletSelectedEdge => read_expected::<FilletExpected>(case).map(drop),
        CaseKind::NamingAfterEdit => read_expected::<NamingExpected>(case).map(drop),
        CaseKind::SymmetricAmbiguity => read_expected::<TieExpected>(case).map(drop),
        CaseKind::SketchSolver => {
            let expected: SolverExpected = read_expected(case)?;
            expected
                .drags
                .iter()
                .flat_map(|drag| drag.positions_after.keys())
                .try_for_each(|key| PositionClaim::parse(key).map(drop))
        }
        CaseKind::RollbackTimeline => read_expected::<RollbackExpected>(case).map(drop),
        CaseKind::MultiRegion => read_regions(case).map(drop),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Structure + provenance (no worker needed — this half runs on every machine)
// ─────────────────────────────────────────────────────────────────────────────

/// Keys whose presence makes an object a CLAIM: it states a measured number, so
/// WP4.4 requires it to say where the number came from.
const MEASURED_KEYS: &[&str] = &[
    "volume_mm3",
    "regions",
    "holes",
    "solids",
    "outerLoopArea_gt",
    "wiresInFace",
    "baseVolume_mm3",
    "appliedOpCount",
    "dof",
];

/// Walks `expected` and returns every claim that carries no provenance. A claim is
/// covered when it, or an ancestor, cites something — `perStep[]` entries cite per
/// step, while a grouped oracle cites once for the group.
fn claims_without_provenance(value: &Value, path: &str, inherited: bool, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            let cites = inherited
                || map.keys().any(|k| k.starts_with("provenance"))
                // `confidence` is the corpus's way of saying "derived, NOT captured
                // from the oracle" — a stronger statement than a citation, and the
                // reason `expected.symmetric` carries no provenance line.
                || map.contains_key("confidence");
            // Only a SCALAR measurement is a claim. A key like `dof` holding an
            // ARRAY is a grouping whose members carry their own citations, and
            // treating the group as a claim would demand a citation for a
            // container that measures nothing.
            let is_claim = MEASURED_KEYS
                .iter()
                .any(|k| matches!(map.get(*k), Some(Value::Number(_)) | Some(Value::String(_))));
            if is_claim && !cites {
                out.push(path.to_string());
            }
            for (key, child) in map {
                claims_without_provenance(child, &format!("{path}.{key}"), cites, out);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                claims_without_provenance(child, &format!("{path}[{index}]"), inherited, out);
            }
        }
        _ => {}
    }
}

/// Structural contract every case obeys, executable or not.
fn check_case_shape(case: &CorpusCase) -> Vec<String> {
    let mut problems = Vec::new();
    if case.source.is_empty() {
        problems.push(format!("{}: no source[] citations", case.id));
    }
    for entry in &case.source {
        // Every citation names a FILE. Most name a line range too, but the frozen
        // tree legitimately cites headers by symbol (`Sketch.h SketchPlane::XY()`)
        // and specs by section (`SCHEMA.md §9`), so the rule is "names a source",
        // not "names a line" — a rule the corpus cannot satisfy is not a rule.
        let names_a_file = [".cpp", ".h", ".md", ".txt", ".json"]
            .iter()
            .any(|ext| entry.contains(ext));
        if !names_a_file {
            problems.push(format!("{}: source entry names no file — {entry}", case.id));
        }
    }
    if case.op_script.is_empty() {
        problems.push(format!("{}: empty opScript", case.id));
    }
    let mut missing = Vec::new();
    claims_without_provenance(&case.expected, "expected", false, &mut missing);
    for path in missing {
        problems.push(format!(
            "{}: measured claim without provenance at {path}",
            case.id
        ));
    }
    for (label, op_id) in &case.body_labels {
        if !case.op_script.iter().any(|op| &op.op_id == op_id) {
            problems.push(format!(
                "{}: bodyLabels maps {label} to unknown op {op_id}",
                case.id
            ));
        }
    }
    problems
}
