// ─────────────────────────────────────────────────────────────────────────────
// Constrained drags: the sketches of the frozen C++ tests and their positions
// ─────────────────────────────────────────────────────────────────────────────

type Coordinate = (&'static str, usize);

/// What one `positionsAfter` key says about the named points.
enum PositionClaim {
    /// The point's two coordinates.
    At(&'static str),
    /// Every listed coordinate has the claimed value.
    Value(&'static [Coordinate]),
    /// The two coordinates are equal, or not.
    Equal(Coordinate, Coordinate),
}

impl PositionClaim {
    /// A key nobody can judge is an error, not an unread claim.
    fn parse(key: &str) -> Result<Self, String> {
        Ok(match key {
            "bottom" => Self::At("bottom"),
            "east" => Self::At("east"),
            "rp1" => Self::At("rp1"),
            "rp3_opposite_unchanged" => Self::At("rp3"),
            "p1" => Self::At("p1"),
            "p1.x" => Self::Value(&[("p1", 0)]),
            "top_x_equals_bottom_x" => Self::Value(&[("top", 0), ("bottom", 0)]),
            "east_y_equals_west_y" => Self::Value(&[("east", 1), ("west", 1)]),
            "p1.y_equals_p2.y" => Self::Value(&[("p1", 1), ("p2", 1)]),
            "rp2.y==rp1.y" => Self::Equal(("rp2", 1), ("rp1", 1)),
            "rp4.x==rp1.x" => Self::Equal(("rp4", 0), ("rp1", 0)),
            _ => return Err(format!("no reading for the position claim {key}")),
        })
    }
}

/// The first `count` numbers of a claim: `7`, `[0, 9]`, or the case's `"~(-2,-1)"`.
fn claimed_numbers(value: &Value, count: usize) -> Result<Vec<f64>, String> {
    let unreadable = || format!("unreadable position {value}");
    let numbers: Vec<f64> = match value {
        Value::Number(number) => number.as_f64().into_iter().collect(),
        Value::Array(items) => items.iter().filter_map(Value::as_f64).collect(),
        Value::String(text) => text
            .strip_prefix('~')
            .ok_or_else(unreadable)?
            .split(|c: char| !(c.is_ascii_digit() || c == '-' || c == '.'))
            .filter_map(|token| token.parse().ok())
            .take(count)
            .collect(),
        _ => Vec::new(),
    };
    if numbers.len() == count {
        Ok(numbers)
    } else {
        Err(unreadable())
    }
}

fn check_position_claim(
    (key, value): (&String, &Value),
    points: &BTreeMap<&str, [f64; 2]>,
    tolerance: f64,
) -> Result<(), String> {
    let read = |(point, axis): Coordinate| {
        points
            .get(point)
            .map(|at| at[axis])
            .ok_or_else(|| format!("{key}: this drag has no point {point}"))
    };
    // A NaN position is never within the tolerance.
    let near = |a: f64, b: f64| (a - b).abs() <= tolerance;
    let holds = match PositionClaim::parse(key)? {
        PositionClaim::At(point) => {
            let want = claimed_numbers(value, 2).map_err(|e| format!("{key}: {e}"))?;
            near(read((point, 0))?, want[0]) && near(read((point, 1))?, want[1])
        }
        PositionClaim::Value(coordinates) => {
            let want = claimed_numbers(value, 1).map_err(|e| format!("{key}: {e}"))?;
            let mut all = true;
            for coordinate in coordinates {
                all &= near(read(*coordinate)?, want[0]);
            }
            all
        }
        PositionClaim::Equal(a, b) => {
            let want = value.as_bool().ok_or(format!("{key}: not a boolean"))?;
            near(read(a)?, read(b)?) == want
        }
    };
    if holds {
        Ok(())
    } else {
        Err(format!("{key}: {value} claimed, positions are {points:?}"))
    }
}

struct DragFixture {
    sketch: Sketch,
    /// Named as the case names them, where they start; the first one is dragged.
    points: Vec<(&'static str, EntityId, Vec2)>,
}

async fn solve_point_drag(
    wm: &Session,
    sketch: &Sketch,
    dragged: EntityId,
    target: [f64; 2],
    gesture_id: u64,
    (label, status): (&str, &str),
) -> Result<
    (
        onecad_app::dto::DragSolveDto,
        onecad_app::dto::SketchUpsertDto,
    ),
    String,
> {
    let upsert = wm
        .sketch_upsert(sketch)
        .await
        .map_err(|e| format!("{label}: SketchUpsert: {e}"))?;
    wm.begin_gesture(
        &sketch.id.to_string(),
        upsert.sketch_revision,
        gesture_id,
        dragged,
        GestureTarget::point(dragged),
        "",
    )
    .await
    .map_err(|e| format!("{label}: BeginGesture: {e}"))?;
    let solve = wm
        .solve_drag(gesture_id, 1, dragged, target)
        .await
        .map_err(|e| format!("{label}: SolveDrag: {e}"))?;
    if solve.status != status {
        return Err(format!("{label}: expected {status}, got {}", solve.status));
    }
    let end = wm
        .end_gesture(&sketch.id.to_string(), gesture_id, Some(target))
        .await
        .map_err(|e| format!("{label}: EndGesture: {e}"))?;
    Ok((solve, end))
}

/// A line between two named points, not yet constrained.
fn line_drag(id: &str, names: [&'static str; 2], at: [[f64; 2]; 2]) -> (DragFixture, EntityId) {
    let at = at.map(|[x, y]| Vec2::new_unchecked(x, y));
    let (sketch, p0, p1, line) = line_sketch(id, at[0], at[1]);
    let points = vec![(names[0], p0, at[0]), (names[1], p1, at[1])];
    (DragFixture { sketch, points }, line)
}

fn driven_distance_fixture(id: &str) -> Result<DragFixture, String> {
    let (mut fixture, _) = line_drag(id, ["p1", "p2"], [[0.0, 0.0], [10.0, 0.0]]);
    let (centre, circle) = (
        point_id("drag-driven:centre"),
        point_id("drag-driven:circle"),
    );
    let at = Vec2::new_unchecked(5.0, 5.0);
    let ring = SketchEntity::circle(circle, centre, 2.5, false).ok_or("circle rejected")?;
    for entity in [SketchEntity::point(centre, at, false, false), ring] {
        fixture
            .sketch
            .add_entity(entity)
            .map_err(|e| format!("{id}: {e:?}"))?;
    }
    for constraint in [
        Constraint::Distance {
            id: constraint_id("drag-driven:distance"),
            entity1: fixture.points[0].1,
            entity1_position: CurvePosition::Arbitrary,
            entity2: fixture.points[1].1,
            entity2_position: CurvePosition::Arbitrary,
            value: Scalar::new(10.0),
        },
        Constraint::Radius {
            id: constraint_id("drag-driven:radius"),
            entity: circle,
            value: Scalar::new(2.5),
        },
    ] {
        fixture
            .sketch
            .add_constraint(constraint)
            .map_err(|e| format!("{id}: {e:?}"))?;
    }
    Ok(fixture)
}

/// The sketch of one frozen drag; `None` for a drag this runner does not know.
fn drag_fixture(id: &str) -> Result<Option<DragFixture>, String> {
    let constraint = constraint_id(&format!("{id}:constraint"));
    let (mut fixture, constraints) = match id {
        "drag_vertical" => {
            let (fixture, line) = line_drag(id, ["bottom", "top"], [[0.0, 0.0], [0.0, 6.0]]);
            let id = constraint;
            (fixture, vec![Constraint::Vertical { id, line }])
        }
        "drag_horizontal" => {
            let (fixture, line) = line_drag(id, ["east", "west"], [[0.0, 0.0], [12.0, 0.0]]);
            let id = constraint;
            (fixture, vec![Constraint::Horizontal { id, line }])
        }
        "drag_rectangle_corner" => (rectangle_drag_fixture()?, Vec::new()),
        "drag_driven_distance" => (driven_distance_fixture(id)?, Vec::new()),
        "drag_large_horizontal_fixed" => {
            let (fixture, line) = line_drag(id, ["p1", "p2"], [[0.0, 0.0], [200.0, 0.0]]);
            let (_, point, at) = fixture.points[1];
            let pinned = Constraint::Fixed {
                id: constraint_id(&format!("{id}:fixed")),
                point,
                point_position: CurvePosition::Arbitrary,
                at,
            };
            let id = constraint;
            (fixture, vec![Constraint::Horizontal { id, line }, pinned])
        }
        _ => return Ok(None),
    };
    for constraint in constraints {
        fixture
            .sketch
            .add_constraint(constraint)
            .map_err(|e| format!("{id}: {e:?}"))?;
    }
    Ok(Some(fixture))
}

/// Where the case drags to: from its script, or from the `setup` text of the two drags
/// it describes without scripting them.
fn drag_target(case: &CorpusCase, id: &str) -> Result<[f64; 2], String> {
    match id {
        "drag_driven_distance" => return Ok([10.0, 10.0]),
        "drag_large_horizontal_fixed" => return Ok([500.0, 300.0]),
        _ => {}
    }
    let scripted = case
        .op_script
        .iter()
        .find(|op| op.op_type == "SolveDrag" && op.op_id == id)
        .ok_or_else(|| format!("{id}: the case scripts no such drag"))?;
    serde_json::from_value(scripted.params["target"].clone())
        .map_err(|e| format!("{id}: target: {e}"))
}

fn rectangle_drag_fixture() -> Result<DragFixture, String> {
    let label = "drag_rectangle_corner";
    let mut sketch = Sketch::on_world_plane(SketchId(stable_uuid(label)), label, WorldPlane::XY);
    let points = [
        point_id("drag-rect:p0"),
        point_id("drag-rect:p1"),
        point_id("drag-rect:p2"),
        point_id("drag-rect:p3"),
    ];
    let positions = [
        Vec2::new_unchecked(0.0, 0.0),
        Vec2::new_unchecked(10.0, 0.0),
        Vec2::new_unchecked(10.0, 6.0),
        Vec2::new_unchecked(0.0, 6.0),
    ];
    let lines = [
        point_id("drag-rect:l0"),
        point_id("drag-rect:l1"),
        point_id("drag-rect:l2"),
        point_id("drag-rect:l3"),
    ];
    add_rectangle_entities(&mut sketch, points, positions, lines)?;
    add_rectangle_constraints(&mut sketch, points, positions, lines)?;
    let names = ["rp1", "rp2", "rp3", "rp4"];
    let points = (0..4)
        .map(|i| (names[i], points[i], positions[i]))
        .collect();
    Ok(DragFixture { sketch, points })
}

fn add_rectangle_entities(
    sketch: &mut Sketch,
    points: [EntityId; 4],
    positions: [Vec2; 4],
    lines: [EntityId; 4],
) -> Result<(), String> {
    for (id, position) in points.into_iter().zip(positions) {
        sketch
            .add_entity(SketchEntity::point(id, position, false, false))
            .map_err(|e| format!("rectangle point: {e:?}"))?;
    }
    for index in 0..4 {
        sketch
            .add_entity(SketchEntity::line(
                lines[index],
                points[index],
                points[(index + 1) % 4],
                false,
            ))
            .map_err(|e| format!("rectangle line: {e:?}"))?;
    }
    Ok(())
}

fn add_rectangle_constraints(
    sketch: &mut Sketch,
    points: [EntityId; 4],
    positions: [Vec2; 4],
    lines: [EntityId; 4],
) -> Result<(), String> {
    for (index, line) in lines.into_iter().enumerate() {
        let constraint = if index % 2 == 0 {
            Constraint::Horizontal {
                id: constraint_id(&format!("drag-rect:c{index}")),
                line,
            }
        } else {
            Constraint::Vertical {
                id: constraint_id(&format!("drag-rect:c{index}")),
                line,
            }
        };
        sketch
            .add_constraint(constraint)
            .map_err(|e| format!("rectangle constraint: {e:?}"))?;
    }
    sketch
        .add_constraint(Constraint::Fixed {
            id: constraint_id("drag-rect:fixed-opposite"),
            point: points[2],
            point_position: CurvePosition::Arbitrary,
            at: positions[2],
        })
        .map_err(|e| format!("rectangle fixed point: {e:?}"))?;
    Ok(())
}

async fn verify_drag(
    wm: &Session,
    case: &CorpusCase,
    claim: &DragClaim,
    gesture_id: u64,
) -> Result<(), String> {
    let id = claim.id.as_str();
    let fixture = drag_fixture(id)?.ok_or_else(|| format!("{id}: no runner for this drag"))?;
    let target = drag_target(case, id)?;
    let dragged = fixture.points[0].1;
    let judged = (id, claim.status.as_str());
    let (solve, end) =
        solve_point_drag(wm, &fixture.sketch, dragged, target, gesture_id, judged).await?;
    // Both answers carry only what moved.
    let points: BTreeMap<&str, [f64; 2]> = fixture
        .points
        .iter()
        .map(|(name, point, start)| {
            let point = point.to_string();
            let moved = end.solved_positions.get(&point);
            let moved = moved.or_else(|| solve.positions.get(&point));
            (*name, moved.copied().unwrap_or([start.x, start.y]))
        })
        .collect();
    if claim.positions_after.is_empty() {
        return Err(format!("{id}: claims no position"));
    }
    for position in &claim.positions_after {
        check_position_claim(position, &points, claim.tol.unwrap_or(1e-4))
            .map_err(|e| format!("{id}: {e}"))?;
    }
    Ok(())
}

const FROZEN_DRAGS: [&str; 5] = [
    "drag_vertical",
    "drag_horizontal",
    "drag_rectangle_corner",
    "drag_driven_distance",
    "drag_large_horizontal_fixed",
];

async fn verify_drags(
    wm: &Session,
    case: &CorpusCase,
    expected: &SolverExpected,
) -> Result<(), String> {
    let stated: Vec<&str> = expected.drags.iter().map(|c| c.id.as_str()).collect();
    if stated != FROZEN_DRAGS {
        return Err(format!("drags run {FROZEN_DRAGS:?}, claimed {stated:?}"));
    }
    for (claim, gesture_id) in expected.drags.iter().zip(0x7101..) {
        verify_drag(wm, case, claim, gesture_id).await?;
    }
    Ok(())
}
