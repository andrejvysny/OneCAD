// Negative controls for the case registry. None of these starts a worker.

type ManifestMutation = fn(&mut BTreeMap<String, String>);

fn all_frozen_cases() -> Vec<CorpusCase> {
    load_cases().1
}

fn set(manifest: &mut BTreeMap<String, String>, id: &str, value: &str) {
    assert!(manifest.insert(id.into(), value.into()).is_some(), "{id}");
}

#[test]
fn a_manifest_classification_mutation_fails_the_structure_check() {
    let cases = all_frozen_cases();
    let frozen = manifest_classifications();
    assert_eq!(
        structure_problems(&cases, &frozen, &CASE_REGISTRY),
        Vec::<String>::new()
    );

    // (what changed, the case the problem must name, the mutation)
    let mutations: [(&str, &str, ManifestMutation); 6] = [
        ("operation to solver", "a_sketch_extrude_blind", |m| {
            set(m, "a_sketch_extrude_blind", "solver")
        }),
        ("antiGoal to operation", "f_symmetric_ambiguity", |m| {
            set(m, "f_symmetric_ambiguity", "operation")
        }),
        ("misspelled", "d_fillet_selected_edge", |m| {
            set(m, "d_fillet_selected_edge", "operatoin")
        }),
        ("empty", "d_fillet_selected_edge", |m| {
            set(m, "d_fillet_selected_edge", "")
        }),
        ("removed", "g_sketch_solver_drag_constraints", |m| {
            m.remove("g_sketch_solver_drag_constraints");
        }),
        ("added", "z_not_a_case", |m| {
            m.insert("z_not_a_case".into(), "operation".into());
        }),
    ];
    let mut wrong = Vec::new();
    for (name, id, mutate) in mutations {
        let mut manifest = frozen.clone();
        mutate(&mut manifest);
        let problems = structure_problems(&cases, &manifest, &CASE_REGISTRY);
        if !problems.iter().any(|problem| problem.contains(id)) {
            wrong.push(format!("{name}: {problems:?}"));
        }
    }
    assert!(
        wrong.is_empty(),
        "accepted mutations:\n{}",
        wrong.join("\n")
    );
}

#[test]
fn a_registry_or_disk_mismatch_fails_the_structure_check() {
    let manifest = manifest_classifications();
    let frozen = all_frozen_cases();
    let ids: Vec<&str> = frozen.iter().map(|case| case.id.as_str()).collect();
    assert_eq!(
        registry_problems(&ids, &manifest, &CASE_REGISTRY),
        Vec::<String>::new()
    );
    let mut duplicate_runner = CASE_REGISTRY;
    duplicate_runner[1].kind = CASE_REGISTRY[0].kind;
    let mut duplicate_id = CASE_REGISTRY;
    duplicate_id[1].id = CASE_REGISTRY[0].id;
    let extra_file: Vec<&str> = ids.iter().copied().chain(["z_new_case"]).collect();
    let copied_file: Vec<&str> = ids.iter().copied().chain([ids[0]]).collect();
    // (what is wrong, the problem it must raise, the verdict)
    let verdicts = [
        (
            "case without a runner",
            "no registered runner",
            registry_problems(&ids, &manifest, &CASE_REGISTRY[1..]),
        ),
        (
            "file without a runner",
            "z_new_case",
            registry_problems(&extra_file, &manifest, &CASE_REGISTRY),
        ),
        (
            "runner without a file",
            "0 corpus files",
            registry_problems(&ids[1..], &manifest, &CASE_REGISTRY),
        ),
        (
            "two files with one id",
            "2 corpus files",
            registry_problems(&copied_file, &manifest, &CASE_REGISTRY),
        ),
        (
            "two cases on one runner",
            "shares runner",
            registry_problems(&ids, &manifest, &duplicate_runner),
        ),
        (
            "one case registered twice",
            "more than once",
            registry_problems(&ids, &manifest, &duplicate_id),
        ),
    ];
    for (name, wanted, problems) in verdicts {
        assert!(
            problems.iter().any(|problem| problem.contains(wanted)),
            "{name}: {problems:?}"
        );
    }
}
