//! Independent review of ONECAD-537/542 on the production worker: a Shell that opens prong L's tip.
//! Shifting the base sketch parks prong R's congruent tip on the stored anchor, so
//! the edit's publish refuses the input as `ambiguous`. No later replay of that
//! same history may bind it, and a re-picked face must stay accepted.

use super::edit_context::{append, face_at, promote, revert, shifted_u_sketch, TIP};
use super::*;
use onecad_core::edit::{InputPath, InputRef};

pub(super) const SHELL: u128 = 0xFACE;
/// Prong L's tip after the shift.
const MOVED_TIP: [f64; 3] = [-20.0, -15.0, 12.5];

pub(super) fn sid() -> SketchId {
    SketchId(Uuid::from_u128(0x537))
}

pub(super) fn face_ref(body: BodyId, id: &ElementId, at: [f64; 3]) -> serde_json::Value {
    serde_json::json!({
        "primary": {"bodyId": body, "elementId": id.as_str(), "kind": "face"},
        "anchor": {"worldPoint": at}
    })
}

pub(super) async fn shelled_prong(wm: &WorkerManager, rt: &mut DocumentRuntime) -> BodyId {
    let sketch = shifted_u_sketch(sid(), 0x5370, 0.0);
    append(
        rt,
        vec![
            sketch_record(SK_A, &sketch),
            extrude_record(EX_A, sid(), 25.0),
        ],
    )
    .await;
    let body = rt.head_body_ids()[0];
    let key = face_at(wm, rt, body, TIP).await;
    let id = promote(rt, body, key, TIP).await;
    let params = serde_json::json!({
        "openFaces": [id.as_str()], "faces": [face_ref(body, &id, TIP)],
        "thickness": {"value": 2.0}, "targetBodyId": body,
    });
    let shell = Operation::Known(KnownOperation::Shell(
        serde_json::from_value(params).unwrap(),
    ));
    let record = OperationRecord::new(RecordId(Uuid::from_u128(SHELL)), 0, "Shell", shell);
    append(rt, vec![record]).await;
    body
}

/// The last valid step and the reasons of the standing repair items.
fn outcome(rt: &DocumentRuntime, report: &RegenReport) -> (Option<usize>, Vec<String>) {
    let reasons = rt.repair_items().iter().map(|item| {
        let reason = serde_json::to_value(item.reason).unwrap();
        reason.as_str().unwrap().to_owned()
    });
    (published(report, "replay").step_index, reasons.collect())
}

pub(super) fn refused() -> (Option<usize>, Vec<String>) {
    (Some(1), vec!["ambiguous".into()])
}

pub(super) fn save(rt: &mut DocumentRuntime) -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("refused-input.onecad");
    rt.save(&path, save_meta()).unwrap();
    (temp, path)
}

#[tokio::test]
async fn a_refused_op_input_is_never_bound_by_a_later_replay() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = shelled_prong(&wm, &mut rt).await;
    let report = replay(&mut rt).await;
    assert_eq!(outcome(&rt, &report), (Some(2), vec![]), "clean control");

    rt.apply(EditCommand::UpdateOperationParams {
        record: RecordId(Uuid::from_u128(SK_A)),
        op: sketch_record(SK_A, &shifted_u_sketch(sid(), 0x5370, -20.0)).op,
    })
    .unwrap();
    let request = RegenRequest::ToEnd { from: 0 };
    let report = rt.run_regen(request, CancelToken::new()).await;
    assert_eq!(outcome(&rt, &report), refused(), "the edit publish");
    let report = replay(&mut rt).await;
    assert_eq!(outcome(&rt, &report), refused(), "same-session replay");
    revert(&mut rt, false).await;
    assert!(rt.repair_items().is_empty(), "undo: the anchor is exact");
    revert(&mut rt, true).await;
    assert_eq!(rt.repair_items().len(), 1, "redo: refused again");
    let (_temp, path) = save(&mut rt);
    wm.shutdown().await;

    let (cold, _) = fresh(&bin).await;
    let mut reopened = reopen(&path, &cold);
    for pass in ["cold reopen", "second replay"] {
        let report = replay(&mut reopened).await;
        assert_eq!(outcome(&reopened, &report), refused(), "{pass}");
    }

    // The user picks the moved tip. That evidence is current, so it binds now
    // and on every replay, in this process and the next.
    let key = face_at(&cold, &reopened, body, MOVED_TIP).await;
    let id = promote(&mut reopened, body, key, MOVED_TIP).await;
    let element = serde_json::from_value(face_ref(body, &id, MOVED_TIP)).unwrap();
    reopened
        .apply(EditCommand::EditOperationInput {
            record: RecordId(Uuid::from_u128(SHELL)),
            path: InputPath::ShellOpenFaces { index: 0 },
            reference: InputRef::Element(element),
        })
        .unwrap();
    let request = RegenRequest::ToEnd { from: 2 };
    let report = reopened.run_regen(request, CancelToken::new()).await;
    assert_eq!(outcome(&reopened, &report), (Some(2), vec![]), "repaired");
    // The inner wall behind prong R's closed tip: L is the opened prong.
    face_at(&cold, &reopened, body, [-18.0, 5.0, 12.5]).await;
    let report = replay(&mut reopened).await;
    assert_eq!(outcome(&reopened, &report), (Some(2), vec![]));
    let (_temp, path) = save(&mut reopened);
    cold.shutdown().await;

    let (last, _) = fresh(&bin).await;
    let mut again = reopen(&path, &last);
    let report = replay(&mut again).await;
    assert_eq!(outcome(&again, &report), (Some(2), vec![]));
    last.shutdown().await;
}

// ── Second independent review ────────────────────────────────────────────────

pub(super) fn shift(rt: &mut DocumentRuntime, dx: f64) {
    rt.apply(EditCommand::UpdateOperationParams {
        record: RecordId(Uuid::from_u128(SK_A)),
        op: sketch_record(SK_A, &shifted_u_sketch(sid(), 0x5370, dx)).op,
    })
    .unwrap();
}

pub(super) async fn run(
    rt: &mut DocumentRuntime,
    request: RegenRequest,
) -> (Option<usize>, Vec<String>) {
    let report = rt.run_regen(request, CancelToken::new()).await;
    outcome(rt, &report)
}

pub(super) fn clean() -> (Option<usize>, Vec<String>) {
    (Some(2), vec![])
}

pub(super) const EDIT: RegenRequest = RegenRequest::ToEnd { from: 0 };
pub(super) const REPLAY: RegenRequest = RegenRequest::RevertToEnd { from: 0 };

/// Whether a face (`f`) or edge (`e`) of `body` is centred at `at`.
pub(super) async fn key_at(
    wm: &WorkerManager,
    rt: &DocumentRuntime,
    body: BodyId,
    kind: char,
    at: [f64; 3],
) -> Option<TopoKey> {
    let snapshot = rt.head_snapshot_id().unwrap();
    for n in 1..=80 {
        let key = format!("{kind}:{n}");
        let found = wm.query_element_by_topo_key(snapshot, body, &key).await;
        let info = found.unwrap()?;
        let close = |(a, b): (&f64, f64)| (a - b).abs() < 1e-6;
        if info.center.iter().zip(at).all(close) {
            return Some(TopoKey::new(key));
        }
    }
    None
}

/// Typing the original value back is refused like any edit, but the original
/// history was already published with this very anchor. Undoing to it, or saving
/// and reopening it, must not keep the refusal.
#[tokio::test]
async fn returning_to_an_accepted_history_leaves_no_refusal_behind() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_prong(&wm, &mut rt).await;
    assert_eq!(run(&mut rt, REPLAY).await, clean());
    shift(&mut rt, -20.0);
    assert_eq!(run(&mut rt, EDIT).await, refused(), "the edit");
    shift(&mut rt, 0.0);
    assert_eq!(run(&mut rt, EDIT).await, refused(), "typed back");
    revert(&mut rt, false).await;
    assert_eq!(rt.repair_items().len(), 1, "the edited history again");
    revert(&mut rt, false).await;
    assert!(rt.repair_items().is_empty(), "the original history");
    let (_temp, path) = save(&mut rt);
    let mut reopened = reopen(&path, &wm);
    assert_eq!(run(&mut reopened, REPLAY).await, clean(), "reopened");
    wm.shutdown().await;
}

/// Editing another parameter of the refused operation says nothing about its input.
#[tokio::test]
async fn another_parameter_of_the_refused_operation_keeps_the_refusal() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_prong(&wm, &mut rt).await;
    shift(&mut rt, -20.0);
    assert_eq!(run(&mut rt, EDIT).await, refused());
    let mut record = rt
        .operation_record(RecordId(Uuid::from_u128(SHELL)))
        .unwrap();
    let Operation::Known(KnownOperation::Shell(params)) = &mut record.op else {
        panic!("shell");
    };
    params.thickness = Scalar::new(2.5);
    rt.apply(EditCommand::UpdateOperationParams {
        record: record.record_id,
        op: record.op,
    })
    .unwrap();
    let request = RegenRequest::ToEnd { from: 2 };
    assert_eq!(run(&mut rt, request).await, refused(), "a new thickness");
    assert_eq!(run(&mut rt, REPLAY).await, refused(), "and its replay");
    wm.shutdown().await;
}

fn edge_ref(body: BodyId, id: &ElementId, at: [f64; 3]) -> serde_json::Value {
    let mut reference = face_ref(body, id, at);
    reference["primary"]["kind"] = "edge".into();
    reference
}

async fn pick_edge(
    wm: &WorkerManager,
    rt: &mut DocumentRuntime,
    body: BodyId,
    at: [f64; 3],
) -> ElementId {
    let key = key_at(wm, rt, body, 'e', at).await.expect("edge");
    promote(rt, body, key, at).await
}

async fn repick_edge(
    wm: &WorkerManager,
    rt: &mut DocumentRuntime,
    body: BodyId,
    index: usize,
    at: [f64; 3],
) {
    let id = pick_edge(wm, rt, body, at).await;
    let element = serde_json::from_value(edge_ref(body, &id, at)).unwrap();
    rt.apply(EditCommand::EditOperationInput {
        record: RecordId(Uuid::from_u128(SHELL)),
        path: InputPath::FilletEdges { index },
        reference: InputRef::Element(element),
    })
    .unwrap();
}

/// A Fillet with two refused edges: one decision covers one edge.
#[tokio::test]
async fn re_picking_one_input_keeps_the_refusal_of_the_other() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    append(
        &mut rt,
        vec![
            sketch_record(SK_A, &shifted_u_sketch(sid(), 0x5370, 0.0)),
            extrude_record(EX_A, sid(), 25.0),
        ],
    )
    .await;
    let body = rt.head_body_ids()[0];
    let picks = [[0.0, 30.0, 12.5], [-20.0, 0.0, 12.5]];
    let ids = [
        pick_edge(&wm, &mut rt, body, picks[0]).await,
        pick_edge(&wm, &mut rt, body, picks[1]).await,
    ];
    let params = serde_json::json!({
        "radius": {"value": 1.0}, "edgeIds": [ids[0].as_str(), ids[1].as_str()],
        "edges": [edge_ref(body, &ids[0], picks[0]), edge_ref(body, &ids[1], picks[1])],
        "chainTangentEdges": false,
    });
    let op = KnownOperation::Fillet(serde_json::from_value(params).unwrap());
    let id = RecordId(Uuid::from_u128(SHELL));
    append(
        &mut rt,
        vec![OperationRecord::new(id, 0, "Fillet", Operation::Known(op))],
    )
    .await;
    shift(&mut rt, -20.0);
    let (last, reasons) = run(&mut rt, EDIT).await;
    assert_eq!((last, reasons.len()), (Some(1), 2), "{reasons:?}");

    repick_edge(&wm, &mut rt, body, 0, [0.0, 10.0, 12.5]).await;
    let request = RegenRequest::ToEnd { from: 2 };
    let (last, reasons) = run(&mut rt, request).await;
    assert_eq!(last, Some(1), "edge 1 was never re-picked");
    assert!(reasons.contains(&"ambiguous".into()), "{reasons:?}");
    assert_eq!(run(&mut rt, REPLAY).await.0, Some(1));

    let moved = [-20.0, -20.0, 12.5];
    repick_edge(&wm, &mut rt, body, 1, moved).await;
    assert_eq!(run(&mut rt, request).await, clean(), "both decided");
    assert!(
        key_at(&wm, &rt, body, 'e', moved).await.is_none(),
        "rounded"
    );
    let twin = key_at(&wm, &rt, body, 'e', picks[1]).await;
    assert!(twin.is_some(), "the congruent twin stays sharp");
    assert_eq!(run(&mut rt, REPLAY).await, clean(), "and stays decided");
    wm.shutdown().await;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Hide {
    RollBack,
    Suppress,
}

pub(super) async fn hide(
    rt: &mut DocumentRuntime,
    how: Hide,
    hidden: bool,
) -> (Option<usize>, Vec<String>) {
    let (command, request) = match how {
        Hide::RollBack => {
            let cursor = if hidden { 2 } else { 3 };
            let command = EditCommand::SetRollback { cursor };
            (command, RegenRequest::ToStep(cursor - 1))
        }
        Hide::Suppress => {
            let command = EditCommand::SetOperationSuppression {
                record: RecordId(Uuid::from_u128(SHELL)),
                suppressed: hidden,
                cascade: false,
            };
            (command, RegenRequest::ToEnd { from: 2 })
        }
    };
    rt.apply(command).unwrap();
    run(rt, request).await
}

/// A hidden step has no repair item, so the refusal cannot live on one.
async fn a_hidden_refusal_survives_a_save(how: Hide) {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_prong(&wm, &mut rt).await;
    shift(&mut rt, -20.0);
    assert_eq!(run(&mut rt, EDIT).await, refused());
    assert_eq!(hide(&mut rt, how, true).await, (Some(1), vec![]));
    let (_temp, path) = save(&mut rt);
    assert_eq!(hide(&mut rt, how, false).await, refused(), "same session");
    wm.shutdown().await;

    let (cold, _) = fresh(&bin).await;
    let mut reopened = reopen(&path, &cold);
    assert_eq!(run(&mut reopened, REPLAY).await, (Some(1), vec![]));
    let (_temp, again) = save(&mut reopened);
    assert_eq!(hide(&mut reopened, how, false).await, refused(), "reopened");
    let mut twice = reopen(&again, &cold);
    assert_eq!(run(&mut twice, REPLAY).await, (Some(1), vec![]));
    assert_eq!(hide(&mut twice, how, false).await, refused(), "saved twice");
    cold.shutdown().await;
}

#[tokio::test]
async fn a_save_while_rolled_back_keeps_the_refusal() {
    a_hidden_refusal_survives_a_save(Hide::RollBack).await;
}

#[tokio::test]
async fn a_save_while_suppressed_keeps_the_refusal() {
    a_hidden_refusal_survives_a_save(Hide::Suppress).await;
}

/// The step was hidden when the upstream edit was published, so it is resolved for
/// the first time after that edit by the request that shows it again.
async fn an_edit_below_a_hidden_step_is_claimed_when_it_returns(how: Hide) {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = shelled_prong(&wm, &mut rt).await;
    assert_eq!(hide(&mut rt, how, true).await, (Some(1), vec![]));
    shift(&mut rt, -20.0);
    let (_temp, unpublished) = save(&mut rt);
    assert_eq!(run(&mut rt, EDIT).await, (Some(1), vec![]));
    let (_temp, path) = save(&mut rt);
    assert_eq!(hide(&mut rt, how, false).await, refused());
    for path in [unpublished, path] {
        let mut reopened = reopen(&path, &wm);
        assert_eq!(run(&mut reopened, REPLAY).await, (Some(1), vec![]));
        assert_eq!(hide(&mut reopened, how, false).await, refused());
    }
    // Undone while hidden: the anchor is exact again.
    assert_eq!(hide(&mut rt, how, true).await, (Some(1), vec![]));
    shift(&mut rt, 0.0);
    assert_eq!(run(&mut rt, EDIT).await, (Some(1), vec![]));
    assert_eq!(hide(&mut rt, how, false).await, clean());
    face_at(&wm, &rt, body, [-18.0, 25.0, 12.5]).await;
    wm.shutdown().await;
}

#[tokio::test]
async fn rolling_forward_over_an_upstream_edit_refuses_the_twin() {
    an_edit_below_a_hidden_step_is_claimed_when_it_returns(Hide::RollBack).await;
}

#[tokio::test]
async fn unsuppressing_over_an_upstream_edit_refuses_the_twin() {
    an_edit_below_a_hidden_step_is_claimed_when_it_returns(Hide::Suppress).await;
}
