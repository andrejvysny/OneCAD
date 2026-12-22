/// The only outcome this runner accepts, in the words of the case.
const TIE_OUTCOME: &str = "NeedsRepair STATE with both candidates surfaced.";

fn check_tie(claim: &TieClaim, outcome: &ResolveOutcome) -> Result<(), String> {
    if claim.outcome != TIE_OUTCOME {
        return Err(format!(
            "symmetric tie: the outcome checked is {TIE_OUTCOME:?}, the case states {:?}",
            claim.outcome
        ));
    }
    let ResolveOutcome::NeedsRepair(item) = outcome else {
        return Err(format!("symmetric tie must NeedsRepair, got {outcome:?}"));
    };
    if item.reason != claim.reason {
        return Err(format!(
            "symmetric tie: reason {:?} claimed, got {item:?}",
            claim.reason
        ));
    }
    if item.ladder_failed != claim.ladder_failed {
        return Err(format!(
            "symmetric tie: ladderFailed {:?} claimed, got {item:?}",
            claim.ladder_failed
        ));
    }
    if item.candidates.len() < 2 {
        return Err(format!("symmetric tie surfaced no pair: {item:?}"));
    }
    Ok(())
}

async fn run_symmetric_ambiguity(
    wm: &Session,
    case: &CorpusCase,
    epoch: WorkerEpoch,
) -> Result<(), String> {
    let expected: TieExpected = read_expected(case)?;
    let sketch = rectangle_sketch("corpus-f-box", -20.0, -10.0, 40.0, 20.0);
    let body_record = 0xF011;
    let body = body_of_record(RecordId(Uuid::from_u128(body_record)));
    let timeline = timeline([
        sketch_record_for(0xF010, &sketch),
        extrude_record_for(body_record, sketch.id, 25.0, BooleanMode::NewBody, None),
    ]);
    let (prepared, _) = run_plan(wm, plan_request(&timeline, 0xF012, epoch)).await?;
    if prepared.stopped_reason != StoppedReason::Completed {
        return Err(format!(
            "symmetric box stopped: {:?}",
            prepared.stopped_reason
        ));
    }
    accept(wm, 0xF012, epoch).await?;
    let mesh = mesh_for(wm, body, prepared.prepared_snapshot_id).await?;
    let view = validate_mesh_blob(&mesh).map_err(|e| format!("symmetric MESH1: {e}"))?;
    let centre = Vec3::new_unchecked(
        f64::from(view.bbox_min[0] + view.bbox_max[0]) / 2.0,
        f64::from(view.bbox_min[1] + view.bbox_max[1]) / 2.0,
        f64::from(view.bbox_min[2] + view.bbox_max[2]) / 2.0,
    );
    let result = wm
        .resolve_refs(symmetric_request(
            prepared.prepared_snapshot_id,
            body,
            centre,
        ))
        .await
        .map_err(|e| format!("ResolveRefs failed: {e}"))?;
    match result.as_slice() {
        [resolution] => check_tie(&expected.required, &resolution.outcome),
        other => Err(format!("symmetric tie returned {} rows", other.len())),
    }
}

fn symmetric_request(snapshot_id: SnapshotId, body: BodyId, centre: Vec3) -> ResolveRequest {
    ResolveRequest {
        snapshot_id,
        refs: vec![ResolveRef {
            ref_id: "resolve_symmetric_ref".into(),
            element: ElementRef {
                import_source_identity: None,
                primary: Some(PrimaryRef {
                    body,
                    element: ElementId::new("el_center"),
                    kind: ElementKind::Face,
                    extra: Default::default(),
                }),
                intent: None,
                anchor: Some(AnchorIntent {
                    world_point: centre,
                    surface_uv: Some(Vec2::new_unchecked(0.5, 0.5)),
                    local_frame: None,
                    adjacency_hint: None,
                    extra: Default::default(),
                }),
                extra: Default::default(),
            },
        }],
    }
}

fn point_id(label: &str) -> EntityId {
    EntityId(stable_uuid(label))
}

fn constraint_id(label: &str) -> ConstraintId {
    ConstraintId(stable_uuid(label))
}

fn line_sketch(label: &str, a: Vec2, b: Vec2) -> (Sketch, EntityId, EntityId, EntityId) {
    let mut sketch = Sketch::on_world_plane(SketchId(stable_uuid(label)), label, WorldPlane::XY);
    let p0 = point_id(&format!("{label}:p0"));
    let p1 = point_id(&format!("{label}:p1"));
    let line = point_id(&format!("{label}:line"));
    sketch
        .add_entity(SketchEntity::point(p0, a, false, false))
        .expect("line p0");
    sketch
        .add_entity(SketchEntity::point(p1, b, false, false))
        .expect("line p1");
    sketch
        .add_entity(SketchEntity::line(line, p0, p1, false))
        .expect("line");
    (sketch, p0, p1, line)
}

fn dof_claim<'a>(expected: &'a SolverExpected, state: &str) -> Result<&'a DofClaim, String> {
    expected
        .dof
        .iter()
        .find(|claim| claim.state == state)
        .ok_or_else(|| format!("missing typed DOF claim {state}"))
}

fn is_over_constrained(status: SketchSolveStatus) -> bool {
    matches!(
        status,
        SketchSolveStatus::OverConstrained | SketchSolveStatus::Conflicting
    )
}

fn check_dof(
    expected: &SolverExpected,
    state: &str,
    solve: &SketchUpsertDto,
) -> Result<(), String> {
    let claim = dof_claim(expected, state)?;
    if solve.dof != claim.dof {
        return Err(format!(
            "{state}: DOF {}, expected {}",
            solve.dof, claim.dof
        ));
    }
    let over = is_over_constrained(solve.status);
    if claim.over_constrained.is_some_and(|want| want != over) {
        return Err(format!(
            "{state}: overConstrained {:?} claimed, got {:?}",
            claim.over_constrained, solve.status
        ));
    }
    Ok(())
}

const DOF_STATES: [&str; 3] = [
    "twoFreePoints",
    "afterHorizontal",
    "afterRedundantDuplicateHorizontal",
];

async fn verify_dof(wm: &Session, expected: &SolverExpected) -> Result<(), String> {
    let stated: Vec<&str> = expected.dof.iter().map(|c| c.state.as_str()).collect();
    if stated != DOF_STATES {
        return Err(format!("DOF states run {DOF_STATES:?}, claimed {stated:?}"));
    }
    let (mut dof_sketch, _p0, _p1, line) = line_sketch(
        "corpus-g-dof",
        Vec2::new_unchecked(0.0, 0.0),
        Vec2::new_unchecked(10.0, 0.0),
    );
    let two_free = wm
        .sketch_upsert(&dof_sketch)
        .await
        .map_err(|e| format!("DOF initial: {e}"))?;
    check_dof(expected, DOF_STATES[0], &two_free)?;
    dof_sketch
        .add_constraint(Constraint::Horizontal {
            id: constraint_id("corpus-g-horizontal-1"),
            line,
        })
        .map_err(|e| format!("horizontal: {e:?}"))?;
    let horizontal = wm
        .sketch_upsert(&dof_sketch)
        .await
        .map_err(|e| format!("DOF horizontal: {e}"))?;
    check_dof(expected, DOF_STATES[1], &horizontal)?;
    // The document authoring boundary canonicalizes an identical duplicate before
    // syncing PlaneGCS. The frozen oracle's claim is idempotence, not two solver
    // equations with different ids (which PlaneGCS correctly diagnoses redundant).
    let redundant = wm
        .sketch_upsert(&dof_sketch)
        .await
        .map_err(|e| format!("DOF redundant: {e}"))?;
    check_dof(expected, DOF_STATES[2], &redundant)
}

/// Two pinned points and a distance they cannot have.
async fn verify_conflict(wm: &Session, claim: &ConflictClaim) -> Result<(), String> {
    let at = [
        Vec2::new_unchecked(0.0, 0.0),
        Vec2::new_unchecked(10.0, 0.0),
    ];
    let (mut sketch, p0, p1, _) = line_sketch("corpus-g-conflict", at[0], at[1]);
    let fixed = |label: &str, point: EntityId, at: Vec2| Constraint::Fixed {
        id: constraint_id(label),
        point,
        point_position: CurvePosition::Arbitrary,
        at,
    };
    for constraint in [
        fixed("corpus-g-fixed-0", p0, at[0]),
        fixed("corpus-g-fixed-1", p1, at[1]),
        Constraint::HorizontalDistance {
            id: constraint_id("corpus-g-distance"),
            point1: p0,
            point1_position: CurvePosition::Arbitrary,
            point2: p1,
            point2_position: CurvePosition::Arbitrary,
            value: Scalar::new(25.0),
        },
    ] {
        sketch
            .add_constraint(constraint)
            .map_err(|e| format!("conflict: {e:?}"))?;
    }
    let solve = wm
        .sketch_upsert(&sketch)
        .await
        .map_err(|e| format!("conflict: SketchUpsert: {e}"))?;
    // The case maps the old isOverConstrained onto either state (`newStackMapping`).
    if claim.state != "OverConstrained" || !is_over_constrained(solve.status) {
        return Err(format!(
            "conflict: {} claimed, got {:?}",
            claim.state, solve.status
        ));
    }
    Ok(())
}

async fn run_sketch_solver(wm: &Session, case: &CorpusCase) -> Result<(), String> {
    let expected: SolverExpected = read_expected(case)?;
    verify_dof(wm, &expected).await?;
    verify_conflict(wm, &expected.conflict).await?;
    verify_drags(wm, case, &expected).await
}
