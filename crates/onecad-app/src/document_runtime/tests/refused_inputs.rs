//! Independent review of ONECAD-537/542: an operation input the §10 veto refused after an edit must
//! stay refused when a claim-free replay rebuilds the same history.

use super::*;

const TWIN: u128 = 0x11;

/// `BODY` (step 0), then an operation (step 1) whose input is a congruent twin.
async fn refused_after_edit() -> (Arc<FakeBackend>, DocumentRuntime) {
    let backend = Arc::new(FakeBackend::new());
    let mut rt = runtime_with(backend.clone());
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    rt.apply(add_extrude(TWIN, 5.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    *backend.twin_step.lock().unwrap() = Some(1);
    published(&mut rt, RegenRequest::RevertToEnd { from: 0 }).await;
    assert_eq!(last_step(&rt), Some(1), "a clean replay binds the twin");
    set_depth(&mut rt, 30.0);
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert_eq!(last_step(&rt), Some(0), "the edit makes it ambiguous");
    (backend, rt)
}

fn last_step(rt: &DocumentRuntime) -> Option<usize> {
    rt.latest_snapshot.as_ref().unwrap().step_index
}

fn saved(rt: &mut DocumentRuntime) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("refused.onecad");
    rt.save(&path, save_meta()).unwrap();
    (dir, path)
}

fn reopened(path: &std::path::Path, backend: &Arc<FakeBackend>) -> DocumentRuntime {
    DocumentRuntime::open(path, backend.clone(), backend.clone(), backend.clone()).unwrap()
}

#[tokio::test]
async fn a_refused_input_stays_refused_on_every_claim_free_replay() {
    let (backend, mut rt) = refused_after_edit().await;
    for request in [
        RegenRequest::RevertToEnd { from: 0 },
        RegenRequest::ToStep(1),
        RegenRequest::RevertToEnd { from: 1 },
    ] {
        published(&mut rt, request).await;
        assert_eq!(last_step(&rt), Some(0), "{request:?}");
        assert_eq!(rt.repair_items().len(), 1, "{request:?}");
    }
    let (_dir, path) = saved(&mut rt);
    let mut cold = reopened(&path, &backend);
    for pass in ["first", "second"] {
        published(&mut cold, RegenRequest::RevertToEnd { from: 0 }).await;
        assert_eq!(last_step(&cold), Some(0), "{pass} replay after the reopen");
    }
}

#[tokio::test]
async fn undo_lifts_the_refusal_and_redo_restores_it() {
    let (_, mut rt) = refused_after_edit().await;
    let undo = rt.undo().unwrap().regen.unwrap();
    published(&mut rt, undo).await;
    assert_eq!(last_step(&rt), Some(1), "the anchor is exact again");
    published(&mut rt, RegenRequest::RevertToEnd { from: 0 }).await;
    assert_eq!(last_step(&rt), Some(1));
    let redo = rt.redo().unwrap().unwrap().regen.unwrap();
    published(&mut rt, redo).await;
    assert_eq!(last_step(&rt), Some(0), "the same edited history");
}

/// An operation appended behind the halt is not owned by the refused one: the
/// isolation pass that builds it must not inherit the refusal.
#[tokio::test]
async fn the_isolation_pass_does_not_inherit_the_refusal() {
    let (backend, mut rt) = refused_after_edit().await;
    rt.apply(add_extrude(0x12, 5.0)).unwrap();
    backend.plan_claims.lock().unwrap().clear();
    published(&mut rt, RegenRequest::RevertToEnd { from: 0 }).await;
    assert_eq!(
        *backend.plan_claims.lock().unwrap(),
        vec![Some(0), None],
        "halted pass, isolation pass"
    );
    assert_eq!(rt.head_body_ids().len(), 2, "the independent body is built");
}

/// Picking the twin at the very point of the old anchor writes the same reference
/// again. It is a decision all the same, so the refusal must not outlive it.
#[tokio::test]
async fn re_picking_an_identical_input_lifts_the_refusal() {
    use onecad_core::edit::{InputPath, InputRef};
    let backend = Arc::new(FakeBackend {
        modifies: [(1, body_id(BODY))].into(),
        ..FakeBackend::default()
    });
    let mut rt = runtime_with(backend.clone());
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let id = promote_on(&mut rt, BODY, "f:1").await;
    let reference = face_ref(Some(&id), Some(1.0));
    let params = serde_json::json!({
        "openFaces": [id.as_str()], "faces": [&reference],
        "thickness": {"value": 2.0}, "targetBodyId": body_id(BODY),
    });
    let shell = KnownOperation::Shell(serde_json::from_value(params).unwrap());
    let record = RecordId(Uuid::from_u128(TWIN));
    rt.apply(EditCommand::AddOperation {
        record: OperationRecord::new(record, 0, "Shell", Operation::Known(shell)),
        at_cursor: true,
    })
    .unwrap();
    *backend.twin_step.lock().unwrap() = Some(1);
    set_depth(&mut rt, 30.0);
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    assert_eq!(last_step(&rt), Some(0));
    rt.apply(EditCommand::EditOperationInput {
        record,
        path: InputPath::ShellOpenFaces { index: 0 },
        reference: InputRef::Element(reference),
    })
    .unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 1 }).await;
    assert_eq!(last_step(&rt), Some(1), "the user decided");
    published(&mut rt, RegenRequest::RevertToEnd { from: 0 }).await;
    assert_eq!(last_step(&rt), Some(1), "and it stays decided");
}

/// A later append replays the refused step too, and its own claim starts above it.
#[tokio::test]
async fn an_append_replays_the_refused_input_as_refused() {
    let (backend, mut rt) = refused_after_edit().await;
    rt.apply(add_extrude(0x12, 5.0)).unwrap();
    backend.plan_claims.lock().unwrap().clear();
    published(&mut rt, RegenRequest::ToEnd { from: 2 }).await;
    assert_eq!(last_step(&rt), Some(0));
    assert_eq!(
        *backend.plan_claims.lock().unwrap(),
        vec![Some(0), Some(2)],
        "the isolation pass keeps only the append's own claim"
    );
}

/// The marker describes the history the head was built from. A file saved after
/// the undo, before its replay, must not carry the refusal into the restored one.
#[tokio::test]
async fn a_save_before_the_undo_is_published_carries_no_refusal() {
    let (backend, mut rt) = refused_after_edit().await;
    rt.undo().unwrap();
    let (_dir, path) = saved(&mut rt);
    let mut cold = reopened(&path, &backend);
    published(&mut cold, RegenRequest::RevertToEnd { from: 0 }).await;
    assert_eq!(last_step(&cold), Some(1));
}

/// ONECAD-536: an edit that plans nothing carries the restart replay. That replay
/// is claim-free, like the hook's own, and must keep the refusal.
#[tokio::test]
async fn a_restart_replay_carried_by_an_empty_plan_keeps_the_refusal() {
    let (backend, mut rt) = refused_after_edit().await;
    rt.apply(add_extrude(0x12, 5.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 2 }).await;
    let removed = rt
        .apply(EditCommand::RemoveOperation {
            record: RecordId(Uuid::from_u128(0x12)),
        })
        .unwrap();
    assert_eq!(removed.dirty.unwrap().from, 2, "past the applied end");
    assert_eq!(rt.on_worker_restart(WorkerEpoch(2)), None);
    backend.plan_claims.lock().unwrap().clear();
    published(&mut rt, RegenRequest::ToEnd { from: 2 }).await;
    assert_eq!(last_step(&rt), Some(0));
    assert_eq!(rt.repair_items().len(), 1);
    assert_eq!(*backend.plan_claims.lock().unwrap(), vec![Some(0)]);
}

/// A second remembered refusal lies inside the isolation pass: it must be claimed
/// there too, and only as low as itself.
#[tokio::test]
async fn the_isolation_pass_claims_the_refusals_it_still_reaches() {
    let (backend, mut rt) = refused_after_edit().await;
    for (seed, from) in [(0x12, 2), (0x13, 3)] {
        rt.apply(add_extrude(seed, 5.0)).unwrap();
        published(&mut rt, RegenRequest::ToEnd { from }).await;
    }
    rt.accepted_inputs = crate::document_runtime::accepted_inputs::AcceptedInputs::all_but(
        &rt.regen.timeline,
        &[1, 3],
    );
    for (request, isolated) in [
        (RegenRequest::RevertToEnd { from: 0 }, Some(2)),
        (RegenRequest::ToEnd { from: 3 }, Some(2)),
    ] {
        backend.plan_claims.lock().unwrap().clear();
        let prepared = rt.begin_regen(request).unwrap();
        let halted = prepared.drive(CancelToken::new()).await;
        let isolation = rt
            .begin_isolation_regen(&halted)
            .expect("independent steps");
        isolation.drive(CancelToken::new()).await;
        assert_eq!(
            *backend.plan_claims.lock().unwrap(),
            vec![Some(0), isolated],
            "{request:?}"
        );
    }
}

/// The executor drops `editedFrom: 0` from the replay that replaces a checkpoint it
/// cannot restore, so a refusal at step 1 must not depend on a checkpoint.
#[tokio::test]
async fn a_refusal_at_step_one_never_starts_from_a_checkpoint() {
    let (_, mut rt) = refused_after_edit().await;
    rt.occt_fingerprint = String::new();
    let below = &rt.regen.timeline.records()[..1];
    let artifacts = CheckpointArtifacts {
        step: 0,
        artifacts: vec![],
        element_map_partition: vec![],
        signatures: sigs(0),
        history_prefix_hash: onecad_core::regen::history_prefix_hash(below),
        context: None,
    };
    rt.checkpoints.save(0, artifacts);
    let request = RegenRequest::RevertToEnd { from: 1 };
    let accepted =
        crate::document_runtime::accepted_inputs::AcceptedInputs::all_but(&rt.regen.timeline, &[]);
    let refused = std::mem::replace(&mut rt.accepted_inputs, accepted);
    rt.begin_regen(request).unwrap();
    assert!(rt.last_regen_used_checkpoint, "control: it is selectable");
    rt.accepted_inputs = refused;
    rt.begin_regen(request).unwrap();
    assert!(!rt.last_regen_used_checkpoint);
    published(&mut rt, request).await;
    assert_eq!(last_step(&rt), Some(0));
}

/// ONECAD-374: the worker may have evicted the checkpoint a plan starts from. The
/// replay that replaces it must refuse the unaccepted input all the same.
#[tokio::test]
async fn an_evicted_checkpoint_keeps_the_refusal_above_it() {
    let (backend, mut rt) = refused_after_edit().await;
    *backend.twin_step.lock().unwrap() = None;
    rt.apply(add_extrude(0x12, 5.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    *backend.twin_step.lock().unwrap() = Some(2);
    rt.accepted_inputs =
        crate::document_runtime::accepted_inputs::AcceptedInputs::all_but(&rt.regen.timeline, &[2]);
    rt.occt_fingerprint = String::new();
    let artifacts = CheckpointArtifacts {
        step: 1,
        artifacts: vec![],
        element_map_partition: vec![],
        signatures: sigs(1),
        history_prefix_hash: onecad_core::regen::history_prefix_hash(
            &rt.regen.timeline.records()[..2],
        ),
        context: None,
    };
    rt.checkpoints.save(1, artifacts);
    backend.plan_claims.lock().unwrap().clear();
    // The fake worker restores nothing, so the executor replays from 0.
    published(&mut rt, RegenRequest::RevertToEnd { from: 2 }).await;
    assert_eq!(*backend.plan_claims.lock().unwrap(), vec![Some(1)]);
    assert_eq!(last_step(&rt), Some(1), "step 2 is still refused");
    assert_eq!(rt.repair_items().len(), 1);
}

/// The worker is told to keep exactly what the planner may still be offered.
#[tokio::test]
async fn a_checkpoint_ticket_retains_every_offered_step() {
    let backend = Arc::new(FakeBackend::with_checkpoints());
    let mut rt = runtime_with(backend);
    for (step, seed) in (0x10..0x18).enumerate() {
        rt.apply(add_extrude(seed, 5.0)).unwrap();
        published(&mut rt, RegenRequest::ToEnd { from: step }).await;
        let ticket = rt.prepare_checkpoint().unwrap();
        assert_eq!(ticket.retain_steps(), rt.checkpoint_steps());
        rt.take_checkpoint_at_head().await;
    }
    assert_eq!(
        rt.checkpoint_steps(),
        [0, 1, 2, 6, 7],
        "the ladder pruned, so the ticket shrank with it"
    );
}

/// A pick made while an edit still waits for its publish was made on geometry that
/// edit replaces: it is refused, and that refusal is remembered.
#[tokio::test]
async fn a_pick_made_before_an_edit_is_published_is_not_an_accepted_one() {
    use onecad_core::edit::{InputPath, InputRef};
    let backend = Arc::new(FakeBackend {
        modifies: [(1, body_id(BODY))].into(),
        ..FakeBackend::default()
    });
    let mut rt = runtime_with(backend.clone());
    rt.apply(add_extrude(BODY, 25.0)).unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 0 }).await;
    let id = promote_on(&mut rt, BODY, "f:1").await;
    let params = serde_json::json!({
        "openFaces": [id.as_str()], "faces": [face_ref(Some(&id), Some(1.0))],
        "thickness": {"value": 2.0}, "targetBodyId": body_id(BODY),
    });
    let shell = KnownOperation::Shell(serde_json::from_value(params).unwrap());
    let record = RecordId(Uuid::from_u128(TWIN));
    rt.apply(EditCommand::AddOperation {
        record: OperationRecord::new(record, 0, "Shell", Operation::Known(shell)),
        at_cursor: true,
    })
    .unwrap();
    published(&mut rt, RegenRequest::ToEnd { from: 1 }).await;
    *backend.twin_step.lock().unwrap() = Some(1);
    set_depth(&mut rt, 30.0);
    rt.apply(EditCommand::EditOperationInput {
        record,
        path: InputPath::ShellOpenFaces { index: 0 },
        reference: InputRef::Element(face_ref(Some(&id), Some(2.0))),
    })
    .unwrap();
    for request in [
        RegenRequest::ToEnd { from: 1 },
        RegenRequest::RevertToEnd { from: 0 },
    ] {
        published(&mut rt, request).await;
        assert_eq!(last_step(&rt), Some(0), "{request:?}");
    }
}

/// An inserted project is accepted on the word of its file only as far as its steps
/// read as they did there: a variable of this document may give them other values.
#[tokio::test]
async fn an_inserted_step_that_reads_differently_here_is_not_vouched_for() {
    let variable = |value| onecad_core::document::variables::Variable {
        id: onecad_core::ids::VariableId::new(),
        name: "depth".into(),
        value: Scalar::new(value),
        unit: onecad_core::document::variables::Unit::Mm,
    };
    let mut source = runtime_with(Arc::new(FakeBackend::new()));
    source
        .apply(EditCommand::AddVariable {
            variable: variable(25.0),
        })
        .unwrap();
    let EditCommand::AddOperation { mut record, .. } = add_extrude(BODY, 25.0) else {
        unreachable!()
    };
    let Operation::Known(KnownOperation::Extrude(params)) = &mut record.op else {
        unreachable!()
    };
    params.distance = Scalar::with_expr(25.0, "depth");
    source
        .apply(EditCommand::AddOperation {
            record,
            at_cursor: true,
        })
        .unwrap();
    source.apply(add_extrude(TWIN, 5.0)).unwrap();
    published(&mut source, RegenRequest::ToEnd { from: 0 }).await;
    let (_dir, path) = saved(&mut source);
    for (value, last) in [(25.0, 1), (30.0, 0)] {
        let backend = Arc::new(FakeBackend::new());
        *backend.twin_step.lock().unwrap() = Some(1);
        let mut rt = runtime_with(backend);
        rt.apply(EditCommand::AddVariable {
            variable: variable(value),
        })
        .unwrap();
        rt.import_project(&path).unwrap();
        for request in [
            RegenRequest::ToEnd { from: 0 },
            RegenRequest::RevertToEnd { from: 0 },
        ] {
            published(&mut rt, request).await;
            assert_eq!(last_step(&rt), Some(last), "depth {value}, {request:?}");
        }
    }
}
