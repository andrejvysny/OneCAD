//! User-facing text for named kernel reason codes (SCHEMA §7.3/§7.8). A code
//! without an entry yields `None`, so callers keep the generic worker message.
//! Each text is one line without `{`/`[`, which `diagnostics::summary` cuts at.
use onecad_app::dto::{FeatureDto, RegenFinished};
use onecad_core::regen::{Diagnostic, Severity};
use serde_json::Value;

/// Text for one diagnostic whose code has a presentation, from its real evidence.
pub(crate) fn text(diagnostic: &Diagnostic) -> Option<String> {
    let evidence = diagnostic.evidence.as_ref();
    let field = |group: &str, key: &str| evidence?.get(group)?.get(key).cloned();
    match diagnostic.code.as_str() {
        "REVOLVE_PROFILE_NEAR_AXIS" => Some(revolve_near_axis(
            field("revolve", "minAxisDistance").as_ref(),
            field("revolve", "authoringResolution").as_ref(),
        )),
        "EXTRUDE_TWO_DIRECTION_LEG_WRONG_SIDE" => Some(wrong_side(
            field("extrude", "leg").as_ref(),
            field("extrude", "resolvedDistance").as_ref(),
        )),
        "SHELL_CONSTRUCTION_FAILED" => Some(
            shell_facts(&diagnostic.message)
                .unwrap_or_else(|| shell(field("shell", "offsetError").as_ref())),
        ),
        "STEP_GEOMETRY_OMITTED" => Some(format!(
            "STEP import kept only solids and skipped surface geometry: {}",
            diagnostic.message
        )),
        "PROFILE_CURVES_POLYGONIZED" => Some(polygonized(evidence)),
        // Many refusals share this code; only a named `reasonCode` tells them apart.
        "OP_FAILED"
            if diagnostic.reason_code.as_deref() == Some("FEATURE_PATTERN_EXTENT_OUT_OF_RANGE") =>
        {
            Some(pattern_extent(evidence))
        }
        onecad_app::export_threemf::MESH_NOT_CLOSED => {
            Some(mesh_not_closed(evidence.and_then(|e| e.get("mesh"))))
        }
        _ => None,
    }
}

/// The first presented ERROR among `diagnostics`; a warning never explains a failure.
pub(crate) fn first_error(diagnostics: &[Diagnostic]) -> Option<String> {
    diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .find_map(text)
}

/// A refused preview's presented reason, else the error's own text.
pub(crate) fn api_error(error: &onecad_app::error::ApiError) -> String {
    match error {
        onecad_app::error::ApiError::OpFailed { diagnostics, .. } => {
            first_error(diagnostics).unwrap_or_else(|| error.to_string())
        }
        _ => error.to_string(),
    }
}

/// Replaces each failed step's message with its presented reason, so the status
/// line, the commit outcome and the failure toast all read the same text.
pub(crate) fn present(completion: &mut RegenFinished) {
    for step in &mut completion.failed_steps {
        if let Some(message) = first_error(&step.diagnostics) {
            step.message = message;
        }
    }
}

/// Status of an errored feature: its presented reason, else the stored message.
pub(crate) fn feature_status(feature: &FeatureDto) -> Option<String> {
    let message = feature.status_message.as_ref()?;
    Some(first_error(&feature.diagnostics).unwrap_or_else(|| message.clone()))
}

/// Advisory for a feature that built with a presented warning (no error status).
pub(crate) fn feature_advisory(feature: &FeatureDto) -> Option<String> {
    if feature.status_message.is_some() {
        return None;
    }
    first_warning(&feature.diagnostics)
}

/// What the STEP read of a new import skipped, for the file action's status.
pub(crate) fn import_loss<'a>(
    features: impl IntoIterator<Item = &'a FeatureDto>,
) -> Option<String> {
    let mut imports = features.into_iter().filter(|f| f.op_type == "ImportStep");
    imports.find_map(|import| first_warning(&import.diagnostics))
}

/// The first presented WARNING, and how many more of its kind there are: a STEP
/// file reports each transferred shape on its own.
fn first_warning(diagnostics: &[Diagnostic]) -> Option<String> {
    let warnings = || {
        diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
    };
    let (code, text) = warnings().find_map(|d| Some((&d.code, text(d)?)))?;
    match warnings().filter(|d| d.code == *code).count() - 1 {
        0 => Some(text),
        more => Some(format!("{text} (and {more} more)")),
    }
}

/// SCHEMA §7.3 FeaturePattern bounds: `value` is null when it is not finite.
fn pattern_extent(evidence: Option<&Value>) -> String {
    let field = |key: &str| evidence.and_then(|e| e.get(key));
    let instance = field("instance").and_then(Value::as_u64).map_or_else(
        || "A pattern instance".into(),
        |n| format!("Pattern instance {n}"),
    );
    let distance = field("value")
        .and_then(Value::as_f64)
        .map_or_else(|| "an unbounded distance".into(), |d| format!("{d:.1e} mm"));
    let max = field("max").and_then(Value::as_f64).unwrap_or(1.0e9);
    format!(
        "{instance} would move {distance}, past the {max:e} mm limit. \
         Reduce the pattern spacing or count, or move its axis closer."
    )
}

fn revolve_near_axis(distance: Option<&Value>, resolution: Option<&Value>) -> String {
    let resolution = resolution.and_then(Value::as_f64).unwrap_or(1.0e-3);
    let gap = distance
        .and_then(Value::as_f64)
        .map(|d| format!(" (closest {d:.1e} mm)"))
        .unwrap_or_default();
    format!(
        "Revolve profile comes closer to the axis than {resolution} mm without touching it{gap}. \
         Move the profile onto the axis or at least {resolution} mm away."
    )
}

fn wrong_side(leg: Option<&Value>, resolved: Option<&Value>) -> String {
    let leg = leg.and_then(Value::as_u64).map_or_else(
        || "One extrude direction".into(),
        |n| format!("Extrude direction {n}"),
    );
    let depth = resolved
        .and_then(Value::as_f64)
        .map(|d| format!(", {:.3} mm behind the sketch plane", d.abs()))
        .unwrap_or_default();
    format!(
        "{leg} reaches its target on the other side{depth}. \
         Choose a target on that direction's own side."
    )
}

/// The opening facts the worker measured (SCHEMA §7.3), when it named any. The prefix
/// is dropped so the longest clause, with its advice, survives the toast's length cap.
fn shell_facts(message: &str) -> Option<String> {
    let clause = message.strip_prefix("Shell operation failed: ")?.trim();
    let mut chars = clause.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().chain(chars).collect())
}

fn shell(offset_error: Option<&Value>) -> String {
    let cause = offset_error
        .and_then(Value::as_str)
        .map(|e| format!(" (offset error {e})"))
        .unwrap_or_default();
    format!(
        "Kernel could not build this shell{cause}. A through hole crossing the opening \
         can cause this; shell before cutting the hole."
    )
}

/// The body is named by free text, so it is cut and cleaned to survive the toast.
fn mesh_not_closed(mesh: Option<&Value>) -> String {
    let field = |key: &str| mesh.and_then(|m| m.get(key));
    let name = field("bodyName").and_then(Value::as_str);
    let name: String = name
        .or_else(|| field("bodyId").and_then(Value::as_str))
        .unwrap_or("a body")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '{' | '['))
        .take(60)
        .collect();
    if let Some(spacing) = field("coordinateSpacing").and_then(Value::as_f64) {
        return format!(
            "3MF export refused: details of \"{name}\" are finer than mesh coordinates can \
             hold that far from the origin ({} mm). Move it closer to the origin, or export STEP.",
            // One significant digit.
            format!("{spacing:.0e}").parse::<f64>().unwrap_or(spacing)
        );
    }
    let count = |key: &str| field(key).and_then(Value::as_u64).unwrap_or(0);
    let edges = |n: u64| format!("{n} edge{}", if n == 1 { "" } else { "s" });
    let (open, shared, flipped) = (
        count("openEdges"),
        count("sharedEdges"),
        count("flippedEdges"),
    );
    let gap = if open > 0 {
        format!(" ({})", edges(open).replace("edge", "open edge"))
    } else if shared > 0 {
        format!(" (surfaces meet along {})", edges(shared))
    } else if flipped > 0 {
        format!(" (surfaces face opposite ways along {})", edges(flipped))
    } else {
        String::new()
    };
    format!("3MF export refused: \"{name}\" is not a closed solid{gap}. Repair it, or export STEP.")
}

fn polygonized(evidence: Option<&Value>) -> String {
    let count = evidence
        .and_then(|e| e.get("entityIds"))
        .and_then(Value::as_array)
        .map(Vec::len)
        .filter(|n| *n > 0);
    let curves = count.map_or_else(|| "curved edges".into(), |n| format!("{n} curved edge(s)"));
    format!(
        "This legacy profile approximates {curves} with straight segments. \
         Edit the feature and re-pick the region to build exact curves."
    )
}

#[cfg(test)]
#[path = "reason_text_tests.rs"]
mod tests;
