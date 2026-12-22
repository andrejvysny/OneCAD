// ─────────────────────────────────────────────────────────────────────────────
// Case registry: which runner executes a case, and as evidence for what
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaseKind {
    SketchExtrudeBlind,
    ExtrudeEndConditions,
    BooleanBodyIdentity,
    FilletSelectedEdge,
    NamingAfterEdit,
    SymmetricAmbiguity,
    SketchSolver,
    RollbackTimeline,
    MultiRegion,
}

/// What a corpus case is evidence FOR. Closed: a manifest value outside it is an
/// error, so a misspelling cannot read as "classified".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum CorpusClassification {
    /// A modeling operation behaves as the frozen oracle recorded.
    Operation,
    /// The legacy failure this case records must NOT be reproduced.
    AntiGoal,
    /// Judged on the solver lane, no body involved.
    Solver,
}

/// One corpus case, bound to the runner that executes it and to what the manifest
/// must say it is.
#[derive(Debug, Clone, Copy)]
struct RegisteredCase {
    id: &'static str,
    kind: CaseKind,
    classification: CorpusClassification,
}

const fn registered(
    id: &'static str,
    kind: CaseKind,
    classification: CorpusClassification,
) -> RegisteredCase {
    RegisteredCase {
        id,
        kind,
        classification,
    }
}

/// The ONLY case-to-runner table. Every frozen case has a runner; there is no list
/// of unsupported cases, so a case nobody executes is a structure error.
const CASE_REGISTRY: [RegisteredCase; 9] = {
    use CaseKind as Kind;
    use CorpusClassification::{AntiGoal, Operation, Solver};
    [
        registered(
            "a_sketch_extrude_blind",
            Kind::SketchExtrudeBlind,
            Operation,
        ),
        registered(
            "b_extrude_throughall_symmetric_twodir",
            Kind::ExtrudeEndConditions,
            Operation,
        ),
        registered(
            "c_boolean_cut_fuse_bodyid",
            Kind::BooleanBodyIdentity,
            Operation,
        ),
        registered(
            "d_fillet_selected_edge",
            Kind::FilletSelectedEdge,
            Operation,
        ),
        registered(
            "e_naming_break_fillet_upstream_edit",
            Kind::NamingAfterEdit,
            AntiGoal,
        ),
        registered("f_symmetric_ambiguity", Kind::SymmetricAmbiguity, AntiGoal),
        registered(
            "g_sketch_solver_drag_constraints",
            Kind::SketchSolver,
            Solver,
        ),
        registered(
            "h_rollback_dirty_timeline",
            Kind::RollbackTimeline,
            Operation,
        ),
        registered("i_multiregion_loop_detection", Kind::MultiRegion, Solver),
    ]
};

impl TryFrom<&str> for CaseKind {
    type Error = String;

    fn try_from(id: &str) -> Result<Self, Self::Error> {
        CASE_REGISTRY
            .iter()
            .find(|case| case.id == id)
            .map(|case| case.kind)
            .ok_or_else(|| format!("unknown corpus case id {id}"))
    }
}

/// Every way the three lists of cases disagree: the files on disk, the coverage
/// manifest and the runner registry must name the same cases exactly once, and the
/// manifest must classify each one as its runner does.
fn registry_problems(
    disk: &[&str],
    manifest: &BTreeMap<String, String>,
    registry: &[RegisteredCase],
) -> Vec<String> {
    let mut problems = Vec::new();
    for case in registry {
        let id = case.id;
        let files = disk.iter().filter(|on_disk| **on_disk == id).count();
        if files != 1 {
            problems.push(format!(
                "{id}: registered, but {files} corpus files carry it"
            ));
        }
        if registry.iter().filter(|other| other.id == id).count() != 1 {
            problems.push(format!("{id}: registered more than once"));
        }
        if registry
            .iter()
            .filter(|other| other.kind == case.kind)
            .count()
            != 1
        {
            problems.push(format!(
                "{id}: shares runner {:?} with another case",
                case.kind
            ));
        }
        let Some(stated) = manifest.get(id) else {
            problems.push(format!(
                "{id}: the coverage manifest classifies no such case"
            ));
            continue;
        };
        match serde_json::from_value::<CorpusClassification>(json!(stated)) {
            Ok(classification) if classification == case.classification => {}
            Ok(classification) => problems.push(format!(
                "{id}: the coverage manifest says {classification:?}, its runner is {:?}",
                case.classification
            )),
            Err(e) => problems.push(format!("{id}: unusable classification: {e}")),
        }
    }
    let known = |id: &str| registry.iter().any(|case| case.id == id);
    for id in disk.iter().filter(|id| !known(id)) {
        problems.push(format!("{id}: a corpus file with no registered runner"));
    }
    for id in manifest.keys().filter(|id| !known(id)) {
        problems.push(format!(
            "{id}: classified by the manifest, but no runner is registered"
        ));
    }
    problems
}
