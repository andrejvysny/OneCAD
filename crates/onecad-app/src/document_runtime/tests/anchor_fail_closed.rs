//! Independent review of ONECAD-542: every condition that keeps an anchor fresh
//! must fail closed on its own.

use super::*;

fn move_record(rec: u128, dy: f64) -> OperationRecord {
    let params = serde_json::json!({
        "targets": [body_id(BODY)],
        "translate": [{"value": 0.0}, {"value": dy}, {"value": 0.0}],
        "copy": false
    });
    OperationRecord::new(
        RecordId(Uuid::from_u128(rec)),
        0,
        "Move",
        Operation::Known(KnownOperation::TransformBody(
            serde_json::from_value(params).unwrap(),
        )),
    )
}

fn append(rt: &mut DocumentRuntime, record: OperationRecord) {
    rt.apply(EditCommand::AddOperation {
        record,
        at_cursor: true,
    })
    .unwrap();
}

/// A selected checkpoint that cannot be restored is replaced by a silent replay
/// from step 0. When that replay halts below the checkpoint, the published body
/// lacks operations the remembered history still names.
#[tokio::test]
async fn a_fallback_replay_that_halts_below_the_checkpoint_marks_the_body() {
    let backend = Arc::new(FakeBackend {
        modifies: [1, 2, 3].map(|step| (step, body_id(BODY))).into(),
        ..FakeBackend::default()
    });
    let mut rt = runtime_with(backend.clone());
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    append(&mut rt, move_record(0x11, 3.0));
    append(&mut rt, move_record(0x12, 3.0));
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let id = promote_on(&mut rt, BODY, "f:1").await;
    rt.occt_fingerprint = String::new();
    rt.checkpoints.save(
        2,
        CheckpointArtifacts {
            step: 2,
            artifacts: vec![],
            element_map_partition: vec![],
            signatures: sigs(2),
            history_prefix_hash: onecad_core::regen::history_prefix_hash(
                &rt.regen.timeline.records()[..3],
            ),
            context: None,
        },
    );
    append(&mut rt, move_record(0x13, 4.0));
    *backend.late_failing_step.lock().unwrap() = Some(1);
    let prepared = rt.begin_regen(RegenRequest::ToEnd { from: 3 }).unwrap();
    assert!(
        rt.last_regen_used_checkpoint(),
        "the checkpoint is selected"
    );
    let driven = prepared.drive(CancelToken::new()).await;
    assert!(rt.begin_isolation_regen(&driven).is_none());
    assert!(rt.finish_regen(driven).published());
    let head = rt.latest_snapshot.clone().unwrap();
    assert_eq!(head.step_index, Some(0), "the fallback halted at step 1");
    assert!(stale(&rt, &id), "the body lost both moves");
    assert!(saved_stale(&mut rt, &id));
}

/// History recorded for a step under OTHER upstream records says nothing about
/// what that step did this time.
#[tokio::test]
async fn history_seen_under_another_prefix_proves_nothing() {
    for edited in [false, true] {
        let backend = Arc::new(FakeBackend {
            modifies: [(2, body_id(BODY))].into(),
            ..FakeBackend::default()
        });
        let mut rt = runtime_with(backend);
        rt.apply(add_extrude(BODY, 25.0)).unwrap();
        rt.apply(add_extrude(0x11, 5.0)).unwrap();
        append(&mut rt, move_record(0x12, 3.0));
        published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
        let id = promote_on(&mut rt, BODY, "f:1").await;
        if edited {
            rt.apply(EditCommand::UpdateOperationParams {
                record: RecordId(Uuid::from_u128(0x11)),
                op: extrude_record(0x11, 6.0).op,
            })
            .unwrap();
            assert!(!stale(&rt, &id), "none of its own records changed");
        }
        let mut restored = BodyRegistry::new();
        for meta in rt.regen.bodies.bodies() {
            restored.register(meta.clone());
        }
        rt.regen.bodies = restored;
        let snap = rt.latest_snapshot.clone().unwrap();
        // The checkpoint replay re-ran nothing below its base, so its states are
        // not in the snapshot either.
        let snap = onecad_core::regen::ModelSnapshot {
            step_states: vec![],
            ..(*snap).clone()
        };
        let scope = anchor_staleness::ReplayScope {
            floor: 3,
            to_end: true,
        };
        rt.settle_anchor_lineage(&snap, scope);
        assert_eq!(stale(&rt, &id), edited, "upstream edited: {edited}");
    }
}

/// `BODY` modified by step 1, saved from a complete head.
async fn saved_modified_body() -> (tempfile::TempDir, std::path::PathBuf, ElementId) {
    let mut rt = runtime_with(modifying_backend());
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    rt.apply(add_extrude(0x11, 5.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let id = promote_on(&mut rt, BODY, "f:1").await;
    assert!(!saved_stale(&mut rt, &id), "a complete current head");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("modified.onecad");
    rt.save(&path, save_meta()).unwrap();
    (dir, path, id)
}

#[tokio::test]
async fn a_first_publish_that_halts_does_not_reproduce_the_saved_head() {
    let (_dir, path, id) = saved_modified_body().await;
    let open = |backend: Arc<FakeBackend>| {
        DocumentRuntime::open(&path, backend.clone(), backend.clone(), backend).unwrap()
    };
    let mut halted = open(Arc::new(FakeBackend::with_failing_steps(&[1])));
    published(&mut halted, RegenRequest::RevertToEnd { from: 0 }).await;
    assert_eq!(halted.latest_snapshot.as_ref().unwrap().step_index, Some(0));
    assert!(stale(&halted, &id), "the body lacks step 1");
}

/// A preview is not the replay a reopen owes, even when it reaches the last step.
#[tokio::test]
async fn a_first_publish_that_is_a_preview_proves_nothing() {
    let (_dir, path, id) = saved_modified_body().await;
    for (request, expected) in [
        (RegenRequest::RevertToEnd { from: 0 }, false),
        (RegenRequest::ToStep(1), true),
    ] {
        let backend = modifying_backend();
        let mut rt =
            DocumentRuntime::open(&path, backend.clone(), backend.clone(), backend).unwrap();
        published(&mut rt, request).await;
        assert_eq!(stale(&rt, &id), expected, "{request:?}");
    }
}

/// An anchor captured on a preview head is current there, but a reopen rebuilds
/// the complete timeline instead.
#[tokio::test]
async fn a_save_on_a_preview_head_keeps_no_fresh_claim() {
    let mut rt = runtime_with(modifying_backend());
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    rt.apply(add_extrude(0x11, 5.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    published(&mut rt, RegenRequest::ToStep(0)).await;
    let id = promote_on(&mut rt, BODY, "f:1").await;
    assert!(!stale(&rt, &id), "fresh on the head it was picked on");
    assert!(saved_stale(&mut rt, &id));
}
