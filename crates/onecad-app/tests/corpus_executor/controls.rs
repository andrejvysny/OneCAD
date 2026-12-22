// ─────────────────────────────────────────────────────────────────────────────
// Negative controls: the checks above must be able to fail
// ─────────────────────────────────────────────────────────────────────────────

fn prepared_terminal(snapshot: u64) -> PlanEvent {
    PlanEvent::Prepared(PlanPrepared {
        job_id: JobId(Uuid::from_u128(1)),
        prepared_snapshot_id: SnapshotId(snapshot),
        last_valid_step: Some(0),
        stopped_reason: StoppedReason::Completed,
        per_step: Vec::new(),
        history_prefix_hash: HistoryPrefixHash::new(""),
        artifact_meshes: Vec::new(),
    })
}

fn failed_terminal(message: &str) -> PlanEvent {
    PlanEvent::Failed(EngineError::Crashed {
        message: message.into(),
    })
}

#[test]
fn a_plan_stream_needs_exactly_one_terminal() {
    let accepted = outcome_of(vec![prepared_terminal(7)]).expect("one Prepared is a success");
    assert_eq!(accepted.0.prepared_snapshot_id, SnapshotId(7));
    let failed = outcome_of(vec![failed_terminal("boom")]).expect_err("one Failed is a failure");
    assert!(failed.contains("boom"), "{failed}");

    let contradictory = [
        (
            "Prepared then Failed",
            vec![prepared_terminal(1), failed_terminal("late")],
        ),
        (
            "Failed then Prepared",
            vec![failed_terminal("early"), prepared_terminal(1)],
        ),
        (
            "duplicate Prepared",
            vec![prepared_terminal(1), prepared_terminal(2)],
        ),
        (
            "duplicate Failed",
            vec![failed_terminal("first"), failed_terminal("second")],
        ),
    ];
    let mut wrong = Vec::new();
    for (name, stream) in contradictory {
        match outcome_of(stream) {
            Err(error) if error.contains("2 terminal events") => {}
            other => wrong.push(format!("{name}: {:?}", other.map(|_| "accepted"))),
        }
    }
    match outcome_of(Vec::new()) {
        Err(error) if error.contains("no terminal event") => {}
        other => wrong.push(format!("no terminal: {:?}", other.map(|_| "accepted"))),
    }
    assert!(wrong.is_empty(), "misjudged streams:\n{}", wrong.join("\n"));
}

/// The frozen case, parsed afresh so a control may falsify its own copy.
fn frozen_case(id: &str) -> CorpusCase {
    let path = repo_root().join(format!("corpus/cases/{id}.json"));
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("cannot parse {}: {e}", path.display()))
}

fn op_params<'a>(case: &'a mut CorpusCase, op_id: &str) -> &'a mut Value {
    let op = case
        .op_script
        .iter_mut()
        .find(|op| op.op_id == op_id)
        .unwrap_or_else(|| panic!("no op {op_id}"));
    &mut op.params
}

fn rectangle_entities(x: [f64; 2], y: [f64; 2]) -> Value {
    json!([
        { "id": "e1", "type": "Line", "p0": [x[0], y[0]], "p1": [x[1], y[0]] },
        { "id": "e2", "type": "Line", "p0": [x[1], y[0]], "p1": [x[1], y[1]] },
        { "id": "e3", "type": "Line", "p0": [x[1], y[1]], "p1": [x[0], y[1]] },
        { "id": "e4", "type": "Line", "p0": [x[0], y[1]], "p1": [x[0], y[0]] }
    ])
}

/// Turns a frozen case into one its runner must reject.
type Falsify = fn(&mut CorpusCase);

/// A 20x20x12 base (4800) whose cut column (8.75x10x12 = 1050) compensates, so the
/// final volume is still 3750 and only the pre-cut measurement can object.
fn compensated_base(case: &mut CorpusCase) {
    op_params(case, "op_base_box")["distance"] = json!(12.0);
    op_params(case, "op_sketch_cut")["entities"] = rectangle_entities([5.0, 13.75], [5.0, 15.0]);
}

/// A cut that does not go through: the base is right and the result is not.
fn ineffective_cut(case: &mut CorpusCase) {
    op_params(case, "op_throughall_cut")["extrudeMode"] = json!("Blind");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_condition_controls_reject_a_wrong_base_and_an_ineffective_cut() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let controls: [(&str, Falsify, &str); 2] = [
        ("compensated base", compensated_base, "baseBox"),
        ("ineffective cut", ineffective_cut, "afterCut"),
    ];
    let mut wrong = Vec::new();
    for (name, falsify, claim) in controls {
        // A refused control cannot hand its epoch back, so each one starts from the
        // epoch the manager holds.
        let epoch = wm.epoch();
        let mut case = frozen_case("b_extrude_throughall_symmetric_twodir");
        falsify(&mut case);
        match run_extrude_end_conditions(&wm, &case, epoch).await {
            Err(error) if error.contains(claim) && error.contains("not within") => {
                eprintln!("{name}: {error}");
            }
            other => wrong.push(format!("{name}: {other:?}")),
        }
    }
    wm.shutdown().await;
    assert!(
        wrong.is_empty(),
        "controls not caught:\n{}",
        wrong.join("\n")
    );
}

/// The direction checks alone accept both: a larger Add base "grew" and a smaller Cut
/// base "shrank" against a claim the runner never measured.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boolean_controls_reject_a_base_that_does_not_match_its_claim() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let mut wrong = Vec::new();
    for (scenario, claimed) in [("add_fuse", 3500.0), ("cut", 4500.0)] {
        let epoch = reset_document(&wm, scenario, wm.epoch())
            .await
            .expect("fresh session");
        let mut case = frozen_case("c_boolean_cut_fuse_bodyid");
        case.expected[scenario]["baseVolume_mm3"] = json!(claimed);
        match run_boolean_body_identity(&wm, &case, epoch).await {
            Err(error) if error.contains("base") && error.contains("not within") => {
                eprintln!("{scenario}: {error}");
            }
            other => wrong.push(format!("{scenario}: {other:?}")),
        }
    }
    wm.shutdown().await;
    assert!(
        wrong.is_empty(),
        "controls not caught:\n{}",
        wrong.join("\n")
    );
}

fn claim_verdict(claim: Value, actual: BodyLifecycleEvent) -> Result<(), String> {
    let bodies: BTreeMap<String, BodyId> = (1..=3)
        .map(|n| (format!("body_{n}"), BodyId(Uuid::from_u128(0xB0D0 + n))))
        .collect();
    let claims: Vec<LifecycleClaim> =
        serde_json::from_value(json!([claim])).map_err(|e| format!("claim schema: {e}"))?;
    check_lifecycle_claims(&claims, &[actual], &bodies, "control")
}

#[test]
fn a_lifecycle_claim_with_the_wrong_body_fails_and_names_both() {
    let [one, two, three] = [1, 2, 3].map(|n| BodyId(Uuid::from_u128(0xB0D0 + n)));
    let created = json!({ "kind": "created", "bodyId": "body_1" });
    let modified = json!({ "kind": "modified", "bodyId": "body_1" });
    let deleted = json!({ "kind": "deleted", "bodyId": "body_1" });
    let split = json!({ "kind": "split", "parent": "body_1", "children": ["body_1", "body_2"] });
    let merged = json!({ "kind": "merged", "inputs": ["body_1", "body_2"], "winner": "body_1" });
    let split_event = |parent, children: [BodyId; 2]| BodyLifecycleEvent::Split {
        parent,
        children: children.to_vec(),
    };
    let merged_event = |inputs: [BodyId; 2], winner| BodyLifecycleEvent::Merged {
        inputs: inputs.to_vec(),
        winner,
    };

    let right = [
        (&created, BodyLifecycleEvent::Created { body: one }),
        (&modified, BodyLifecycleEvent::Modified { body: one }),
        (&deleted, BodyLifecycleEvent::Deleted { body: one }),
        (&split, split_event(one, [one, two])),
        (&merged, merged_event([one, two], one)),
    ];
    for (claim, event) in right {
        claim_verdict(claim.clone(), event).unwrap_or_else(|e| panic!("{claim}: {e}"));
    }

    // Same kind, valid ids, wrong one: (what is wrong, claim, event, wanted, got).
    let swapped = [
        (
            "created body",
            &created,
            BodyLifecycleEvent::Created { body: two },
            one,
            two,
        ),
        (
            "modified body",
            &modified,
            BodyLifecycleEvent::Modified { body: two },
            one,
            two,
        ),
        (
            "deleted body",
            &deleted,
            BodyLifecycleEvent::Deleted { body: two },
            one,
            two,
        ),
        (
            "split parent",
            &split,
            split_event(two, [one, two]),
            one,
            two,
        ),
        (
            "split survivor",
            &split,
            split_event(one, [two, one]),
            one,
            two,
        ),
        (
            "split child",
            &split,
            split_event(one, [one, three]),
            two,
            three,
        ),
        (
            "merged input",
            &merged,
            merged_event([one, three], one),
            two,
            three,
        ),
        (
            "merged winner",
            &merged,
            merged_event([one, two], two),
            one,
            two,
        ),
    ];
    let mut wrong = Vec::new();
    for (name, claim, event, want, got) in swapped {
        match claim_verdict(claim.clone(), event) {
            Err(e) if e.contains(&want.to_string()) && e.contains(&got.to_string()) => {}
            other => wrong.push(format!("{name}: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "swaps not caught:\n{}", wrong.join("\n"));
}

#[test]
fn a_lifecycle_claim_that_cannot_be_compared_is_an_error() {
    let body = BodyId(Uuid::from_u128(0xB0D1));
    let modified = || BodyLifecycleEvent::Modified { body };
    let split = || BodyLifecycleEvent::Split {
        parent: body,
        children: vec![body],
    };
    let unusable = [
        (
            json!({ "kind": "modified", "bodyId": "body_9" }),
            modified(),
            "body_9",
        ),
        (json!({ "kind": "modified" }), modified(), "bodyId"),
        (
            json!({ "kind": "modified", "bodyId": "body_1", "volume": 1 }),
            modified(),
            "volume",
        ),
        (
            json!({ "kind": "split", "parent": "body_1", "children": ["body_9"] }),
            split(),
            "body_9",
        ),
        (
            json!({ "kind": "split", "parent": "body_1" }),
            split(),
            "children",
        ),
    ];
    let mut wrong = Vec::new();
    for (claim, event, names) in unusable {
        match claim_verdict(claim.clone(), event) {
            Err(e) if e.contains(names) => {}
            other => wrong.push(format!("{claim}: {other:?}")),
        }
    }
    assert!(wrong.is_empty(), "claims accepted:\n{}", wrong.join("\n"));
}

/// The identity check on real events: the cut op's own (never minted) body is a
/// resolvable label, but it is not the body the worker modified.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_real_cut_does_not_satisfy_a_claim_about_another_body() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let mut case = frozen_case("b_extrude_throughall_symmetric_twodir");
    case.body_labels
        .insert("body_cut".into(), "op_throughall_cut".into());
    case.expected["throughAllCut"]["bodyEvents"][0]["bodyId"] = json!("body_cut");
    let verdict = run_extrude_end_conditions(&wm, &case, wm.epoch()).await;
    wm.shutdown().await;
    let error = verdict.expect_err("a claim about another body must fail");
    assert!(
        error.contains("body_cut") && error.contains("Modified"),
        "{error}"
    );
}
