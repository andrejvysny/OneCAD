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
    assert_eq!(
        accepted.0.prepared_snapshot_id,
        SnapshotId(7)
    );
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
    let controls: [(&str, fn(&mut CorpusCase), &str); 2] = [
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
    assert!(wrong.is_empty(), "controls not caught:\n{}", wrong.join("\n"));
}
