//! ONECAD-537: persisted `anchor_stale` lineage and the §7.5 edit-context split.
//! The real-worker twin/unique outcomes live in `tests/reference_lifecycle.rs`.

use super::*;
use onecad_core::io::container::{ContainerReader, SaveMeta};
use onecad_core::regen::ResolveOutcome;

const BODY: u128 = 0x10;

fn anchor(x: f64) -> AnchorIntent {
    AnchorIntent {
        world_point: Vec3::new_unchecked(x, 0.0, 0.0),
        surface_uv: None,
        local_frame: None,
        adjacency_hint: None,
        extra: Default::default(),
    }
}

async fn published(rt: &mut DocumentRuntime, request: RegenRequest) -> SnapshotId {
    let report = rt.run_regen(request, CancelToken::new()).await;
    assert!(report.published(), "{:?}", report.outcome);
    SnapshotId(report.snapshot_id)
}

/// One extrude body, published, with `f:1` promoted under an anchor.
async fn anchored(backend: Arc<FakeBackend>) -> (DocumentRuntime, ElementId) {
    let mut rt = runtime_with(backend);
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    let head = published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let id = promote(&mut rt, head, "f:1", 1.0).await;
    (rt, id)
}

async fn promote(rt: &mut DocumentRuntime, head: SnapshotId, key: &str, x: f64) -> ElementId {
    let promoted = rt
        .promote_selection(
            head,
            BodyId(Uuid::from_u128(BODY)),
            vec![(TopoKey::new(key), Some(anchor(x)))],
        )
        .await
        .unwrap();
    ElementId::new(promoted[0].element_id.clone())
}

fn stale(rt: &DocumentRuntime, id: &ElementId) -> bool {
    rt.regen.elements.get(id).unwrap().anchor_stale
}

fn set_depth(rt: &mut DocumentRuntime, depth: f64) {
    rt.apply(EditCommand::UpdateOperationParams {
        record: RecordId(Uuid::from_u128(BODY)),
        op: extrude_record(BODY, depth).op,
    })
    .unwrap();
}

fn save_meta() -> SaveMeta {
    SaveMeta {
        app_version: "0.1.0-test".into(),
        occt_fingerprint: None,
        created: "2026-12-16T00:00:00Z".into(),
        modified: "2026-12-16T00:00:00Z".into(),
    }
}

fn ambiguous() -> ResolveOutcome {
    ResolveOutcome::NeedsRepair(
        serde_json::from_value(serde_json::json!({
            "stepIndex": 0, "refId": "r", "ladderFailed": "descriptor", "reason": "ambiguous"
        }))
        .unwrap(),
    )
}

#[tokio::test]
async fn an_upstream_edit_marks_anchors_but_append_and_rollback_do_not() {
    let (mut rt, id) = anchored(Arc::new(FakeBackend::new())).await;
    assert!(!stale(&rt, &id), "fresh evidence");
    rt.apply(add_extrude(0x11, 5.0)).unwrap();
    assert!(!stale(&rt, &id), "a pure append moves nothing that existed");
    rt.apply(EditCommand::SetRollback { cursor: 1 }).unwrap();
    rt.apply(EditCommand::SetRollback { cursor: 2 }).unwrap();
    assert!(!stale(&rt, &id), "cursor motion rewrites no record");
    set_depth(&mut rt, 30.0);
    assert!(
        stale(&rt, &id),
        "an edit of an existing record invalidates the anchor"
    );
    let generation = rt.persisted_generation();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert!(stale(&rt, &id), "publishing does not clear the mark");
    assert!(rt.persisted_generation() > generation);
}

#[tokio::test]
async fn evidence_captured_before_an_unpublished_edit_is_stale() {
    let (mut rt, _) = anchored(Arc::new(FakeBackend::new())).await;
    let head = rt.head_snapshot_id().unwrap();
    set_depth(&mut rt, 30.0);
    let early = promote(&mut rt, head, "f:2", 2.0).await;
    assert!(stale(&rt, &early), "picked on the pre-edit head");
    let head = published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let late = promote(&mut rt, head, "f:3", 3.0).await;
    assert!(!stale(&rt, &late), "picked on the edited head");
}

/// The restamp-then-undo hole: an anchor captured AFTER an edit is stale once
/// the undo moves the geometry back, even though the undo carries no claim.
#[tokio::test]
async fn undoing_a_content_edit_marks_anchors_captured_after_it() {
    let (mut rt, _) = anchored(Arc::new(FakeBackend::new())).await;
    set_depth(&mut rt, 30.0);
    let head = published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let after = promote(&mut rt, head, "f:2", 2.0).await;
    assert!(!stale(&rt, &after));
    let revert = rt.undo().expect("undo").regen.expect("regen");
    assert!(
        stale(&rt, &after),
        "the undo rewrote the record it was captured on"
    );
    published(&mut rt, revert).await;
    let head = rt.head_snapshot_id().unwrap();
    let redo_pick = promote(&mut rt, head, "f:3", 3.0).await;
    rt.redo().unwrap();
    assert!(stale(&rt, &redo_pick), "a redo of the edit marks it too");
}

#[tokio::test]
async fn an_edit_publish_rearms_the_rebind() {
    let backend = Arc::new(FakeBackend::new());
    let (mut rt, id) = anchored(backend.clone()).await;
    *backend.resolve_outcome.lock().unwrap() = Some(ResolveOutcome::Unchanged {
        element_id: Some(id.clone()),
    });
    assert_eq!(rt.rebind_persisted_elements().await, (1, 0));
    assert!(!rt.has_unbound_persisted_elements(), "answered ⇒ terminal");
    set_depth(&mut rt, 30.0);
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert!(
        rt.has_unbound_persisted_elements(),
        "an edit publish replaced the partition, so the rebind is owed again"
    );
}

#[tokio::test]
async fn stale_and_fresh_anchors_resolve_in_separate_requests() {
    let backend = Arc::new(FakeBackend::new());
    *backend.post_edit_supported.lock().unwrap() = true;
    let (mut rt, old) = anchored(backend.clone()).await;
    set_depth(&mut rt, 30.0);
    let head = published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let new = promote(&mut rt, head, "f:2", 2.0).await;
    *backend.resolve_outcome.lock().unwrap() = Some(ResolveOutcome::AutoBind {
        element_id: ElementId::new(""),
        score: 1.0,
        margin: 0.5,
        topo_key: Some(TopoKey::new("f:1")),
    });
    *backend.post_edit_outcome.lock().unwrap() = Some(ambiguous());
    backend.resolve_log.lock().unwrap().clear();
    assert_eq!(rt.rebind_persisted_elements().await, (1, 1));
    assert_eq!(
        *backend.resolve_log.lock().unwrap(),
        vec![
            (false, vec![new.as_str().to_string()]),
            (true, vec![old.as_str().to_string()])
        ],
        "the stale anchor rides its own editContext request"
    );
    assert!(
        !rt.has_unbound_persisted_elements(),
        "an all-refusal answer is terminal"
    );
    assert_eq!(
        rt.rebind_transport_failures, 0,
        "a ladder answer is not a transport failure"
    );
}

#[tokio::test]
async fn without_the_capability_a_stale_anchor_is_never_resolved() {
    let backend = Arc::new(FakeBackend::new());
    let (mut rt, old) = anchored(backend.clone()).await;
    set_depth(&mut rt, 30.0);
    let head = published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let new = promote(&mut rt, head, "f:2", 2.0).await;
    *backend.resolve_outcome.lock().unwrap() = Some(ResolveOutcome::Unchanged {
        element_id: Some(new.clone()),
    });
    backend.resolve_log.lock().unwrap().clear();
    assert_eq!(rt.rebind_persisted_elements().await, (1, 1));
    let log = backend.resolve_log.lock().unwrap().clone();
    assert_eq!(log, vec![(false, vec![new.as_str().to_string()])]);
    assert!(
        log.iter()
            .all(|(_, ids)| !ids.contains(&old.as_str().to_string())),
        "no context-free fallback for the stale anchor"
    );
    assert!(
        !rt.has_unbound_persisted_elements(),
        "a refusal is terminal for the head"
    );
    assert_eq!(
        rt.rebind_transport_failures, 0,
        "a refusal is not a transport failure"
    );
}

#[tokio::test]
async fn transport_failures_stay_bounded_across_edit_publishes() {
    let backend = Arc::new(FakeBackend::new());
    *backend.post_edit_supported.lock().unwrap() = true;
    let (mut rt, _) = anchored(backend.clone()).await;
    *backend.resolve_fails.lock().unwrap() = true;
    for depth in [30.0, 31.0, 32.0, 33.0, 34.0] {
        set_depth(&mut rt, depth);
        published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
        if rt.has_unbound_persisted_elements() {
            assert_eq!(rt.rebind_persisted_elements().await, (0, 1));
        }
    }
    assert_eq!(rt.rebind_transport_failures, MAX_REBIND_TRANSPORT_FAILURES);
    assert!(
        !rt.has_unbound_persisted_elements(),
        "an exhausted budget stays terminal even after an edit publish"
    );
}

#[tokio::test]
async fn a_stale_anchor_survives_save_and_reopen_and_keeps_its_context() {
    let backend = Arc::new(FakeBackend::new());
    *backend.post_edit_supported.lock().unwrap() = true;
    let (mut rt, id) = anchored(backend.clone()).await;
    set_depth(&mut rt, 30.0);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stale.onecad");
    rt.save(&path, save_meta()).unwrap();
    let saved = ContainerReader::open(&path).unwrap();
    assert!(
        saved
            .outcome
            .document
            .elements
            .get(&id)
            .unwrap()
            .anchor_stale
    );
    let mut reopened =
        DocumentRuntime::open(&path, backend.clone(), backend.clone(), backend.clone()).unwrap();
    assert!(
        stale(&reopened, &id),
        "the flag is persisted, not session state"
    );
    published(&mut reopened, RegenRequest::RevertToEnd { from: 0 }).await;
    *backend.post_edit_outcome.lock().unwrap() = Some(ambiguous());
    backend.resolve_log.lock().unwrap().clear();
    assert_eq!(reopened.rebind_persisted_elements().await, (0, 1));
    assert_eq!(
        *backend.resolve_log.lock().unwrap(),
        vec![(true, vec![id.as_str().to_string()])],
        "a claim-free reopen still resolves the stale anchor under the context"
    );
}

#[tokio::test]
async fn projection_and_component_lanes_follow_their_context_policy() {
    let backend = Arc::new(FakeBackend::new());
    *backend.post_edit_supported.lock().unwrap() = true;
    *backend.post_edit_outcome.lock().unwrap() = Some(ambiguous());
    let (mut rt, id) = anchored(backend.clone()).await;
    set_depth(&mut rt, 30.0);
    let head = published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let entry = rt.regen.elements.get(&id).unwrap().clone();
    let engine: Arc<dyn GeometryEngine> = backend.clone();
    backend.resolve_log.lock().unwrap().clear();
    let projection = DocumentRuntime::rebind_entries_with(&engine, head, &[(id.clone(), entry)])
        .await
        .unwrap();
    assert_eq!(
        projection,
        (0, 1),
        "the projection lane vetoes the stale anchor"
    );
    assert!(backend.resolve_log.lock().unwrap()[0].0);
    rt.rebind_context = anchor_staleness::RebindContext::ContextFree;
    backend.resolve_log.lock().unwrap().clear();
    rt.rebind_persisted_elements().await;
    assert_eq!(
        *backend.resolve_log.lock().unwrap(),
        vec![(false, vec![id.as_str().to_string()])],
        "a component working runtime keeps its context-free lane (open risk)"
    );
}

#[tokio::test]
async fn a_repair_dry_run_carries_the_context_for_a_stale_entry() {
    let backend = Arc::new(FakeBackend::new());
    let (mut rt, id) = anchored(backend.clone()).await;
    set_depth(&mut rt, 30.0);
    let head = published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let element = ElementRef {
        import_source_identity: None,
        primary: Some(PrimaryRef {
            body: BodyId(Uuid::from_u128(BODY)),
            element: id.clone(),
            kind: ElementKind::Face,
            extra: Default::default(),
        }),
        intent: None,
        anchor: Some(anchor(1.0)),
        extra: Default::default(),
    };
    let request = || ResolveRequest {
        snapshot_id: head,
        refs: vec![ResolveRef {
            ref_id: "op.input0".into(),
            element: element.clone(),
        }],
    };
    let refused = rt.resolve_refs(request()).await;
    assert!(
        refused.is_err_and(|error| onecad_core::regen::is_resolve_edit_context_refusal(&error)),
        "without the capability the dry run fails closed, never context-free"
    );
    *backend.post_edit_supported.lock().unwrap() = true;
    *backend.resolve_outcome.lock().unwrap() = Some(ambiguous());
    backend.resolve_log.lock().unwrap().clear();
    assert_eq!(rt.resolve_refs(request()).await.unwrap().len(), 1);
    assert_eq!(
        *backend.resolve_log.lock().unwrap(),
        vec![(true, vec!["op.input0".to_string()])]
    );
}

/// Every class of edit that can move existing geometry marks the anchor before
/// any publish: the rebind re-arms after every publish, so a class that only
/// reached the record at publish would resolve context-free. A sketch edit moves
/// geometry when `finish_sketch` refreshes the sketch's record from the live
/// sketch (`sketch_record_op`) — the record the planner compiles.
#[tokio::test]
async fn every_upstream_edit_class_marks_before_publish() {
    for class in ["sketch", "variable", "suppress", "delete", "insert"] {
        let mut rt = runtime_with(Arc::new(FakeBackend::new()));
        let (sketch, _) = sketch_with_point();
        let sid = sketch.id;
        rt.apply(EditCommand::AddSketch { sketch }).unwrap();
        rt.finish_sketch(sid).await.expect("finishSketch");
        rt.apply(upsert(&rt, "depth", 7.0)).unwrap();
        rt.apply(bound_extrude(BODY, 14.0, "depth * 2")).unwrap();
        rt.apply(add_extrude(0x11, 5.0)).unwrap();
        let head = published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
        let id = promote(&mut rt, head, "f:1", 1.0).await;
        assert!(!stale(&rt, &id), "{class}: fresh evidence");
        if class == "sketch" {
            rt.apply(EditCommand::SketchEdit {
                sketch: sid,
                ops: vec![SketchEditOp::AddEntity {
                    entity: SketchEntity::point(
                        EntityId(Uuid::from_u128(0x537)),
                        Vec2::new_unchecked(2.0, 3.0),
                        false,
                        false,
                    ),
                }],
            })
            .unwrap();
            rt.finish_sketch(sid).await.expect("finishSketch");
            assert!(stale(&rt, &id), "sketch: the refreshed record marks");
            continue;
        }
        let edit = match class {
            "variable" => upsert(&rt, "depth", 8.0),
            "suppress" => EditCommand::SetOperationSuppression {
                record: RecordId(Uuid::from_u128(0x11)),
                suppressed: true,
                cascade: false,
            },
            "delete" => EditCommand::RemoveOperation {
                record: RecordId(Uuid::from_u128(BODY)),
            },
            _ => {
                rt.apply(EditCommand::SetRollback { cursor: 1 }).unwrap();
                assert!(!stale(&rt, &id), "insert: rollback alone marks nothing");
                add_extrude(0x12, 3.0)
            }
        };
        rt.apply(edit).unwrap();
        assert!(
            stale(&rt, &id),
            "{class}: an upstream edit marks at apply time"
        );
    }
}
