/// `i_multiregion_loop_detection` — the loop-detector oracle, run through the
/// solver lane's `SketchRegions` (the same verb the extrude profile pick uses).
async fn run_loop_detection(wm: &WorkerManager, case: &CorpusCase) -> Result<(), String> {
    let expected = without_unasserted_region_fields(case.expected.clone());
    let expected: RegionsExpected = serde_json::from_value(expected)
        .map_err(|e| format!("{} expected schema: {e}", case.id))?;
    for op in &case.op_script {
        let recorded = match op.op_id.as_str() {
            "regions_rect" => &expected.rectangle,
            "regions_square_hole" => &expected.square_with_hole,
            "regions_arc_chord" => &expected.arc_and_chord,
            "regions_ellipse" => &expected.ellipse,
            _ => return Err(format!("no typed expected block for {}", op.op_id)),
        };
        let what = format!("{} / {}", case.id, op.op_id);
        let entities = op
            .sketch
            .as_ref()
            .and_then(|s| s.get("entities"))
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{what}: no machine-readable entities"))?;

        let sketch = sketch_from_corpus(&op.op_id, entities).map_err(|e| format!("{what}: {e}"))?;
        wm.sketch_upsert(&sketch)
            .await
            .map_err(|e| format!("{what}: SketchUpsert failed: {e}"))?;
        let detected = wm
            .sketch_regions(&sketch.id.to_string())
            .await
            .map_err(|e| format!("{what}: SketchRegions failed: {e}"))?;
        check_region_claim(&op.op_id, recorded, &detected.regions, &what)?;
    }
    Ok(())
}

fn check_region_claim(
    op_id: &str,
    recorded: &RegionClaim,
    detected: &[SketchRegionDto],
    what: &str,
) -> Result<(), String> {
    let claim = recorded.new_stack.as_deref().unwrap_or(recorded);
    check_region_count(&claim.regions, detected.len(), what)?;
    if let Some(holes) = claim.holes {
        check_hole_ownership(op_id, holes, detected, what)?;
    }
    // `newStack` restates only what diverged. The face with two wires is still one
    // cell of the new detector (the annulus), so the frozen count is read from it.
    if let Some(wires) = claim.wires_in_face.or(recorded.wires_in_face) {
        let owner = hole_owner(op_id, detected, what)?;
        let loops = 1 + owner.holes.len() as u64;
        if loops != wires {
            return Err(format!(
                "{what}: wiresInFace {wires}, region {} has {loops} loop(s)",
                owner.region_id
            ));
        }
    }
    if let Some(floor) = claim.outer_loop_area_gt.or(recorded.outer_loop_area_gt) {
        let [region] = detected else {
            return Err(format!(
                "{what}: an outer loop area needs exactly one region"
            ));
        };
        let area = outer_loop_area(region).map_err(|e| format!("{what}: {e}"))?;
        // `partial_cmp` keeps a NaN area on the failing side.
        if area.partial_cmp(&floor) != Some(std::cmp::Ordering::Greater) {
            return Err(format!(
                "{what}: outer loop area {area} is not above {floor}"
            ));
        }
    }
    Ok(())
}

/// `regions` is either an exact count or the ">=1" the C++ test asserts.
fn check_region_count(claim: &CountClaim, detected: usize, what: &str) -> Result<(), String> {
    match claim {
        CountClaim::Exact(want) if detected as u64 != *want => Err(format!(
            "{what}: expected {want} region(s), detected {detected}"
        )),
        CountClaim::AtLeastOne(token) if token != ">=1" => {
            Err(format!("{what}: unreadable regions claim {token}"))
        }
        CountClaim::AtLeastOne(_) if detected == 0 => Err(format!(
            "{what}: expected at least one region, detected none"
        )),
        _ => Ok(()),
    }
}

/// The scenario whose sketch nests one loop in another: (outer square, inner square),
/// in the case's own entity labels.
const NESTED_LOOPS: (&str, [&str; 4], [&str; 4]) = (
    "regions_square_hole",
    ["e1", "e2", "e3", "e4"],
    ["e5", "e6", "e7", "e8"],
);

fn authored_loop(op_id: &str, labels: &[&str]) -> BTreeSet<String> {
    labels
        .iter()
        .map(|label| corpus_entity_id(op_id, label).to_string())
        .collect()
}

/// The region bounded by exactly this authored loop. Never "the one with a hole":
/// that would move with the hole it is meant to judge.
fn region_bounded_by<'a>(
    outline: &BTreeSet<String>,
    detected: &'a [SketchRegionDto],
    what: &str,
) -> Result<&'a SketchRegionDto, String> {
    let mut matching = detected
        .iter()
        .filter(|region| region.outer_loop.iter().cloned().collect::<BTreeSet<_>>() == *outline);
    match (matching.next(), matching.next()) {
        (Some(region), None) => Ok(region),
        (None, _) => Err(format!("{what}: no region is bounded by {outline:?}")),
        _ => Err(format!("{what}: two regions are bounded by {outline:?}")),
    }
}

/// The region a hole claim is about: the annulus of the nested scenario, else the
/// only region there is.
fn hole_owner<'a>(
    op_id: &str,
    detected: &'a [SketchRegionDto],
    what: &str,
) -> Result<&'a SketchRegionDto, String> {
    let (nested, outer, _) = NESTED_LOOPS;
    if op_id == nested {
        return region_bounded_by(&authored_loop(op_id, &outer), detected, what);
    }
    match detected {
        [region] => Ok(region),
        _ => Err(format!("{what}: no single region can own the hole claim")),
    }
}

fn check_hole_ownership(
    op_id: &str,
    holes: u64,
    detected: &[SketchRegionDto],
    what: &str,
) -> Result<(), String> {
    let owner = hole_owner(op_id, detected, what)?;
    for region in detected {
        let want = if region.region_id == owner.region_id {
            holes
        } else {
            0
        };
        if region.holes.len() as u64 != want {
            return Err(format!(
                "{what}: region {} must own {want} hole(s), it has {}",
                region.region_id,
                region.holes.len()
            ));
        }
    }
    let (nested, _, inner) = NESTED_LOOPS;
    if op_id == nested {
        let inner = authored_loop(op_id, &inner);
        region_bounded_by(&inner, detected, what)?;
        for hole in &owner.holes {
            if hole.iter().cloned().collect::<BTreeSet<_>>() != inner {
                return Err(format!("{what}: hole {hole:?} is not the inner square"));
            }
        }
    }
    Ok(())
}

/// The area inside a region's outer loop, from its fill. Equal to the fill only
/// where nothing is subtracted, so a region with holes is refused.
fn outer_loop_area(region: &SketchRegionDto) -> Result<f64, String> {
    let fill = region
        .preview_triangles
        .as_ref()
        .ok_or("the region has no preview fill")?;
    if !region.holes.is_empty() || fill.holes_subtracted != 0 {
        return Err("the fill of a region with holes is not its outer loop area".into());
    }
    let point = |index: &u32| -> Result<[f64; 2], String> {
        let at = *index as usize * 2;
        match fill.positions.get(at..at + 2) {
            Some(&[u, v]) => Ok([u, v]),
            _ => Err(format!("fill index {index} is out of range")),
        }
    };
    let mut area = 0.0;
    for triangle in fill.indices.chunks(3) {
        let [a, b, c] = triangle else {
            return Err("the fill is not a triangle list".into());
        };
        let (a, b, c) = (point(a)?, point(b)?, point(c)?);
        area += ((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])).abs() / 2.0;
    }
    Ok(area)
}
