// Negative controls for the loop-detection oracle. Each one keeps the region count
// and the summed hole count, so only a per-region check can object.

const LOOP_CASE: &str = "i_multiregion_loop_detection";

fn corpus_op<'a>(case: &'a CorpusCase, op_id: &str) -> &'a CorpusOp {
    case.op_script
        .iter()
        .find(|op| op.op_id == op_id)
        .unwrap_or_else(|| panic!("no op {op_id}"))
}

/// The real detection of one loop-detector scenario.
async fn detect(wm: &WorkerManager, case: &CorpusCase, op_id: &str) -> Vec<SketchRegionDto> {
    let sketch = corpus_op(case, op_id).sketch.as_ref().expect("sketch");
    let entities = sketch["entities"].as_array().expect("entities");
    let sketch = sketch_from_corpus(op_id, entities).expect("translatable");
    wm.sketch_upsert(&sketch).await.expect("SketchUpsert");
    let detected = wm.sketch_regions(&sketch.id.to_string()).await;
    detected.expect("SketchRegions").regions
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hole_on_the_inner_cell_fails_without_a_count_change() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let case = frozen_case(LOOP_CASE);
    let detected = detect(&wm, &case, "regions_square_hole").await;
    wm.shutdown().await;
    let claim = RegionClaim::read(&case.expected["squareWithHole"]).expect("claim");
    let judge = |regions: &[SketchRegionDto]| {
        check_region_claim("regions_square_hole", &claim, regions, "control")
    };
    judge(&detected).expect("the real detection satisfies the claim");

    let mut moved = detected.clone();
    let owner = moved
        .iter()
        .position(|region| !region.holes.is_empty())
        .expect("one hole");
    let hole = std::mem::take(&mut moved[owner].holes);
    moved[1 - owner].holes = hole;
    let error = judge(&moved).expect_err("a hole on the inner cell must fail");
    assert!(error.contains(&moved[owner].region_id), "{error}");
    assert!(error.contains("must own 1 hole(s), it has 0"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shrunk_ellipse_or_a_false_loop_claim_fails_without_a_count_change() {
    let Some(wm) = connected_worker().await else {
        return;
    };
    let controls: [(&str, &str, Falsify); 3] = [
        ("shrunk ellipse", "area", |case| {
            let op = case
                .op_script
                .iter_mut()
                .find(|op| op.op_id == "regions_ellipse");
            let entity = &mut op.expect("ellipse").sketch.as_mut().expect("sketch")["entities"][0];
            entity["majorR"] = json!(3.0);
            entity["minorR"] = json!(1.5);
        }),
        ("false wire count", "wiresInFace", |case| {
            case.expected["squareWithHole"]["wiresInFace"] = json!(3);
        }),
        ("claim nothing reads", "innerLoopArea_gt", |case| {
            case.expected["ellipse"]["innerLoopArea_gt"] = json!(1.0);
        }),
    ];
    let mut wrong = Vec::new();
    for (name, wanted, falsify) in controls {
        let mut case = frozen_case(LOOP_CASE);
        falsify(&mut case);
        match run_loop_detection(&wm, &case).await {
            Err(error) if error.contains(wanted) => eprintln!("{name}: {error}"),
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
