// ─────────────────────────────────────────────────────────────────────────────
// Case model
// ─────────────────────────────────────────────────────────────────────────────

/// One op in a case's `opScript`. Params remain frozen JSON; specialized runners
/// map them onto typed records and typed assertion models.
#[derive(Debug, Deserialize)]
struct CorpusOp {
    #[serde(rename = "opType")]
    op_type: String,
    #[serde(rename = "opId", default)]
    op_id: String,
    #[serde(default)]
    inputs: Vec<Value>,
    #[serde(default = "empty_object")]
    params: Value,
    /// Which independent scenario this op belongs to. The C++ oracles are often
    /// separate documents; running them in one timeline would boolean unrelated
    /// bodies together. Absent ⇒ the case is a single scenario.
    #[serde(default)]
    scenario: Option<String>,
    /// SketchRegions cases carry their geometry here rather than in `params`.
    #[serde(default)]
    sketch: Option<Value>,
}

fn empty_object() -> Value {
    json!({})
}

#[derive(Debug, Deserialize)]
struct CorpusCase {
    id: String,
    #[serde(default)]
    source: Vec<String>,
    #[serde(rename = "opScript")]
    op_script: Vec<CorpusOp>,
    expected: Value,
    /// `bodyLabel → opId that mints it`. A case that names `body_1` as a boolean
    /// target is only runnable if it says who produced that label.
    #[serde(rename = "bodyLabels", default)]
    body_labels: BTreeMap<String, String>,
}

/// A `BodyLifecycleEvent` stated in the case's body LABELS. A field the claim omits,
/// or one nothing here compares, fails to parse instead of passing unread.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum LifecycleClaim {
    Created {
        #[serde(rename = "bodyId")]
        body: String,
    },
    Modified {
        #[serde(rename = "bodyId")]
        body: String,
    },
    Split {
        parent: String,
        children: Vec<String>,
    },
    Merged {
        inputs: Vec<String>,
        winner: String,
    },
    Deleted {
        #[serde(rename = "bodyId")]
        body: String,
    },
}

impl LifecycleClaim {
    /// The exact event this claim demands, with every label resolved.
    fn resolve(&self, bodies: &BTreeMap<String, BodyId>) -> Result<BodyLifecycleEvent, String> {
        let id = |label: &String| {
            bodies
                .get(label)
                .copied()
                .ok_or_else(|| format!("body label {label} names no body of this scenario"))
        };
        let ids = |labels: &[String]| labels.iter().map(id).collect::<Result<Vec<_>, _>>();
        Ok(match self {
            Self::Created { body } => BodyLifecycleEvent::Created { body: id(body)? },
            Self::Modified { body } => BodyLifecycleEvent::Modified { body: id(body)? },
            Self::Split { parent, children } => BodyLifecycleEvent::Split {
                parent: id(parent)?,
                children: ids(children)?,
            },
            Self::Merged { inputs, winner } => BodyLifecycleEvent::Merged {
                inputs: ids(inputs)?,
                winner: id(winner)?,
            },
            Self::Deleted { body } => BodyLifecycleEvent::Deleted { body: id(body)? },
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BooleanDirectionClaim {
    /// The direction the volume must move, as the C++ test wrote it.
    assertion: String,
    #[serde(rename = "baseVolume_mm3")]
    base_volume_mm3: f64,
    body_events: Vec<LifecycleClaim>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BooleanExpected {
    add_fuse: BooleanDirectionClaim,
    cut: BooleanDirectionClaim,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilletResultClaim {
    #[serde(rename = "bodyEvents")]
    body_events: Vec<LifecycleClaim>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FilletExpected {
    dependency: DependencyClaim,
    fillet_result: FilletResultClaim,
}

/// What depends on what, in the case's own op ids.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DependencyClaim {
    #[serde(rename = "topoSort")]
    topo_sort: Vec<String>,
    downstream_of_extrude: Vec<String>,
    upstream_of_fillet: Vec<String>,
}

/// Case e requires an outcome in prose only (`UNASSERTED_CLAIMS`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct NamingExpected {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TieExpected {
    #[serde(rename = "newStack_requiredOutcome")]
    required: TieClaim,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TieClaim {
    outcome: String,
    ladder_failed: LadderLevel,
    reason: RepairReason,
}

#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum VolumeValue {
    Asserted(f64),
    Observed { value: f64 },
}

impl VolumeValue {
    fn value(&self) -> f64 {
        match self {
            Self::Asserted(value) | Self::Observed { value } => *value,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VolumeClaim {
    volume_mm3: Option<VolumeValue>,
    #[serde(default, alias = "volume_tol")]
    tol: Option<f64>,
    #[serde(rename = "bodyEvents", default)]
    body_events: Vec<LifecycleClaim>,
}

/// The through-all case claims BOTH volumes, and that one body carries them.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ThroughAllClaim {
    base_box: VolumeClaim,
    after_cut: VolumeClaim,
    body_events: Vec<LifecycleClaim>,
    target_body_preserved: bool,
}

impl VolumeClaim {
    fn value(&self) -> Result<f64, String> {
        self.volume_mm3
            .as_ref()
            .map(VolumeValue::value)
            .ok_or_else(|| "volume_mm3 missing".into())
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StepClaim {
    step_index: usize,
    op: String,
    regions: Option<u64>,
    solids: Option<u64>,
    /// Named outright: `camelCase` turns these into keys the case does not have, and
    /// the volume then reads as "not claimed".
    #[serde(rename = "volume_mm3")]
    volume_mm3: Option<VolumeValue>,
    #[serde(rename = "volume_tol")]
    volume_tol: Option<f64>,
    #[serde(default)]
    body_events: Vec<LifecycleClaim>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SketchExtrudeExpected {
    per_step: Vec<StepClaim>,
    face_count: DerivedCount,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DerivedCount {
    value: u64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EndConditionExpected {
    through_all_cut: ThroughAllClaim,
    two_direction: VolumeClaim,
    symmetric: VolumeClaim,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CountClaim {
    Exact(u64),
    AtLeastOne(String),
}

/// Every field of a region block is asserted, except the prose `REGION_PROSE` and the
/// common annotations; anything else fails to parse.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RegionClaim {
    regions: CountClaim,
    holes: Option<u64>,
    /// `countWires` of the face carrying the hole: its outer loop plus its holes.
    wires_in_face: Option<u64>,
    #[serde(rename = "outerLoopArea_gt")]
    outer_loop_area_gt: Option<f64>,
    new_stack: Option<Box<RegionClaim>>,
}

/// Prose in a region block. Not a common annotation: elsewhere `reason` is a claim.
const REGION_PROSE: &str = "reason";

fn without_region_prose(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        fields.remove(REGION_PROSE);
        fields.values_mut().for_each(without_region_prose);
    }
}

fn read_regions(case: &CorpusCase) -> Result<RegionsExpected, String> {
    let mut claims = asserted_claims(case)?;
    without_region_prose(&mut claims);
    serde_json::from_value(claims).map_err(|e| format!("{} expected schema: {e}", case.id))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RegionsExpected {
    rectangle: RegionClaim,
    square_with_hole: RegionClaim,
    arc_and_chord: RegionClaim,
    ellipse: RegionClaim,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DofClaim {
    state: String,
    dof: u32,
    #[serde(rename = "overConstrained")]
    over_constrained: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DragClaim {
    id: String,
    status: String,
    tol: Option<f64>,
    /// Read key by key (`PositionClaim`).
    positions_after: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConflictClaim {
    state: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SolverExpected {
    dof: Vec<DofClaim>,
    conflict: ConflictClaim,
    drags: Vec<DragClaim>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CursorClaim {
    op_count: usize,
    applied_op_count: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RollbackClaim {
    applied_op_count: usize,
    ops_deleted: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OrderClaim {
    op1: usize,
    op2: usize,
    op3: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InsertClaim {
    op_count: usize,
    order: OrderClaim,
    applied_op_count: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PartialRegenClaim {
    to_applied_count: usize,
    status: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FullRegenClaim {
    to_applied_count: usize,
    status: String,
    succeeded: usize,
    failed: usize,
    skipped: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RollbackExpected {
    after_two_extrudes: CursorClaim,
    after_rollback: RollbackClaim,
    after_insert_at_cursor: InsertClaim,
    partial_regen: PartialRegenClaim,
    full_regen: FullRegenClaim,
}

fn repo_root() -> PathBuf {
    PathBuf::from(std::env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn case_paths() -> Vec<PathBuf> {
    let dir = repo_root().join("corpus").join("cases");
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("corpus dir {} unreadable: {e}", dir.display()))
        .filter_map(|e| {
            let p = e.ok()?.path();
            p.extension()
                .and_then(|x| x.to_str())
                .filter(|&x| x == "json")?;
            Some(p)
        })
        .collect();
    paths.sort();
    paths
}

/// The corpus classification the COVERAGE MANIFEST declares, verbatim. A value that
/// is not a string becomes the empty one, which `registry_problems` refuses.
fn manifest_classifications() -> BTreeMap<String, String> {
    let path = repo_root().join("docs/qa/modeling-operation-coverage.json");
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("coverage manifest {} unreadable: {e}", path.display()));
    let manifest: Value = serde_json::from_str(&raw).expect("coverage manifest parses");
    manifest["corpusCases"]
        .as_object()
        .expect("coverage manifest has corpusCases")
        .iter()
        .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
        .collect()
}

/// A deterministic UUID from a label (FNV-1a over the bytes, twice, for 128 bits).
/// Determinism is the point: two runs of the same corpus case must address the
/// same document and the same sketch, or a "stable across replay" assertion is
/// only ever asserting that random ids differ.
fn stable_uuid(label: &str) -> Uuid {
    stable_uuid_of(label.as_bytes())
}

fn stable_uuid_of(bytes: &[u8]) -> Uuid {
    let fnv = |seed: u64, bytes: &[u8]| {
        bytes.iter().fold(seed, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        })
    };
    let high = fnv(0xcbf2_9ce4_8422_2325, bytes);
    let low = fnv(high, bytes);
    Uuid::from_u128((u128::from(high) << 64) | u128::from(low))
}

fn real_worker() -> Option<PathBuf> {
    resolve_worker_path()
}

// ─────────────────────────────────────────────────────────────────────────────
// Timeline construction
// ─────────────────────────────────────────────────────────────────────────────
