//! ONECAD-325: records that name topology only by bare element id. Their owner body is
//! known from the persisted element index or not at all; it is never guessed.
use super::*;
use onecad_core::{
    document::{
        record::{
            BooleanMode, ChamferParams, FilletParams, OperationRecord, RevolveParams, ShellParams,
            SweepParams,
        },
        refs::{AxisRef, SketchRegionRef},
        variables::Scalar,
    },
    ids::{ElementId, RecordId, RegionId, SnapshotId, TopoKey},
};

const TEST: &str = "legacy_elements::bare_element_inputs_join_the_deletion_closure";
const VARIANTS: [&str; 4] = ["live", "suppressed", "failed", "rolled-back"];

fn fillet_id() -> RecordId {
    RecordId(Uuid::from_u128(0x325f00))
}
fn chamfer_id() -> RecordId {
    RecordId(Uuid::from_u128(0x325c00))
}
fn independent_id() -> RecordId {
    RecordId(Uuid::from_u128(0x325a00))
}
fn probe_id() -> RecordId {
    RecordId(Uuid::from_u128(0x325b00))
}

#[test]
fn bare_element_inputs_join_the_deletion_closure() {
    native_plate_support::required_worker();
    if let Ok(phase) = std::env::var("ONECAD_NATIVE_PLATE_TEST_PHASE") {
        let root = PathBuf::from(std::env::var_os("ONECAD_NATIVE_PLATE_TEST_ROOT").unwrap());
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        match phase.as_str() {
            "author" => runtime.block_on(author(&root)),
            "delete" => runtime.block_on(delete_reopened(&root)),
            "deleted" => runtime.block_on(check_deleted(&root)),
            _ => panic!("unknown phase {phase}"),
        }
        return;
    }
    let root = tempfile::tempdir().unwrap();
    for phase in ["author", "delete", "deleted"] {
        native_plate_support::run_isolated_phase(root.path(), phase, TEST);
    }
}

fn fillet(id: RecordId, name: &str, edge: ElementId, radius: f64) -> OperationRecord {
    let op = Operation::Known(KnownOperation::Fillet(FilletParams {
        radius: Scalar::new(radius),
        edge_ids: vec![edge],
        edges: Vec::new(),
        chain_tangent_edges: true,
        tangent_closure_version: None,
        overflow: None,
        overflow_version: None,
        extra: Default::default(),
    }));
    OperationRecord::new(id, 0, name, op)
}

fn chamfer(edge: ElementId, radius: f64) -> OperationRecord {
    let params = serde_json::json!({ "radius": radius, "edgeIds": [edge] });
    let params: ChamferParams = serde_json::from_value(params).unwrap();
    let op = Operation::Known(KnownOperation::Chamfer(params));
    OperationRecord::new(chamfer_id(), 0, "Legacy chamfer", op)
}

/// The vertical straight edges of `body`, by their snapshot-scoped keys.
async fn vertical_edges(harness: &Harness, body: BodyId) -> Vec<TopoKey> {
    let bytes = api::get_mesh(
        &harness.state,
        body.to_string(),
        "coarse".into(),
        None,
        None,
    )
    .await
    .unwrap();
    let view = onecad_protocol::mesh::MeshView::decode(&bytes, Default::default()).unwrap();
    (0..view.header().edge_count as usize)
        .filter(|&edge| {
            let span = view.edge_range(edge).unwrap();
            let point = |at: u32| view.edge_point(at as usize).unwrap();
            let (a, b) = (point(span.first), point(span.first + span.count - 1));
            (a[0] - b[0]).abs() < 1e-3 && (a[1] - b[1]).abs() < 1e-3 && (a[2] - b[2]).abs() > 1.0
        })
        .map(|edge| TopoKey::new(view.edge_id(edge).unwrap()))
        .collect()
}

/// A fixture body with enough corners to carry two independent edge features.
async fn cornered_body(harness: &Harness) -> (BodyId, Vec<TopoKey>) {
    for index in 0..4 {
        let body = BodyId(Uuid::from_u128(0x307a00 + index));
        let edges = vertical_edges(harness, body).await;
        if edges.len() >= 4 {
            return (body, edges);
        }
    }
    panic!("the fixture has polygonal bodies");
}

async fn promote(harness: &Harness, body: BodyId, keys: Vec<TopoKey>) -> Vec<ElementId> {
    let snapshot: SnapshotId = api::preview_context(&harness.state)
        .await
        .unwrap()
        .snapshot_id;
    let mut guard = harness.state.runtime.lock().await;
    let runtime = guard.as_mut().unwrap();
    let picks = keys.into_iter().map(|key| (key, None)).collect();
    let promoted = runtime.promote_selection(snapshot, body, picks).await;
    promoted
        .unwrap()
        .into_iter()
        .map(|element| ElementId::new(element.element_id))
        .collect()
}

async fn apply(harness: &Harness, command: EditCommand) {
    let projection = api::apply_edit_command(&harness.state, harness.host.clone(), command)
        .await
        .unwrap();
    harness.terminal(&projection).await;
}

async fn add(harness: &Harness, record: OperationRecord) {
    let at_cursor = true;
    apply(harness, EditCommand::AddOperation { record, at_cursor }).await;
}

async fn records(harness: &Harness) -> Vec<OperationRecord> {
    let ids = harness.projection().await.features;
    let mut out = Vec::new();
    for feature in ids {
        let id = feature.id.parse().unwrap();
        out.push(api::get_operation_record(&harness.state, id).await.unwrap());
    }
    out
}

async fn has(harness: &Harness, id: RecordId) -> bool {
    records(harness).await.iter().any(|r| r.record_id == id)
}

async fn author(root: &Path) {
    for variant in VARIANTS {
        let harness = harness(&root.join(format!("author-{variant}"))).await;
        build(&harness).await;
        let (body, mut keys) = cornered_body(&harness).await;
        keys.truncate(2);
        let edges = promote(&harness, body, keys).await;
        let other = vertical_edges(&harness, extra_body()).await;
        let other = if other.is_empty() {
            independent_edge(&harness).await
        } else {
            other[0].clone()
        };
        let other = promote(&harness, extra_body(), vec![other]).await;
        std::fs::write(root.join(format!("{variant}.body")), body.to_string()).unwrap();

        let radius = if variant == "failed" { 900.0 } else { 1.0 };
        let mut legacy = [
            fillet(fillet_id(), "Legacy fillet", edges[0].clone(), radius),
            chamfer(edges[1].clone(), radius),
        ];
        for record in &mut legacy {
            record.suppressed = variant == "suppressed";
        }
        add(
            &harness,
            fillet(
                independent_id(),
                "Independent fillet",
                other[0].clone(),
                1.0,
            ),
        )
        .await;
        for record in legacy {
            add(&harness, record).await;
        }
        if variant == "rolled-back" {
            let cursor = records(&harness).await.len() - 2;
            apply(&harness, EditCommand::SetRollback { cursor }).await;
        }
        save(&harness, &root.join(format!("{variant}.onecad"))).await;
        harness.close().await;
    }
}

/// The independent body is extruded along Y, so its long edges are not vertical.
async fn independent_edge(harness: &Harness) -> TopoKey {
    let id = extra_body().to_string();
    let bytes = api::get_mesh(&harness.state, id, "coarse".into(), None, None)
        .await
        .unwrap();
    let view = onecad_protocol::mesh::MeshView::decode(&bytes, Default::default()).unwrap();
    TopoKey::new(view.edge_id(0).unwrap())
}

async fn open(root: &Path, host: &str, name: &str) -> Harness {
    let harness = Harness::new(&root.join(host)).await;
    let path = root.join(format!("{name}.onecad"));
    let path = path.to_string_lossy().into_owned();
    api::open_document(&harness.state, harness.host.clone(), path, None)
        .await
        .unwrap();
    harness.terminal(&harness.projection().await).await;
    harness
}

fn ids(plan: &api::DeletionPlan) -> Vec<String> {
    plan.records
        .iter()
        .map(|record| record.id.clone())
        .collect()
}

async fn delete_reopened(root: &Path) {
    let mut missing = Vec::new();
    for variant in VARIANTS {
        let harness = open(root, &format!("delete-{variant}"), variant).await;
        let body = std::fs::read_to_string(root.join(format!("{variant}.body"))).unwrap();
        let target = DeleteTarget::Body(body.parse().unwrap());
        let plan = plan(&harness, target).await;
        let listed = ids(&plan);
        println!("{variant}: outputs {:?}", outputs(&harness).await);
        for id in [fillet_id(), chamfer_id()] {
            if !listed.contains(&id.to_string()) {
                missing.push(format!("{variant}: {id}"));
            }
        }
        assert!(
            !listed.contains(&independent_id().to_string()),
            "{variant}: an independent branch must stay out of the closure"
        );
        if missing.is_empty() {
            delete_undo_redo(&harness, plan).await;
            save(&harness, &root.join(format!("{variant}-deleted.onecad"))).await;
            unowned_edges_refuse(&harness).await;
        }
        harness.close().await;
    }
    assert!(missing.is_empty(), "dependents left out: {missing:?}");
}

async fn outputs(harness: &Harness) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for record in records(harness).await {
        if [fillet_id(), chamfer_id(), independent_id()].contains(&record.record_id) {
            out.push((record.name.clone(), record.outputs.len()));
        }
    }
    out
}

async fn delete_undo_redo(harness: &Harness, plan: api::DeletionPlan) {
    let before = records(harness).await;
    let depth = harness.projection().await.undo_depth;
    let removed = ids(&plan).len();
    let deleted = api::delete_document_item(&harness.state, harness.host.clone(), plan)
        .await
        .unwrap();
    harness.terminal(&deleted.projection).await;
    let after = records(harness).await;
    assert_eq!(deleted.projection.undo_depth, depth + 1);
    assert_eq!(after.len(), before.len() - removed);
    assert!(has(harness, independent_id()).await);

    let undone = api::undo(&harness.state, harness.host.clone())
        .await
        .unwrap();
    harness.terminal(&undone).await;
    let restored = records(harness).await;
    let ops = |records: &[OperationRecord]| -> Vec<_> {
        let ops = records.iter().map(|r| (r.record_id, r.op.clone()));
        ops.collect()
    };
    assert_eq!(
        ops(&restored),
        ops(&before),
        "one undo restores every record"
    );

    let redone = api::redo(&harness.state, harness.host.clone())
        .await
        .unwrap();
    harness.terminal(&redone).await;
    assert_eq!(ops(&records(harness).await), ops(&after));
}

async fn refuses(harness: &Harness, target: DeleteTarget, element: &ElementId) {
    let context = api::preview_context(&harness.state).await.unwrap();
    let before = harness.projection().await;
    let refused = api::plan_delete_document_item(&harness.state, target, context).await;
    let message = refused.expect_err("an unknown owner refuses").to_string();
    assert!(message.contains(element.as_str()), "{message}");
    assert!(message.contains("Orphaned fillet"), "{message}");
    let after = harness.projection().await;
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.undo_depth, before.undo_depth);
    assert_eq!(after.bodies.len(), before.bodies.len());
}

/// The atomic-transaction lane reaches the same rule through its cleanup closure.
async fn raw_transaction_refuses(harness: &Harness, body: BodyId) {
    let mut guard = harness.state.runtime.lock().await;
    let runtime = guard.as_mut().unwrap();
    let (revision, depth) = (runtime.revision(), runtime.undo_depth());
    let commands = vec![
        EditCommand::RemoveOperation {
            record: RecordId(body.0),
        },
        EditCommand::DeleteBody { body },
    ];
    let refused = runtime.apply_transaction("Unsafe delete", commands);
    let message = refused.expect_err("the closure is unproven").to_string();
    assert!(message.contains("Orphaned fillet"), "{message}");
    assert_eq!(runtime.revision(), revision);
    assert_eq!(runtime.undo_depth(), depth);
}

async fn unowned_edges_refuse(harness: &Harness) {
    let mut guard = harness.state.runtime.lock().await;
    let runtime = guard.as_mut().unwrap();
    let cursor = runtime.projection().total_ops;
    drop(guard);
    apply(harness, EditCommand::SetRollback { cursor }).await;
    let element = ElementId::new("el_325_never_indexed");
    let mut orphan = fillet(probe_id(), "Orphaned fillet", element.clone(), 1.0);
    orphan.suppressed = true;
    add(harness, orphan).await;
    refuses(harness, DeleteTarget::Body(extra_body()), &element).await;
    refuses(harness, DeleteTarget::Sketch(extra_sketch()), &element).await;
    raw_transaction_refuses(harness, extra_body()).await;
}

async fn check_deleted(root: &Path) {
    for variant in VARIANTS {
        let name = format!("{variant}-deleted");
        let harness = open(root, &format!("check-{variant}"), &name).await;
        assert!(!has(&harness, fillet_id()).await);
        assert!(!has(&harness, chamfer_id()).await);
        assert!(has(&harness, independent_id()).await);
        let body = std::fs::read_to_string(root.join(format!("{variant}.body"))).unwrap();
        let projection = harness.projection().await;
        assert!(!projection.bodies.contains_key(&body));
        assert!(projection.bodies.contains_key(&extra_body().to_string()));
        harness.close().await;
    }
}

fn region() -> SketchRegionRef {
    SketchRegionRef {
        sketch: extra_sketch(),
        region: RegionId::new("region_325"),
        region_identity_version: None,
        region_anchor: None,
        extra: Default::default(),
    }
}

/// Every other operation whose body is reachable only through an element id.
fn bare_operations(body: BodyId, element: &ElementId) -> Vec<(&'static str, KnownOperation)> {
    let shell = ShellParams {
        target_body: None,
        ..serde_json::from_value(serde_json::json!({ "thickness": 1.0, "openFaces": [element] }))
            .unwrap()
    };
    let mut sweep: SweepParams =
        serde_json::from_value(serde_json::json!({ "booleanMode": "NewBody" })).unwrap();
    sweep.profile = Some(region());
    sweep.path_edge = Some(element.clone());
    let revolve = RevolveParams {
        profile: Some(region()),
        angle_deg: Scalar::new(90.0),
        axis: Some(AxisRef::Element {
            body,
            edge: element.clone(),
            edge_ref: None,
            extra: Default::default(),
        }),
        boolean_mode: BooleanMode::NewBody,
        target_body: None,
        extra: Default::default(),
    };
    vec![
        ("Shell", KnownOperation::Shell(shell)),
        ("Sweep", KnownOperation::Sweep(sweep)),
        ("Revolve", KnownOperation::Revolve(revolve)),
    ]
}

#[test]
fn other_bare_element_operations_join_the_closure() {
    native_plate_support::required_worker();
    const NAME: &str = "legacy_elements::other_bare_element_operations_join_the_closure";
    if std::env::var_os("ONECAD_NATIVE_PLATE_TEST_PHASE").is_none() {
        let root = tempfile::tempdir().unwrap();
        native_plate_support::run_isolated_phase(root.path(), "table", NAME);
        return;
    }
    let root = PathBuf::from(std::env::var_os("ONECAD_NATIVE_PLATE_TEST_ROOT").unwrap());
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(table(&root));
}

async fn table(root: &Path) {
    let harness = harness(&root.join("table")).await;
    build(&harness).await;
    let (body, keys) = cornered_body(&harness).await;
    let element = promote(&harness, body, vec![keys[0].clone()])
        .await
        .remove(0);
    let mut missing = Vec::new();
    for (name, op) in bare_operations(body, &element) {
        let mut record = OperationRecord::new(probe_id(), 0, name, Operation::Known(op));
        record.suppressed = true;
        add(&harness, record).await;
        let listed = ids(&plan(&harness, DeleteTarget::Body(body)).await);
        if !listed.contains(&probe_id().to_string()) {
            missing.push(name);
        }
        let undone = api::undo(&harness.state, harness.host.clone())
            .await
            .unwrap();
        harness.terminal(&undone).await;
    }
    if missing.is_empty() {
        published_output_proves_the_owner(&harness, body).await;
        a_join_does_not_blur_the_owner(&harness).await;
        an_edited_body_depends_on_its_join(&harness).await;
        sketch_only_deletion_is_allowed(&harness).await;
    }
    harness.close().await;
    assert!(missing.is_empty(), "dependents left out: {missing:?}");
}

/// A consumed edge leaves the index; the body its feature published still names the owner.
async fn published_output_proves_the_owner(harness: &Harness, body: BodyId) {
    let mut record = fillet(probe_id(), "Built", ElementId::new("el_325_consumed"), 1.0);
    record.suppressed = true;
    record.outputs = vec![extra_body()];
    add(harness, record).await;
    let other = ids(&plan(harness, DeleteTarget::Body(body)).await);
    assert!(!other.contains(&probe_id().to_string()));
    let own = ids(&plan(harness, DeleteTarget::Body(extra_body())).await);
    assert!(own.contains(&probe_id().to_string()));
    let undone = api::undo(&harness.state, harness.host.clone())
        .await
        .unwrap();
    harness.terminal(&undone).await;
}

fn boolean(target: BodyId, tool: BodyId) -> OperationRecord {
    let params = serde_json::json!({
        "operation": "Union", "targetBodyId": target.to_string(), "toolBodyId": tool.to_string()
    });
    let op = Operation::Known(KnownOperation::Boolean(
        serde_json::from_value(params).unwrap(),
    ));
    OperationRecord::new(RecordId(Uuid::from_u128(0x325d00)), 0, "Join", op)
}

async fn undo(harness: &Harness, steps: usize) {
    for _ in 0..steps {
        let undone = api::undo(&harness.state, harness.host.clone())
            .await
            .unwrap();
        harness.terminal(&undone).await;
    }
}

/// A fixture body whose union with `extra_body` is one solid.
fn joinable_body() -> BodyId {
    BodyId(Uuid::from_u128(0x307a02))
}

/// A join removes the tool's rows and never moves one to its target, so an edge
/// indexed to the target was the target's before the join too.
async fn a_join_does_not_blur_the_owner(harness: &Harness) {
    let tool = joinable_body();
    let edge = independent_edge(harness).await;
    let edge = promote(harness, extra_body(), vec![edge]).await.remove(0);
    let mut before = fillet(probe_id(), "On the target", edge, 1.0);
    before.suppressed = true;
    add(harness, before).await;
    for suppressed in [true, false] {
        let mut join = boolean(extra_body(), tool);
        join.suppressed = suppressed;
        let join_id = join.record_id.to_string();
        add(harness, join).await;
        let outputs = records(harness).await.pop().unwrap().outputs;
        assert_eq!(outputs.is_empty(), suppressed, "an active join publishes");
        let listed = ids(&plan(harness, DeleteTarget::Body(tool)).await);
        assert!(
            listed.contains(&join_id),
            "suppressed {suppressed}: the join"
        );
        assert!(
            !listed.contains(&probe_id().to_string()),
            "suppressed {suppressed}: the fillet never read the deleted body"
        );
        undo(harness, 1).await;
    }
    undo(harness, 1).await;
}

/// A feature built on a joined body loses that body's join with the tool. Its edge is
/// consumed and unindexed; the body it published names the owner.
async fn an_edited_body_depends_on_its_join(harness: &Harness) {
    let tool = joinable_body();
    add(harness, boolean(extra_body(), tool)).await;
    let join = records(harness).await.pop().unwrap();
    assert_eq!(join.outputs, vec![extra_body()], "the join is active");
    let edge = ElementId::new("el_325_consumed");
    let mut listed = Vec::new();
    for typed in [false, true] {
        let mut built = fillet(probe_id(), "Built", edge.clone(), 1.0);
        if let (true, Operation::Known(KnownOperation::Fillet(params))) = (typed, &mut built.op) {
            let reference = serde_json::json!({
                "primary": {"bodyId": extra_body(), "elementId": edge, "kind": "edge"}
            });
            params.edges = vec![serde_json::from_value(reference).unwrap()];
            built.inputs = built.op.derive_inputs();
        }
        built.suppressed = true;
        built.outputs = vec![extra_body()];
        add(harness, built).await;
        let plan = plan(harness, DeleteTarget::Body(tool)).await;
        listed.push(ids(&plan).contains(&probe_id().to_string()));
        undo(harness, 1).await;
    }
    undo(harness, 1).await;
    assert_eq!(listed, [true, true], "[bare, typed]");
}

/// No element belongs to a sketch, so an unowned one cannot block deleting it.
async fn sketch_only_deletion_is_allowed(harness: &Harness) {
    let mut orphan = fillet(independent_id(), "Lost", ElementId::new("el_325_lost"), 1.0);
    orphan.suppressed = true;
    let mut sketch = fixture::profile(SketchPlane::yz());
    sketch.id = SketchId(Uuid::from_u128(0x325e00));
    let id = sketch.id;
    // A lone sketch changes no geometry, so no regeneration follows it.
    let command = EditCommand::AddSketch { sketch };
    api::apply_edit_command(&harness.state, harness.host.clone(), command)
        .await
        .unwrap();
    add(harness, orphan).await;
    let plan = plan(harness, DeleteTarget::Sketch(id)).await;
    assert_eq!((plan.sketches.len(), plan.bodies.len()), (1, 0));
}
