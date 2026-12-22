// ─────────────────────────────────────────────────────────────────────────────
// Case runners
// ─────────────────────────────────────────────────────────────────────────────

/// The id of a case's entity label (`"e1"`) inside the sketch named `sketch`.
fn corpus_entity_id(sketch: &str, entity: &str) -> EntityId {
    EntityId(stable_uuid(&format!("{sketch}:{entity}")))
}

/// A core [`Sketch`] from a case's machine-readable entity list.
///
/// The corpus states geometry the way the C++ oracle drew it — a Line by its two
/// endpoints, an Arc by centre/radius/endpoints — while the core models a Line by
/// two POINT ENTITIES and an Arc by centre plus sweep ANGLES. This is that
/// translation, and nothing more: no constraint is invented, because region
/// detection closes loops on coincident COORDINATES, and adding solver constraints
/// here would silently change what the oracle is being asked.
fn sketch_from_corpus(label: &str, entities: &[Value]) -> Result<Sketch, String> {
    let sketch = Sketch::on_world_plane(SketchId(stable_uuid(label)), label, WorldPlane::XY);
    add_corpus_entities(sketch, entities, |id| Ok(corpus_entity_id(label, id)))
}

/// `entity_id` turns the `id` an entity states into the one the sketch uses.
fn add_corpus_entities(
    mut sketch: Sketch,
    entities: &[Value],
    entity_id: impl Fn(&str) -> Result<EntityId, String>,
) -> Result<Sketch, String> {
    let mut next: u128 = 0;
    let mut fresh = |sketch: &mut Sketch, at: Vec2| -> Result<EntityId, String> {
        next += 1;
        let id = EntityId(Uuid::from_u128(next | (1 << 96)));
        sketch
            .add_entity(SketchEntity::point(id, at, false, false))
            .map_err(|e| format!("point {id:?}: {e:?}"))?;
        Ok(id)
    };
    let vec2 = |value: &Value, key: &str| -> Result<Vec2, String> {
        let arr = value
            .get(key)
            .and_then(Value::as_array)
            .ok_or(format!("missing {key}"))?;
        let (x, y) = (
            arr.first()
                .and_then(Value::as_f64)
                .ok_or(format!("{key}[0]"))?,
            arr.get(1)
                .and_then(Value::as_f64)
                .ok_or(format!("{key}[1]"))?,
        );
        Ok(Vec2::new_unchecked(x, y))
    };
    let number = |value: &Value, key: &str| -> Result<f64, String> {
        value
            .get(key)
            .and_then(Value::as_f64)
            .ok_or(format!("missing {key}"))
    };

    for entity in entities {
        let id = entity_id(entity.get("id").and_then(Value::as_str).unwrap_or("?"))?;
        match entity.get("type").and_then(Value::as_str) {
            Some("Line") => {
                let start = fresh(&mut sketch, vec2(entity, "p0")?)?;
                let end = fresh(&mut sketch, vec2(entity, "p1")?)?;
                sketch
                    .add_entity(SketchEntity::line(id, start, end, false))
                    .map_err(|e| format!("line: {e:?}"))?;
            }
            Some("Arc") => {
                let centre_at = vec2(entity, "center")?;
                let centre = fresh(&mut sketch, centre_at)?;
                let radius = number(entity, "radius")?;
                // The corpus gives the arc's ENDPOINTS; the core wants sweep angles.
                let angle = |point: Vec2| (point.y - centre_at.y).atan2(point.x - centre_at.x);
                let arc = SketchEntity::arc(
                    id,
                    centre,
                    radius,
                    angle(vec2(entity, "start")?),
                    angle(vec2(entity, "end")?),
                    false,
                )
                .ok_or("arc rejected (non-finite radius/angles)")?;
                sketch.add_entity(arc).map_err(|e| format!("arc: {e:?}"))?;
            }
            Some("Circle") => {
                let centre = fresh(&mut sketch, vec2(entity, "center")?)?;
                let circle = SketchEntity::circle(id, centre, number(entity, "radius")?, false)
                    .ok_or("circle rejected (non-finite radius)")?;
                sketch
                    .add_entity(circle)
                    .map_err(|e| format!("circle: {e:?}"))?;
            }
            Some("Ellipse") => {
                let centre = fresh(&mut sketch, vec2(entity, "center")?)?;
                let ellipse = SketchEntity::ellipse(
                    id,
                    centre,
                    number(entity, "majorR")?,
                    number(entity, "minorR")?,
                    number(entity, "rotation").unwrap_or(0.0),
                    false,
                )
                .ok_or("ellipse rejected (non-finite radii)")?;
                sketch
                    .add_entity(ellipse)
                    .map_err(|e| format!("ellipse: {e:?}"))?;
            }
            other => return Err(format!("entity type {other:?} has no corpus translation")),
        }
    }
    Ok(sketch)
}

/// `a_sketch_extrude_blind` — the whole expected block, not just the last volume:
/// the sketch step's region count, the extrude step's body events, solid count and
/// volume, and the derived face count.
async fn run_sketch_extrude_blind(
    wm: &Session,
    case: &CorpusCase,
    epoch: WorkerEpoch,
    tamper: Tamper,
) -> Result<(), String> {
    let expected: SketchExtrudeExpected = read_expected(case)?;
    let mut planned = plan_case(wm, case, None, tamper).await?;
    let mut bodies = scenario_bodies(case, None, &mut planned.labels);
    // The case names `body_1` without a `bodyLabels` entry; its one body-minting op
    // is the extrude, and that is the only thing the label can mean.
    let extrude = RecordId(planned.labels.uuid("op_extrude_1"));
    bodies
        .entry("body_1".into())
        .or_insert_with(|| body_of_record(extrude));
    let (prepared, events) = run_plan(wm, plan_request(&planned.timeline, 0xA, epoch)).await?;
    if prepared.stopped_reason != StoppedReason::Completed {
        return Err(format!("plan stopped: {:?}", prepared.stopped_reason));
    }
    accept(wm, 0xA, epoch).await?;

    for step_expected in &expected.per_step {
        let index = step_expected.step_index;
        let what = format!("{} step {index}", case.id);

        let scripted = case.op_script.get(index).map(|op| op.op_type.as_str());
        if scripted != Some(step_expected.op.as_str()) {
            return Err(format!(
                "{what}: claims a {}, the script has {scripted:?}",
                step_expected.op
            ));
        }

        // The sketch step's region oracle, read from the solver lane the frontend uses
        // and from the sketch the PLAN carries at this step.
        if let Some(regions) = step_expected.regions {
            let step = planned.timeline.records().get(index..=index);
            let sketch = planned_sketches(step.unwrap_or_default())
                .next()
                .ok_or_else(|| format!("{what}: no planned sketch"))?;
            let detected = planned.detected[&sketch.sketch].regions.len();
            check_region_count(&CountClaim::Exact(regions), detected, &what)?;
        }

        check_lifecycle_claims(
            &step_expected.body_events,
            events.get(&index).map_or(&[], Vec::as_slice),
            &bodies,
            &what,
        )?;

        if let Some(solids) = step_expected.solids {
            let produced = prepared
                .per_step
                .iter()
                .find(|s| s.step_index == index)
                .map_or(0, |s| s.body_ids.len());
            if produced as u64 != solids {
                return Err(format!(
                    "{what}: expected {solids} solid(s), got {produced}"
                ));
            }
        }

        if let Some(volume) = &step_expected.volume_mm3 {
            let body = prepared
                .per_step
                .iter()
                .find(|s| s.step_index == index)
                .and_then(|s| s.body_ids.first().copied())
                .ok_or_else(|| format!("{what}: no body to measure"))?;
            let measured = volume_of(wm, body).await?;
            check_measured_volume(
                volume.value(),
                step_expected.volume_tol.unwrap_or(1e-6),
                measured,
                &what,
            )?;
            let height = planned_extrude(&planned, extrude)?.distance.value;
            check_lane_parity(&planned, extrude, height, measured, &what)?;

            // `faceCount` is recorded as derived-not-asserted (the C++ test checks
            // volume + validity only). Verifying it here is exactly what the case
            // asks for — "verify against worker output" — and it is the assertion
            // that would catch a prism built from the wrong profile at the right
            // volume.
            let faces = expected.face_count.value;
            let actual = topology_of(wm, body).await?;
            if let Some(solids) = step_expected.solids {
                if u64::from(actual.solid_count) != solids {
                    return Err(format!(
                        "{what}: expected {solids} BRep solid(s), got {}",
                        actual.solid_count
                    ));
                }
            }
            if u64::from(actual.face_count) != faces {
                return Err(format!(
                    "{what}: expected {faces} BRep faces, got {}",
                    actual.face_count
                ));
            }
        }
    }
    Ok(())
}

async fn run_and_accept(
    wm: &Session,
    plan: PlanRequest,
    job: u128,
    epoch: WorkerEpoch,
    what: &str,
) -> Result<PlanOutcome, String> {
    let (prepared, events) = run_plan(wm, plan).await?;
    if prepared.stopped_reason != StoppedReason::Completed {
        return Err(format!(
            "{what}: plan stopped: {:?}",
            prepared.stopped_reason
        ));
    }
    accept(wm, job, epoch).await?;
    Ok((prepared, events))
}

/// The through-all cut, planned in TWO stages because its two volumes never exist on
/// the same head: the base box is accepted and measured first, then the cut runs on
/// it. Measured only at the end, a wrong base whose cut compensates looks correct.
async fn run_through_all_cut(
    wm: &Session,
    case: &CorpusCase,
    claim: &ThroughAllClaim,
    epoch: WorkerEpoch,
) -> Result<(), String> {
    let what = format!("{} / throughAllCut", case.id);
    let mut planned = plan_case(wm, case, Some("throughAllCut"), |_| ()).await?;
    let base_record = RecordId(planned.labels.uuid("op_base_box"));
    let cut_record = RecordId(planned.labels.uuid("op_throughall_cut"));
    let bodies = scenario_bodies(case, Some("throughAllCut"), &mut planned.labels);
    let full = &planned.timeline;
    let body = body_of_record(base_record);
    let cut_from = full
        .index_of(base_record)
        .ok_or_else(|| format!("{what}: no base box step"))?
        + 1;

    let base = timeline(full.records().iter().take(cut_from).cloned());
    let base_what = format!("{what} baseBox");
    run_and_accept(
        wm,
        plan_request(&base, 0xB1, epoch),
        0xB1,
        epoch,
        &base_what,
    )
    .await?;
    let base_volume = volume_of(wm, body).await?;
    check_volume_claim(&claim.base_box, base_volume, &base_what)?;
    let base_height = planned_extrude(&planned, base_record)?.distance.value;
    check_lane_parity(&planned, base_record, base_height, base_volume, &base_what)?;

    let cut_plan = plan_request_from(full, 0xB4, epoch, cut_from);
    let (prepared, events) = run_and_accept(wm, cut_plan, 0xB4, epoch, &what).await?;
    check_lifecycle_claims(
        &claim.body_events,
        events.values().next_back().map_or(&[], Vec::as_slice),
        &bodies,
        &what,
    )?;
    let outputs = prepared
        .per_step
        .last()
        .map(|step| step.body_ids.as_slice());
    if (outputs == Some(&[body])) != claim.target_body_preserved {
        return Err(format!(
            "{what}: targetBodyPreserved is {}, base body {body}, cut produced {outputs:?}",
            claim.target_body_preserved
        ));
    }
    let after_what = format!("{what} afterCut");
    let after = volume_of(wm, body).await?;
    check_volume_claim(&claim.after_cut, after, &after_what)?;
    // The cut column runs through the whole base, whatever `distance` says.
    let removed = base_volume - after;
    check_lane_parity(&planned, cut_record, base_height, removed, &after_what)
}

/// `b_extrude_throughall_symmetric_twodir` — three INDEPENDENT scenarios (the C++
/// oracles are separate documents), each its own plan against a reset session.
async fn run_extrude_end_conditions(
    wm: &Session,
    case: &CorpusCase,
    mut epoch: WorkerEpoch,
) -> Result<WorkerEpoch, String> {
    let expected: EndConditionExpected = read_expected(case)?;
    epoch = reset_document(wm, "throughAllCut", epoch).await?;
    run_through_all_cut(wm, case, &expected.through_all_cut, epoch).await?;

    let scenarios: [(&str, &VolumeClaim, u128, &str); 2] = [
        ("twoDirection", &expected.two_direction, 0xB2, "op_twodir"),
        ("symmetric", &expected.symmetric, 0xB3, "op_symmetric"),
    ];
    for (scenario, claim, job, body_op) in scenarios {
        epoch = reset_document(wm, scenario, epoch).await?;
        let what = format!("{} / {scenario}", case.id);
        let mut planned = plan_case(wm, case, Some(scenario), |_| ()).await?;
        let plan = plan_request(&planned.timeline, job, epoch);
        let (_, events) = run_and_accept(wm, plan, job, epoch, &what).await?;
        let record = RecordId(planned.labels.uuid(body_op));
        let body = body_of_record(record);
        // `symmetric` states no body events: the C++ suite never captured any.
        if !claim.body_events.is_empty() {
            check_lifecycle_claims(
                &claim.body_events,
                events.values().next_back().map_or(&[], Vec::as_slice),
                &scenario_bodies(case, Some(scenario), &mut planned.labels),
                &what,
            )?;
        }
        let volume = volume_of(wm, body).await?;
        check_volume_claim(claim, volume, &what)?;
        // `distance` is the TOTAL of a Symmetric; the second direction adds its own.
        let params = planned_extrude(&planned, record)?;
        let second = if params.two_directions {
            params.distance2.value
        } else {
            0.0
        };
        let height = params.distance.value + second;
        check_lane_parity(&planned, record, height, volume, &what)?;
    }
    Ok(epoch)
}
