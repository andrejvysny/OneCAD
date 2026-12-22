//! Histories no publish ever accepted, on the production worker. Each sequence
//! ends with prong R's congruent tip standing on the anchor the Shell stores for
//! prong L. The Shell must halt as `ambiguous`; opening R is silent wrong geometry.
//! Every scenario comes from an independent review of ONECAD-537.

use super::edit_context::{append, face_at, promote, shifted_u_sketch, TIP};
use super::refused_inputs::*;
use super::*;
use onecad_core::edit::{InputPath, InputRef};

/// An operation between the body and the Shell that touches neither.
const UNRELATED: u128 = 0xD0D0;

/// Sketch, extrude, unrelated sketch, Shell on prong L's tip.
async fn shelled_above_an_unrelated_sketch(wm: &WorkerManager, rt: &mut DocumentRuntime) -> BodyId {
    let sketch = shifted_u_sketch(sid(), 0x5370, 0.0);
    let other = shifted_u_sketch(SketchId(Uuid::from_u128(0x9999)), 0x9_9990, 200.0);
    let below = vec![
        sketch_record(SK_A, &sketch),
        extrude_record(EX_A, sid(), 25.0),
        sketch_record(UNRELATED, &other),
    ];
    append(rt, below).await;
    let body = rt.head_body_ids()[0];
    let key = face_at(wm, rt, body, TIP).await;
    let id = promote(rt, body, key, TIP).await;
    let params = serde_json::json!({
        "openFaces": [id.as_str()], "faces": [face_ref(body, &id, TIP)],
        "thickness": {"value": 2.0}, "targetBodyId": body,
    });
    let shell = KnownOperation::Shell(serde_json::from_value(params).unwrap());
    let id = RecordId(Uuid::from_u128(SHELL));
    let record = OperationRecord::new(id, 0, "Shell", Operation::Known(shell));
    append(rt, vec![record]).await;
    body
}

fn remove_unrelated(rt: &mut DocumentRuntime) -> RegenRequest {
    let record = RecordId(Uuid::from_u128(UNRELATED));
    let outcome = rt.apply(EditCommand::RemoveOperation { record }).unwrap();
    RegenRequest::ToEnd {
        from: outcome.dirty.unwrap().from,
    }
}

/// The Shell halts at `step`, and no inner wall stands behind either prong's tip.
async fn assert_refused(
    wm: &WorkerManager,
    rt: &mut DocumentRuntime,
    request: RegenRequest,
    step: usize,
    what: &str,
) {
    let expected = (Some(step - 1), vec!["ambiguous".to_owned()]);
    assert_eq!(run(rt, request).await, expected, "{what}");
    let body = rt.head_body_ids()[0];
    for y in [-15.0, 5.0, 25.0] {
        let wall = key_at(wm, rt, body, 'f', [-18.0, y, 12.5]).await;
        assert!(wall.is_none(), "{what}: a prong was shelled");
    }
}

/// The refusal also outlives the process.
async fn assert_refused_after_reopen(wm: &WorkerManager, rt: &mut DocumentRuntime, step: usize) {
    let (_temp, path) = save(rt);
    let mut reopened = reopen(&path, wm);
    assert_refused(wm, &mut reopened, REPLAY, step, "reopened").await;
}

/// The Shell moves into the index the removal reports as its floor.
#[tokio::test]
async fn deleting_the_operation_below_a_refused_input_keeps_the_refusal() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_above_an_unrelated_sketch(&wm, &mut rt).await;
    shift(&mut rt, -20.0);
    assert_refused(&wm, &mut rt, EDIT, 3, "the edit").await;
    let request = remove_unrelated(&mut rt);
    assert_refused(&wm, &mut rt, request, 2, "the removal").await;
    assert_refused(&wm, &mut rt, REPLAY, 2, "its replay").await;
    assert_refused_after_reopen(&wm, &mut rt, 2).await;
    wm.shutdown().await;
}

#[tokio::test]
async fn deleting_the_operation_below_a_hidden_input_refuses_it_when_it_returns() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_above_an_unrelated_sketch(&wm, &mut rt).await;
    rt.apply(EditCommand::SetRollback { cursor: 3 }).unwrap();
    run(&mut rt, RegenRequest::ToStep(2)).await;
    shift(&mut rt, -20.0);
    run(&mut rt, EDIT).await;
    let request = remove_unrelated(&mut rt);
    rt.run_regen(request, CancelToken::new()).await;
    rt.apply(EditCommand::SetRollback { cursor: 3 }).unwrap();
    assert_refused(&wm, &mut rt, RegenRequest::ToStep(2), 2, "forward").await;
    wm.shutdown().await;
}

/// Edit 1's job was overtaken by edit 2, so undoing edit 2 shows a history that was
/// never published.
#[tokio::test]
async fn undoing_to_an_edit_that_never_published_refuses_the_twin() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_prong(&wm, &mut rt).await;
    shift(&mut rt, -20.0);
    set_extrude_depth(&mut rt, 26.0);
    let request = RegenRequest::ToEnd { from: 1 };
    assert_eq!(run(&mut rt, request).await, refused(), "both edits");
    let request = rt.undo().unwrap().regen.unwrap();
    assert_refused(&wm, &mut rt, request, 2, "undo").await;
    assert_refused_after_reopen(&wm, &mut rt, 2).await;
    wm.shutdown().await;
}

/// A rollback overtakes the edit's job: the Shell was shown at the edit and is first
/// resolved after it by the roll-forward.
#[tokio::test]
async fn rolling_back_before_an_edit_is_published_refuses_the_twin_on_return() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_prong(&wm, &mut rt).await;
    shift(&mut rt, -20.0);
    let back = hide(&mut rt, Hide::RollBack, true).await;
    assert_eq!(back, (Some(1), vec![]));
    assert_eq!(hide(&mut rt, Hide::RollBack, false).await, refused());
    assert_refused(&wm, &mut rt, REPLAY, 2, "replay").await;
    assert_refused_after_reopen(&wm, &mut rt, 2).await;
    wm.shutdown().await;
}

/// The pick is made on the head an undo is about to replace. In the restored
/// history prong R's tip stands where the user picked prong L's.
#[tokio::test]
async fn a_pick_on_a_head_an_undo_replaces_is_not_an_accepted_one() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = shelled_prong(&wm, &mut rt).await;
    shift(&mut rt, 20.0);
    assert_eq!(run(&mut rt, EDIT).await, refused());
    let at = [-20.0, 25.0, 12.5];
    let key = face_at(&wm, &rt, body, at).await;
    let id = promote(&mut rt, body, key, at).await;
    rt.undo().unwrap();
    let element = serde_json::from_value(face_ref(body, &id, at)).unwrap();
    rt.apply(EditCommand::EditOperationInput {
        record: RecordId(Uuid::from_u128(SHELL)),
        path: InputPath::ShellOpenFaces { index: 0 },
        reference: InputRef::Element(element),
    })
    .unwrap();
    let request = RegenRequest::ToEnd { from: 2 };
    assert_refused(&wm, &mut rt, request, 2, "the pick").await;
    assert_refused(&wm, &mut rt, REPLAY, 2, "its replay").await;
    wm.shutdown().await;
}

#[tokio::test]
async fn a_save_before_an_edit_is_published_keeps_the_twin_refused() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_prong(&wm, &mut rt).await;
    shift(&mut rt, -20.0);
    assert_refused_after_reopen(&wm, &mut rt, 2).await;
    wm.shutdown().await;
}
