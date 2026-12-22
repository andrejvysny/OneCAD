// Negative controls for "every frozen claim is asserted, or listed as not asserted".

/// (case, what is false, text the refusal must carry, the falsification)
type ClaimControl = (&'static str, &'static str, &'static str, Falsify);

const DRAGS: &str = "g_sketch_solver_drag_constraints";
const TIMELINE: &str = "h_rollback_dirty_timeline";
const TIE: &str = "f_symmetric_ambiguity";

fn drag_positions<'a>(case: &'a mut CorpusCase, id: &str) -> &'a mut Value {
    case.expected["drags"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .find(|drag| drag["id"] == id)
        .map(|drag| &mut drag["positionsAfter"])
        .unwrap_or_else(|| panic!("no drag {id}"))
}

const FALSE_CLAIMS: [ClaimControl; 30] = [
    ("a_sketch_extrude_blind", "step op", "Revolve", |c| {
        c.expected["perStep"][1]["op"] = json!("Revolve");
    }),
    ("a_sketch_extrude_blind", "volume", "not within", |c| {
        c.expected["perStep"][1]["volume_mm3"] = json!(1000.0);
    }),
    ("a_sketch_extrude_blind", "face count", "BRep faces", |c| {
        c.expected["faceCount"]["value"] = json!(7);
    }),
    (
        "d_fillet_selected_edge",
        "upstream",
        "upstream_of_fillet",
        |c| {
            c.expected["dependency"]["upstream_of_fillet"] = json!([]);
        },
    ),
    ("c_boolean_cut_fuse_bodyid", "direction", "assertion", |c| {
        c.expected["cut"]["assertion"] = json!("updatedVolume > baseVolume + 1.0");
    }),
    (
        "d_fillet_selected_edge",
        "topological order",
        "topoSort",
        |c| {
            c.expected["dependency"]["topoSort"] = json!(["op_fillet_1", "op_extrude_1"]);
        },
    ),
    (
        "d_fillet_selected_edge",
        "downstream",
        "downstream_of_extrude",
        |c| {
            c.expected["dependency"]["downstream_of_extrude"] = json!([]);
        },
    ),
    (TIE, "outcome", "outcome", |c| {
        c.expected["newStack_requiredOutcome"]["outcome"] = json!("autoBind left twin");
    }),
    (TIE, "reason", "reason", |c| {
        c.expected["newStack_requiredOutcome"]["reason"] = json!("no-candidates");
    }),
    (TIE, "ladder level", "ladderFailed", |c| {
        c.expected["newStack_requiredOutcome"]["ladderFailed"] = json!("history");
    }),
    (DRAGS, "conflict", "conflict", |c| {
        c.expected["conflict"]["state"] = json!("UnderConstrained");
    }),
    (DRAGS, "a DOF state nobody runs", "threeFreePoints", |c| {
        let extra = json!({ "state": "threeFreePoints", "dof": 6 });
        c.expected["dof"].as_array_mut().expect("dof").push(extra);
    }),
    (DRAGS, "a drag nobody runs", "drag_new", |c| {
        let extra = json!({ "id": "drag_new", "status": "success", "positionsAfter": {} });
        c.expected["drags"]
            .as_array_mut()
            .expect("drags")
            .push(extra);
    }),
    (DRAGS, "vertical: dragged point", "bottom", |c| {
        drag_positions(c, "drag_vertical")["bottom"] = json!([0, -900]);
    }),
    (DRAGS, "vertical: shared x", "top_x_equals_bottom_x", |c| {
        drag_positions(c, "drag_vertical")["top_x_equals_bottom_x"] = json!(3.0);
    }),
    (DRAGS, "horizontal: dragged point", "east", |c| {
        drag_positions(c, "drag_horizontal")["east"] = json!([-1, -1]);
    }),
    (DRAGS, "horizontal: shared y", "east_y_equals_west_y", |c| {
        drag_positions(c, "drag_horizontal")["east_y_equals_west_y"] = json!(3.0);
    }),
    (DRAGS, "rectangle: dragged corner", "rp1", |c| {
        drag_positions(c, "drag_rectangle_corner")["rp1"] = json!("~(77,77)");
    }),
    (
        DRAGS,
        "rectangle: fixed corner",
        "rp3_opposite_unchanged",
        |c| {
            drag_positions(c, "drag_rectangle_corner")["rp3_opposite_unchanged"] = json!([-5, -5]);
        },
    ),
    (DRAGS, "rectangle: neighbour", "rp2.y==rp1.y", |c| {
        drag_positions(c, "drag_rectangle_corner")["rp2.y==rp1.y"] = json!(false);
    }),
    (DRAGS, "driven: status", "drag_driven_distance", |c| {
        c.expected["drags"][3]["status"] = json!("conflicting");
    }),
    (DRAGS, "driven: dragged point", "p1", |c| {
        drag_positions(c, "drag_driven_distance")["p1"] = json!([10, 11]);
    }),
    (DRAGS, "large: x", "p1.x", |c| {
        drag_positions(c, "drag_large_horizontal_fixed")["p1.x"] = json!(499);
    }),
    (DRAGS, "large: shared y", "p1.y_equals_p2.y", |c| {
        drag_positions(c, "drag_large_horizontal_fixed")["p1.y_equals_p2.y"] = json!("~300");
    }),
    (DRAGS, "a position nobody reads", "p9", |c| {
        drag_positions(c, "drag_driven_distance")["p9"] = json!([0, 0]);
    }),
    (TIMELINE, "deleted ops", "opsDeleted", |c| {
        c.expected["afterRollback"]["opsDeleted"] = json!(true);
    }),
    (TIMELINE, "partial prefix", "partialRegen", |c| {
        c.expected["partialRegen"]["toAppliedCount"] = json!(99);
    }),
    (TIMELINE, "succeeded", "fullRegen", |c| {
        c.expected["fullRegen"]["succeeded"] = json!(0);
    }),
    (TIMELINE, "failed", "fullRegen", |c| {
        c.expected["fullRegen"]["failed"] = json!(3);
    }),
    (TIMELINE, "status", "fullRegen", |c| {
        c.expected["fullRegen"]["status"] = json!("CriticalFailure");
    }),
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_false_frozen_claim_fails_its_case_and_is_named() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let mut wrong = Vec::new();
    for (id, name, wanted, falsify) in FALSE_CLAIMS {
        let epoch = reset_document(&wm, id, wm.epoch()).await.expect("reset");
        let mut case = frozen_case(id);
        falsify(&mut case);
        match execute_case(&wm, &case, epoch).await {
            Err(error) if error.contains(wanted) => eprintln!("{id} / {name}: {error}"),
            other => wrong.push(format!("{id} / {name}: {other:?}")),
        }
    }
    wm.shutdown().await;
    assert!(
        wrong.is_empty(),
        "{} of {} not caught:\n{}",
        wrong.len(),
        FALSE_CLAIMS.len(),
        wrong.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_field_nobody_reads_fails_every_case() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let mut wrong = Vec::new();
    for registered in &CASE_REGISTRY {
        let epoch = reset_document(&wm, registered.id, wm.epoch());
        let epoch = epoch.await.expect("reset");
        let mut case = frozen_case(registered.id);
        case.expected["inventedClaim"] = json!(1);
        match execute_case(&wm, &case, epoch).await {
            Err(error) if error.contains("inventedClaim") => {}
            other => wrong.push(format!("{}: {other:?}", registered.id)),
        }
    }
    wm.shutdown().await;
    assert!(wrong.is_empty(), "not caught:\n{}", wrong.join("\n"));
}

/// JSON pointers of every object below `value` that a runner must read.
fn asserted_objects(value: &Value, at: &str, listed: &[&str], out: &mut Vec<String>) {
    if listed.contains(&at) {
        return;
    }
    match value {
        Value::Object(fields) => {
            out.push(at.to_string());
            for (key, child) in fields.iter().filter(|(key, _)| !is_annotation(key)) {
                asserted_objects(child, &format!("{at}/{key}"), listed, out);
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                asserted_objects(child, &format!("{at}/{index}"), listed, out);
            }
        }
        _ => {}
    }
}

#[test]
fn a_field_nobody_reads_fails_at_every_depth_without_a_worker() {
    let mut wrong = Vec::new();
    let mut tried = 0;
    for frozen in all_frozen_cases() {
        let listed: Vec<&str> = UNASSERTED_CLAIMS
            .iter()
            .filter(|claim| claim.case == frozen.id)
            .map(|claim| claim.pointer)
            .collect();
        let mut objects = Vec::new();
        asserted_objects(&frozen.expected, "", &listed, &mut objects);
        for pointer in objects {
            tried += 1;
            let mut case = frozen_case(&frozen.id);
            let object = case.expected.pointer_mut(&pointer).expect("object");
            object["inventedClaim"] = json!(1);
            if check_expected_schema(&case).is_ok() {
                wrong.push(format!("{} {pointer}", frozen.id));
            }
        }
    }
    eprintln!("{tried} objects tried");
    assert!(tried > CASE_REGISTRY.len(), "nothing was tried");
    assert!(wrong.is_empty(), "accepted in:\n{}", wrong.join("\n"));
}

#[test]
fn a_listed_claim_that_is_gone_is_an_error() {
    let mut case = frozen_case(TIE);
    let fields = case.expected.as_object_mut().expect("expected");
    fields.remove("farMatchControl").expect("listed claim");
    let error = check_expected_schema(&case).expect_err("a stale entry must fail");
    assert!(error.contains("/farMatchControl"), "{error}");
}
