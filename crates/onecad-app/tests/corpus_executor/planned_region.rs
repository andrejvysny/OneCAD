// ─────────────────────────────────────────────────────────────────────────────
// One planned sketch for both lanes
// ─────────────────────────────────────────────────────────────────────────────

/// A case scenario ready to run: every Extrude names the exact region the solver
/// lane detected on the sketch the same plan carries.
struct PlannedCase {
    timeline: Timeline,
    labels: Labels,
    /// What the solver lane detected, per planned sketch.
    detected: BTreeMap<SketchId, FinishSketchDto>,
}

/// The solver-lane twin of a PLANNED Sketch op, read from its params and from
/// nothing else: the case text must not be able to stand in for the plan.
fn sketch_of_params(params: &SketchOpParams) -> Result<Sketch, String> {
    let mut sketch = Sketch::on_world_plane(params.sketch, "planned", WorldPlane::XY);
    sketch.plane.origin = params.plane.origin;
    sketch.plane.x_axis = params.plane.x_axis;
    sketch.plane.y_axis = params.plane.y_axis;
    sketch.plane.normal = params.plane.normal;
    let entity_id = |id: &str| {
        Uuid::parse_str(id)
            .map(EntityId)
            .map_err(|e| format!("planned entity {id}: {e}"))
    };
    add_corpus_entities(sketch, &params.entities, entity_id)
}

fn planned_sketches(records: &[OperationRecord]) -> impl Iterator<Item = &SketchOpParams> {
    records.iter().filter_map(|record| match &record.op {
        Operation::Known(KnownOperation::Sketch(params)) => Some(params),
        _ => None,
    })
}

/// A corpus profile names its region by position: `r0` is the first detected one.
fn corpus_region_index(region: &RegionId) -> Result<usize, String> {
    region
        .as_str()
        .strip_prefix('r')
        .and_then(|index| index.parse().ok())
        .ok_or_else(|| format!("profile region {region:?} is not a corpus region token"))
}

async fn plan_case(
    wm: &WorkerManager,
    case: &CorpusCase,
    scenario: Option<&str>,
    tamper: Tamper,
) -> Result<PlannedCase, String> {
    let (mut records, labels) = records_of(case, scenario)?;
    tamper(&mut records);
    let mut detected = BTreeMap::new();
    for params in planned_sketches(&records) {
        let id = params.sketch;
        let what = format!("{} / planned sketch {id}", case.id);
        let sketch = sketch_of_params(params).map_err(|e| format!("{what}: {e}"))?;
        wm.sketch_upsert(&sketch)
            .await
            .map_err(|e| format!("{what}: SketchUpsert failed: {e}"))?;
        let regions = wm
            .sketch_regions(&id.to_string())
            .await
            .map_err(|e| format!("{what}: SketchRegions failed: {e}"))?;
        detected.insert(id, regions);
    }
    for record in &mut records {
        let Operation::Known(KnownOperation::Extrude(params)) = &mut record.op else {
            continue;
        };
        let Some(profile) = &mut params.profile else {
            continue;
        };
        let index = corpus_region_index(&profile.region)?;
        let found = detected.get(&profile.sketch).ok_or_else(|| {
            format!(
                "{}: profile sketch {} is not planned",
                case.id, profile.sketch
            )
        })?;
        let region = found.regions.get(index).ok_or_else(|| {
            format!(
                "{}: sketch {} has no region {index}",
                case.id, profile.sketch
            )
        })?;
        profile.region = RegionId::new(region.region_id.clone());
        profile.region_identity_version = Some(found.region_identity_version);
    }
    let planned = PlannedCase {
        timeline: timeline(records),
        labels,
        detected,
    };
    check_planned_profiles(&planned)?;
    Ok(planned)
}

/// The fill of the region an Extrude's profile names, provided that region belongs
/// to the versioned set detected on a sketch of the SAME plan.
fn planned_profile_region<'a>(
    planned: &'a PlannedCase,
    params: &ExtrudeParams,
) -> Result<&'a SketchRegionDto, String> {
    let profile = params
        .profile
        .as_ref()
        .ok_or("planned Extrude has no profile")?;
    if !planned_sketches(planned.timeline.records()).any(|sketch| sketch.sketch == profile.sketch) {
        return Err(format!("profile sketch {} is not planned", profile.sketch));
    }
    let found = planned
        .detected
        .get(&profile.sketch)
        .ok_or_else(|| format!("no detection of planned sketch {}", profile.sketch))?;
    if profile.region_identity_version != Some(found.region_identity_version) {
        return Err(format!(
            "profile identity version {:?}, detected with {}",
            profile.region_identity_version, found.region_identity_version
        ));
    }
    found
        .regions
        .iter()
        .find(|region| region.region_id == profile.region.as_str())
        .ok_or_else(|| {
            format!(
                "profile region {:?} was not detected on sketch {}",
                profile.region, profile.sketch
            )
        })
}

fn planned_extrude(planned: &PlannedCase, record: RecordId) -> Result<&ExtrudeParams, String> {
    let found = planned
        .timeline
        .records()
        .iter()
        .find(|r| r.record_id == record);
    match found.map(|r| &r.op) {
        Some(Operation::Known(KnownOperation::Extrude(params))) => Ok(params),
        _ => Err(format!("record {record} is not a planned Extrude")),
    }
}

fn check_planned_profiles(planned: &PlannedCase) -> Result<(), String> {
    for record in planned.timeline.records() {
        if let Operation::Known(KnownOperation::Extrude(params)) = &record.op {
            planned_profile_region(planned, params)
                .map_err(|e| format!("{}: {e}", record.record_id))?;
        }
    }
    Ok(())
}

/// Cross-lane parity: the volume the GEOMETRY lane swept over `height` is the area
/// the SOLVER lane filled for the same region. Judged apart from the frozen
/// numbers, so two lanes that agree on a count but not on a region still fail.
fn check_lane_parity(
    planned: &PlannedCase,
    record: RecordId,
    height: f64,
    swept_volume: f64,
    what: &str,
) -> Result<(), String> {
    let params = planned_extrude(planned, record)?;
    let area = outer_loop_area(planned_profile_region(planned, params)?)?;
    check_measured_volume(
        area * height,
        1e-6,
        swept_volume,
        &format!("{what} lane parity (solver area {area} x {height})"),
    )
}
