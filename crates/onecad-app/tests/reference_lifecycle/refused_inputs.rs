//! Independent review of ONECAD-537/542 on the production worker: a Shell that opens prong L's tip.
//! Shifting the base sketch parks prong R's congruent tip on the stored anchor, so
//! the edit's publish refuses the input as `ambiguous`. No later replay of that
//! same history may bind it, and a re-picked face must stay accepted.

use super::edit_context::{append, face_at, promote, revert, shifted_u_sketch, TIP};
use super::*;
use onecad_core::edit::{InputPath, InputRef};

const SHELL: u128 = 0xFACE;
/// Prong L's tip after the shift.
const MOVED_TIP: [f64; 3] = [-20.0, -15.0, 12.5];

fn sid() -> SketchId {
    SketchId(Uuid::from_u128(0x537))
}

fn face_ref(body: BodyId, id: &ElementId, at: [f64; 3]) -> serde_json::Value {
    serde_json::json!({
        "primary": {"bodyId": body, "elementId": id.as_str(), "kind": "face"},
        "anchor": {"worldPoint": at}
    })
}

async fn shelled_prong(wm: &WorkerManager, rt: &mut DocumentRuntime) -> BodyId {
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

fn refused() -> (Option<usize>, Vec<String>) {
    (Some(1), vec!["ambiguous".into()])
}

fn save(rt: &mut DocumentRuntime) -> (tempfile::TempDir, PathBuf) {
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
