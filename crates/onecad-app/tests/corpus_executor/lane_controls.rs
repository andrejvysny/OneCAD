// Negative controls for "the solver and the geometry lane judge the same planned
// sketch". Each one changes only the PLAN; the case still states its own geometry.

fn planned_sketch_params(records: &mut [OperationRecord]) -> &mut SketchOpParams {
    records
        .iter_mut()
        .find_map(|record| match &mut record.op {
            Operation::Known(KnownOperation::Sketch(params)) => Some(params),
            _ => None,
        })
        .expect("a planned sketch")
}

/// A second, disjoint square: the case still has one region, the plan has two.
fn add_a_second_square(records: &mut Vec<OperationRecord>) {
    let mut extra = rectangle_entities([30.0, 34.0], [30.0, 34.0]);
    for (index, entity) in extra.as_array_mut().expect("lines").iter_mut().enumerate() {
        entity["id"] = json!(stable_uuid(&format!("extra-square:{index}")).to_string());
    }
    let extra = extra.as_array().expect("lines").clone();
    planned_sketch_params(records).entities.extend(extra);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_planned_sketch_does_not_pass_the_case_region_count() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let case = frozen_case("a_sketch_extrude_blind");
    let epoch = reset_document(&wm, "lane-control", wm.epoch())
        .await
        .expect("fresh session");
    let verdict = run_sketch_extrude_blind(&wm, &case, epoch, add_a_second_square).await;
    wm.shutdown().await;
    let error = verdict.expect_err("a plan with two regions is not the frozen case");
    assert!(
        error.contains("expected 1 region(s), detected 2"),
        "{error}"
    );
}

/// The profile keeps naming the frozen sketch, which this plan no longer carries.
fn rename_the_planned_sketch(records: &mut Vec<OperationRecord>) {
    planned_sketch_params(records).sketch = SketchId(stable_uuid("another-sketch"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_profile_must_name_a_region_detected_on_a_sketch_of_its_own_plan() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let case = frozen_case("a_sketch_extrude_blind");
    let epoch = reset_document(&wm, "lane-control", wm.epoch())
        .await
        .expect("fresh session");
    let unplanned = plan_case(&wm, &case, None, rename_the_planned_sketch).await;
    let unplanned = unplanned.err().unwrap_or_default();

    let mut planned = plan_case(&wm, &case, None, |_| ()).await.expect("plan");
    // A real region id, of another sketch: only its owner is wrong.
    let other = detect(&wm, &frozen_case(LOOP_CASE), "regions_rect").await;
    let records = planned
        .timeline
        .records()
        .iter()
        .cloned()
        .map(|mut record| {
            if let Operation::Known(KnownOperation::Extrude(params)) = &mut record.op {
                let profile = params.profile.as_mut().expect("profile");
                profile.region = RegionId::new(other[0].region_id.clone());
            }
            record
        });
    planned.timeline = timeline(records.collect::<Vec<_>>());
    let foreign = check_planned_profiles(&planned);
    let ran = run_plan(&wm, plan_request(&planned.timeline, 0xA1, epoch)).await;
    wm.shutdown().await;

    assert!(unplanned.contains("is not planned"), "{unplanned:?}");
    let foreign = foreign.expect_err("a foreign region id must fail before the plan runs");
    assert!(foreign.contains("was not detected on sketch"), "{foreign}");
    let (prepared, _) = ran.expect("a refused region is a stopped plan, not a crash");
    assert_eq!(
        prepared.stopped_reason,
        StoppedReason::OpFailed,
        "the geometry lane fell back to another region: {prepared:?}"
    );
}
