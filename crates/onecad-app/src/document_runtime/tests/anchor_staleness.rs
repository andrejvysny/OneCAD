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

// ── ONECAD-542: per-body staleness decided at the publish settle ─────────────

fn body_id(seed: u128) -> BodyId {
    BodyId(Uuid::from_u128(seed))
}

/// Step 1 modifies `BODY` in place. The fake reports the same shape of evidence
/// for every step, so nothing but the lifecycle history can tell the heads apart.
fn modifying_backend() -> Arc<FakeBackend> {
    Arc::new(FakeBackend {
        modifies: HashMap::from([(1, body_id(BODY))]),
        ..FakeBackend::default()
    })
}

async fn promote_on(rt: &mut DocumentRuntime, body: u128, key: &str) -> ElementId {
    let head = rt.head_snapshot_id().unwrap();
    let promoted = rt
        .promote_selection(
            head,
            body_id(body),
            vec![(TopoKey::new(key), Some(anchor(1.0)))],
        )
        .await
        .unwrap();
    ElementId::new(promoted[0].element_id.clone())
}

fn saved_stale(rt: &mut DocumentRuntime, id: &ElementId) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("flag.onecad");
    rt.save(&path, save_meta()).unwrap();
    let saved = ContainerReader::open(&path).unwrap();
    saved
        .outcome
        .document
        .elements
        .get(id)
        .unwrap()
        .anchor_stale
}

#[tokio::test]
async fn an_append_that_modifies_the_body_marks_it_at_the_publish() {
    let (mut rt, id) = anchored(modifying_backend()).await;
    let staged_id = ElementId::new("el_staged");
    let entry = rt.regen.elements.get(&id).unwrap().clone();
    rt.staged.insert(staged_id.clone(), entry);
    rt.apply(add_extrude(0x11, 5.0)).unwrap();
    assert!(!stale(&rt, &id), "not published yet");
    published(&mut rt, RegenRequest::ToEnd { from: 1 }).await;
    assert!(stale(&rt, &id), "the appended step modified its body");
    assert!(rt.staged[&staged_id].anchor_stale, "staged entries too");

    let head = rt.head_snapshot_id().unwrap();
    for redo in [false, true] {
        let pick = promote_on(&mut rt, BODY, "f:2").await;
        assert!(!stale(&rt, &pick), "fresh evidence, redo={redo}");
        let report = if redo {
            rt.redo().unwrap().expect("redo")
        } else {
            rt.undo().expect("undo")
        };
        published(&mut rt, report.regen.expect("regen")).await;
        assert!(stale(&rt, &pick), "redo={redo}");
    }
    assert_ne!(rt.head_snapshot_id(), Some(head));
}

#[tokio::test]
async fn a_pick_made_while_the_append_is_in_flight_is_marked_when_it_lands() {
    let (mut rt, _) = anchored(modifying_backend()).await;
    rt.apply(add_extrude(0x11, 5.0)).unwrap();
    let prepared = rt.begin_regen(RegenRequest::ToEnd { from: 1 }).unwrap();
    let pick = promote_on(&mut rt, BODY, "f:2").await;
    let report = rt.finish_regen(prepared.drive(CancelToken::new()).await);
    assert!(report.published());
    assert!(stale(&rt, &pick));
}

#[tokio::test]
async fn a_rollback_below_the_modification_marks_it_at_the_publish() {
    let backend = modifying_backend();
    let mut rt = runtime_with(backend);
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    rt.apply(add_extrude(0x11, 5.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let id = promote_on(&mut rt, BODY, "f:1").await;
    published(&mut rt, RegenRequest::RevertToEnd { from: 0 }).await;
    assert!(!stale(&rt, &id), "a clean replay proves the body unchanged");
    rt.apply(EditCommand::SetRollback { cursor: 1 }).unwrap();
    published(&mut rt, RegenRequest::RevertToEnd { from: 0 }).await;
    assert!(stale(&rt, &id));
}

#[tokio::test]
async fn an_edit_or_delete_of_an_independent_body_marks_only_that_body() {
    let mut rt = runtime_with(Arc::new(FakeBackend::new()));
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    rt.apply(add_extrude(0x11, 5.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let kept = promote_on(&mut rt, BODY, "f:1").await;
    let edited = promote_on(&mut rt, 0x11, "f:1").await;
    rt.apply(EditCommand::UpdateOperationParams {
        record: RecordId(Uuid::from_u128(0x11)),
        op: extrude_record(0x11, 6.0).op,
    })
    .unwrap();
    assert!(stale(&rt, &edited), "its own record changed");
    assert!(!stale(&rt, &kept), "nothing it is built from changed");
    let pick = promote_on(&mut rt, BODY, "f:2").await;
    assert!(!stale(&rt, &pick), "the unpublished edit does not move it");
    published(&mut rt, RegenRequest::ToEnd { from: 1 }).await;
    assert!(!stale(&rt, &kept) && !stale(&rt, &pick));
    rt.apply(EditCommand::RemoveOperation {
        record: RecordId(Uuid::from_u128(0x11)),
    })
    .unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert!(!stale(&rt, &kept));
}

/// The live index waits for the publish; the FILE must not, because the evidence
/// that would settle it dies with the session.
#[tokio::test]
async fn a_save_over_an_unpublished_append_persists_the_anchor_as_stale() {
    let (mut rt, id) = anchored(modifying_backend()).await;
    assert!(!saved_stale(&mut rt, &id), "the head reflects the timeline");
    rt.apply(add_extrude(0x11, 5.0)).unwrap();
    assert!(!stale(&rt, &id));
    assert!(saved_stale(&mut rt, &id));
}

#[tokio::test]
async fn a_reopened_anchor_is_fresh_only_when_the_first_publish_reproduces_the_save() {
    let (mut rt, id) = anchored(Arc::new(FakeBackend::new())).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reopen.onecad");
    rt.save(&path, save_meta()).unwrap();
    let open = |backend: Arc<FakeBackend>| {
        DocumentRuntime::open(&path, backend.clone(), backend.clone(), backend).unwrap()
    };
    let mut clean = open(Arc::new(FakeBackend::new()));
    published(&mut clean, RegenRequest::RevertToEnd { from: 0 }).await;
    assert!(!stale(&clean, &id), "same records, complete replay");

    let mut edited = open(modifying_backend());
    edited.apply(add_extrude(0x11, 5.0)).unwrap();
    published(&mut edited, RegenRequest::ToEnd { from: 0 }).await;
    assert!(stale(&edited, &id), "no prior head to compare against");
}

/// An isolation pass publishes what is independent of the halted step; a replay
/// that halts and isolates identically proves both survivors unchanged.
#[tokio::test]
async fn an_isolation_pass_compares_only_what_it_executed() {
    let mut rt = runtime_with(Arc::new(FakeBackend::with_failing_steps(&[1])));
    for seed in [BODY, 0x11, 0x12] {
        rt.apply(add_extrude(seed, 5.0)).unwrap();
    }
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert_eq!(rt.head_body_ids().len(), 2);
    let below = promote_on(&mut rt, BODY, "f:1").await;
    let above = promote_on(&mut rt, 0x12, "f:1").await;
    published(&mut rt, RegenRequest::RevertToEnd { from: 0 }).await;
    assert!(!stale(&rt, &below) && !stale(&rt, &above));
    rt.apply(EditCommand::UpdateOperationParams {
        record: RecordId(Uuid::from_u128(0x12)),
        op: extrude_record(0x12, 6.0).op,
    })
    .unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 2 }).await;
    assert!(!stale(&rt, &below));
    assert!(stale(&rt, &above));
}

/// A checkpoint base restores bodies without their lifecycle history. The history
/// this session observed under the same prefix fills it in; without it the body
/// cannot be proven unchanged and must be stale.
#[tokio::test]
async fn a_checkpoint_base_is_proven_only_by_history_seen_under_the_same_prefix() {
    for known in [true, false] {
        let (mut rt, id) = anchored(Arc::new(FakeBackend::new())).await;
        let mut restored = onecad_core::document::body::BodyRegistry::new();
        for meta in rt.regen.bodies.bodies() {
            restored.register(meta.clone());
        }
        assert!(restored.log().is_empty());
        rt.regen.bodies = restored;
        if !known {
            rt.anchor_lineage.forget_history();
        }
        // Such a plan reports no state for a step below its base.
        let snap = onecad_core::regen::ModelSnapshot {
            step_states: vec![],
            ..(*rt.latest_snapshot.clone().unwrap()).clone()
        };
        let scope = anchor_staleness::ReplayScope {
            floor: 1,
            to_end: true,
        };
        rt.settle_anchor_lineage(&snap, scope);
        assert_eq!(stale(&rt, &id), !known, "history known: {known}");
    }
}

// ── ONECAD-543: the review findings M1, M2 and m1 ────────────────────────────

fn face_ref(id: Option<&ElementId>, at: Option<f64>) -> ElementRef {
    ElementRef {
        import_source_identity: None,
        primary: id.map(|id| PrimaryRef {
            body: body_id(BODY),
            element: id.clone(),
            kind: ElementKind::Face,
            extra: Default::default(),
        }),
        intent: None,
        anchor: at.map(anchor),
        extra: Default::default(),
    }
}

/// M1: a dry run resolves the CALLER's stored anchor, not the index entry's. Only
/// an entry proving that exact anchor fresh may let it decide a tie.
#[tokio::test]
async fn a_dry_run_is_context_free_only_for_an_anchor_proven_fresh() {
    let backend = Arc::new(FakeBackend::new());
    *backend.post_edit_supported.lock().unwrap() = true;
    *backend.resolve_outcome.lock().unwrap() = Some(ambiguous());
    let (mut rt, fresh) = anchored(backend.clone()).await;
    let head = rt.head_snapshot_id().unwrap();
    let entry = rt.regen.elements.get(&fresh).unwrap().clone();
    let staged = ElementId::new("el_staged_only");
    rt.staged.insert(staged.clone(), entry.clone());
    let mut variant = |id: &str, change: fn(&mut ElementEntry)| {
        let id = ElementId::new(id);
        let mut entry = entry.clone();
        change(&mut entry);
        rt.regen.elements.insert(id.clone(), entry);
        id
    };
    let stale = variant("el_stale", |entry| entry.anchor_stale = true);
    let unanchored = variant("el_unanchored", |entry| {
        entry.anchor = None;
        entry.descriptor = Some(serde_json::json!({ "fake": true }));
    });
    let elsewhere = variant("el_elsewhere", |entry| entry.body = body_id(0x99));
    let unknown = ElementId::new("el_unknown");
    let cases = [
        ("proven fresh", face_ref(Some(&fresh), Some(1.0)), false),
        ("no primary", face_ref(None, Some(1.0)), true),
        ("no entry", face_ref(Some(&unknown), Some(1.0)), true),
        ("staged only", face_ref(Some(&staged), Some(1.0)), true),
        ("no anchor on the ref", face_ref(Some(&fresh), None), true),
        (
            "no anchor on the entry",
            face_ref(Some(&unanchored), Some(1.0)),
            true,
        ),
        (
            "no anchor on either",
            face_ref(Some(&unanchored), None),
            true,
        ),
        ("another anchor", face_ref(Some(&fresh), Some(2.0)), true),
        ("another body", face_ref(Some(&elsewhere), Some(1.0)), true),
        ("stale entry", face_ref(Some(&stale), Some(1.0)), true),
    ];
    let expected: Vec<_> = cases.iter().map(|(name, _, lane)| (*name, *lane)).collect();
    let mut lanes = Vec::new();
    for (name, element, _) in cases {
        backend.resolve_log.lock().unwrap().clear();
        rt.resolve_refs(ResolveRequest {
            snapshot_id: head,
            refs: vec![ResolveRef {
                ref_id: "op.input0".into(),
                element,
            }],
        })
        .await
        .unwrap();
        let log = backend.resolve_log.lock().unwrap().clone();
        assert_eq!(log.len(), 1, "{name}: one request");
        lanes.push((name, log[0].0));
    }
    assert_eq!(lanes, expected, "(case, resolved under editContext)");
}

/// The §9 `legacyReferenceFace` seed edge: the halted plan bound this very ref on
/// this head, so an edge the index does not know may use its anchor. A known edge
/// is judged by its entry, and an unpublished edit voids the plan's answer.
#[tokio::test]
async fn a_legacy_seed_edge_is_context_free_only_while_the_halted_plan_vouches_for_it() {
    for (case, entry_stale, edited, context) in [
        ("unknown edge", None, false, false),
        ("unknown edge, unpublished edit", None, true, true),
        ("known fresh edge", Some(false), false, false),
        ("known stale edge", Some(true), false, true),
    ] {
        let backend = Arc::new(FakeBackend::new());
        *backend.post_edit_supported.lock().unwrap() = true;
        *backend.resolve_outcome.lock().unwrap() = Some(ambiguous());
        let (mut rt, known) = anchored(backend.clone()).await;
        let head = rt.head_snapshot_id().unwrap();
        let unknown = ElementId::new("el_legacy_edge");
        let edge = entry_stale.map_or(&unknown, |_| &known);
        if entry_stale == Some(true) {
            rt.regen.elements.mark_anchors_stale_where(|_| true);
        }
        if edited {
            set_depth(&mut rt, 30.0);
        }
        backend.resolve_log.lock().unwrap().clear();
        let seed = ResolveRef {
            ref_id: "op.input0".into(),
            element: face_ref(Some(edge), Some(1.0)),
        };
        rt.dry_run_seed_edge(head, body_id(BODY), seed)
            .await
            .unwrap();
        let log = backend.resolve_log.lock().unwrap().clone();
        assert_eq!(
            log,
            vec![(context, vec!["op.input0".to_string()])],
            "{case}"
        );
    }
}

/// m1: only the capability refusal is terminal and quiet. The same error code
/// from a worker that DID take the request is a failure and re-arms the pass.
#[tokio::test]
async fn a_generic_unsupported_failure_is_not_a_capability_refusal() {
    let backend = Arc::new(FakeBackend::new());
    *backend.post_edit_supported.lock().unwrap() = true;
    *backend.post_edit_op_unsupported.lock().unwrap() = true;
    let (mut rt, _) = anchored(backend.clone()).await;
    set_depth(&mut rt, 30.0);
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert_eq!(rt.rebind_persisted_elements().await, (0, 1));
    assert_eq!(rt.rebind_transport_failures, 1, "the failure is an error");
    assert!(rt.has_unbound_persisted_elements(), "and is retried");
}

fn paint(rt: &mut DocumentRuntime, id: &ElementId, color: Option<[u8; 4]>) {
    rt.apply(EditCommand::SetFaceColor {
        body: body_id(BODY),
        element_id: id.clone(),
        color,
    })
    .unwrap();
}

fn notices(rt: &DocumentRuntime) -> String {
    crate::api::snapshot_of(rt).notices.join("\n")
}

/// M2: a worker without the capability refuses every stale anchor. The ids must
/// reach the user, and leave again once a rebind answers them.
#[tokio::test]
async fn ids_refused_for_want_of_the_capability_reach_the_document_notices() {
    let backend = Arc::new(FakeBackend::new());
    let (mut rt, id) = anchored(backend.clone()).await;
    set_depth(&mut rt, 30.0);
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert_eq!(notices(&rt), "", "nothing was refused yet");
    assert_eq!(rt.rebind_persisted_elements().await, (0, 1));
    assert!(notices(&rt).contains(id.as_str()), "{:?}", notices(&rt));

    *backend.post_edit_supported.lock().unwrap() = true;
    *backend.resolve_outcome.lock().unwrap() = Some(ResolveOutcome::Unchanged {
        element_id: Some(id.clone()),
    });
    assert_eq!(rt.rebind_persisted_elements().await, (1, 0));
    assert_eq!(notices(&rt), "", "the id is bound again");
}

/// M2: a colour the context veto leaves unpainted is a visible loss; a vetoed id
/// nothing displays (an edge its own fillet consumed) is not.
#[tokio::test]
async fn a_vetoed_face_colour_reaches_the_document_notices() {
    let backend = Arc::new(FakeBackend::new());
    *backend.post_edit_supported.lock().unwrap() = true;
    *backend.post_edit_outcome.lock().unwrap() = Some(ambiguous());
    let (mut rt, painted) = anchored(backend.clone()).await;
    let plain = promote_on(&mut rt, BODY, "f:2").await;
    paint(&mut rt, &painted, Some([255, 0, 0, 255]));
    set_depth(&mut rt, 30.0);
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert_eq!(rt.rebind_persisted_elements().await, (0, 2));
    assert!(
        notices(&rt).contains(painted.as_str()),
        "{:?}",
        notices(&rt)
    );
    assert!(!notices(&rt).contains(plain.as_str()), "{:?}", notices(&rt));
    paint(&mut rt, &painted, None);
    assert_eq!(notices(&rt), "", "no colour is missing any more");
}

#[derive(Default)]
struct StateEvents(Mutex<Vec<crate::dto::DocumentState>>);

impl crate::host::EventSink for StateEvents {
    fn emit(&self, event: crate::host::AppEvent) -> Result<(), String> {
        if let crate::host::AppEvent::DocumentState(state) = event {
            self.0.lock().unwrap().push(state);
        }
        Ok(())
    }
}

struct NoDialogs;

#[async_trait]
impl crate::host::DialogPort for NoDialogs {
    async fn pick(&self, _request: crate::host::FileDialog) -> Vec<String> {
        Vec::new()
    }
}

/// The rebind ends after the publish events, so the driver's post-publish hook
/// has to push the notice; silence stays silent.
#[tokio::test]
async fn a_refusal_is_pushed_to_the_host_after_the_publish() {
    for supported in [false, true] {
        let backend = Arc::new(FakeBackend::new());
        *backend.post_edit_supported.lock().unwrap() = supported;
        let (mut rt, id) = anchored(backend.clone()).await;
        *backend.resolve_outcome.lock().unwrap() = Some(ResolveOutcome::Unchanged {
            element_id: Some(id.clone()),
        });
        set_depth(&mut rt, 30.0);
        let events = Arc::new(StateEvents::default());
        let host = crate::host::HostContext {
            paths: Default::default(),
            events: events.clone(),
            dialogs: Arc::new(NoDialogs),
        };
        let runtime = Arc::new(tokio::sync::Mutex::new(Some(rt)));
        let hooked = runtime.clone();
        let driver = crate::regen_driver_with_started(
            runtime.clone(),
            Arc::new(|_, _| {}),
            Arc::new(|_| {}),
            Arc::new(move |_| {
                let (runtime, host) = (hooked.clone(), host.clone());
                Box::pin(async move {
                    crate::api::document_state::emit_refused_anchors(&runtime, &host).await;
                })
            }),
            Arc::new(tokio::sync::watch::channel(0u64).0),
        );
        let outcome = driver(onecad_core::regen::RegenDirective {
            job_id: onecad_core::ids::JobId(Uuid::from_u128(1)),
            request: RegenRequest::ToEnd { from: 0 },
            runtime_session: None,
            cancel: CancelToken::new(),
        })
        .await;
        assert!(matches!(outcome, Outcome::Published(_)));
        let states = events.0.lock().unwrap();
        assert_eq!(states.len(), usize::from(!supported));
        assert!(states
            .iter()
            .all(|state| state.notices.iter().any(|n| n.contains(id.as_str()))));
    }
}

/// The notice must also leave the host when a later rebind answers the ids: the
/// UI carries old notices forward until a pushed state replaces them.
#[tokio::test]
async fn a_cleared_refusal_is_pushed_once() {
    let backend = Arc::new(FakeBackend::new());
    let (mut rt, id) = anchored(backend.clone()).await;
    set_depth(&mut rt, 30.0);
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert_eq!(rt.rebind_persisted_elements().await, (0, 1));
    let events = Arc::new(StateEvents::default());
    let host = crate::host::HostContext {
        paths: Default::default(),
        events: events.clone(),
        dialogs: Arc::new(NoDialogs),
    };
    let runtime = tokio::sync::Mutex::new(Some(rt));
    let emit = || crate::api::document_state::emit_refused_anchors(&runtime, &host);
    emit().await;
    *backend.post_edit_supported.lock().unwrap() = true;
    *backend.resolve_outcome.lock().unwrap() = Some(ResolveOutcome::Unchanged {
        element_id: Some(id),
    });
    {
        let mut guard = runtime.lock().await;
        let rt = guard.as_mut().unwrap();
        assert_eq!(rt.rebind_persisted_elements().await, (1, 0));
    }
    emit().await;
    emit().await;
    let states = events.0.lock().unwrap();
    let counts: Vec<usize> = states.iter().map(|state| state.notices.len()).collect();
    assert_eq!(counts, [1, 0], "shown, cleared once, then silent");
}

#[path = "anchor_fail_closed.rs"]
mod fail_closed;
#[path = "refused_inputs.rs"]
mod refused_inputs;
