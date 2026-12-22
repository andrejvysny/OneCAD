//! What an accepted input is accepted FOR, on the production worker: a pick made on
//! a head that lacks a Move of its history (or has one more) is no decision, while a
//! history whose geometry did not change asks nothing. The scenarios come from the
//! independent review of the accepted-inputs rule (SCHEMA §7.2).

use super::edit_context::{append, face_at, promote, revert, shifted_u_sketch, TIP};
use super::refused_inputs::*;
use super::*;
use onecad_core::document::record::{ComponentSourceRef, MateKind};
use onecad_core::document::variables::{Unit, Variable};
use onecad_core::edit::{CommandOutcome, InputPath, InputRef};
use onecad_core::ids::VariableId;

const MOVE: u128 = 0x307E;
const SCREW: u128 = 0x5C;
const UNRELATED: u128 = 0xD0D0;
const SHELL_ID: RecordId = RecordId(Uuid::from_u128(SHELL));

fn rid(record: u128) -> RecordId {
    RecordId(Uuid::from_u128(record))
}

fn known(record: u128, name: &str, op: KnownOperation) -> OperationRecord {
    OperationRecord::new(rid(record), 0, name, Operation::Known(op))
}

/// The U prism, not shelled yet.
async fn prism(rt: &mut DocumentRuntime) -> BodyId {
    let sketch = shifted_u_sketch(sid(), 0x5370, 0.0);
    let records = vec![
        sketch_record(SK_A, &sketch),
        extrude_record(EX_A, sid(), 25.0),
    ];
    append(rt, records).await;
    rt.head_body_ids()[0]
}

fn move_record(record: u128, body: BodyId, dy: f64) -> OperationRecord {
    let params = serde_json::json!({
        "targets": [body], "translate": [{"value": 0.0}, {"value": dy}, {"value": 0.0}],
        "copy": false,
    });
    let op = KnownOperation::TransformBody(serde_json::from_value(params).unwrap());
    known(record, "Move", op)
}

fn unrelated() -> OperationRecord {
    let id = SketchId(Uuid::from_u128(0x9999));
    sketch_record(UNRELATED, &shifted_u_sketch(id, 0x9_9990, 200.0))
}

async fn picked(
    wm: &WorkerManager,
    rt: &mut DocumentRuntime,
    body: BodyId,
    at: [f64; 3],
) -> ElementId {
    let key = face_at(wm, rt, body, at).await;
    promote(rt, body, key, at).await
}

async fn append_shell(wm: &WorkerManager, rt: &mut DocumentRuntime, body: BodyId, at: [f64; 3]) {
    let id = picked(wm, rt, body, at).await;
    let params = serde_json::json!({
        "openFaces": [id.as_str()], "faces": [face_ref(body, &id, at)],
        "thickness": {"value": 2.0}, "targetBodyId": body,
    });
    let op = KnownOperation::Shell(serde_json::from_value(params).unwrap());
    append(rt, vec![known(SHELL, "Shell", op)]).await;
}

fn request(outcome: &CommandOutcome) -> RegenRequest {
    let from = outcome.dirty.unwrap().from;
    match outcome.regen {
        RegenHint::PreviewTo(step) => RegenRequest::ToStep(step),
        _ => RegenRequest::ToEnd { from },
    }
}

/// Re-picks the Shell's open face on the published head.
async fn repick(
    wm: &WorkerManager,
    rt: &mut DocumentRuntime,
    body: BodyId,
    at: [f64; 3],
) -> RegenRequest {
    let id = picked(wm, rt, body, at).await;
    let element = serde_json::from_value(face_ref(body, &id, at)).unwrap();
    let outcome = rt.apply(EditCommand::EditOperationInput {
        record: SHELL_ID,
        path: InputPath::ShellOpenFaces { index: 0 },
        reference: InputRef::Element(element),
    });
    request(&outcome.unwrap())
}

fn suppress(rt: &mut DocumentRuntime, record: u128, suppressed: bool) -> RegenRequest {
    let outcome = rt.apply(EditCommand::SetOperationSuppression {
        record: rid(record),
        suppressed,
        cascade: false,
    });
    request(&outcome.unwrap())
}

fn roll_to(rt: &mut DocumentRuntime, cursor: usize) -> RegenRequest {
    request(&rt.apply(EditCommand::SetRollback { cursor }).unwrap())
}

/// Whether the prong whose tip is centred at `y` is the open one: an inner wall
/// stands behind the other tip and none behind this one.
async fn opened(wm: &WorkerManager, rt: &DocumentRuntime, body: BodyId, y: f64) -> bool {
    let mut walls = Vec::new();
    for tip in [y - 20.0, y, y + 20.0] {
        let wall = key_at(wm, rt, body, 'f', [-18.0, tip, 12.5]).await;
        walls.push(wall.is_some());
    }
    !walls[1] && (walls[0] || walls[2])
}

fn ambiguous(last: usize) -> (Option<usize>, Vec<String>) {
    (Some(last), vec!["ambiguous".into()])
}

fn bound_to(last: usize) -> (Option<usize>, Vec<String>) {
    (Some(last), vec![])
}

async fn assert_refused_cold(wm: &WorkerManager, rt: &mut DocumentRuntime, last: usize) {
    assert_eq!(run(rt, REPLAY).await, ambiguous(last), "replay");
    let (_temp, path) = save(rt);
    let mut cold = reopen(&path, wm);
    assert_eq!(run(&mut cold, REPLAY).await, ambiguous(last), "reopened");
    // Both documents share the worker: hand it back.
    assert_eq!(run(rt, REPLAY).await, ambiguous(last), "back");
}

/// Rolled back below the Move, prong L's tip stands where the Move takes prong R's.
#[tokio::test]
async fn a_pick_made_while_a_move_below_is_hidden_is_not_an_accepted_one() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = prism(&mut rt).await;
    append(&mut rt, vec![move_record(MOVE, body, -20.0)]).await;
    append_shell(&wm, &mut rt, body, [-20.0, -15.0, 12.5]).await;
    let back = roll_to(&mut rt, 2);
    assert_eq!(run(&mut rt, back).await, bound_to(1));
    repick(&wm, &mut rt, body, TIP).await;
    let forward = roll_to(&mut rt, 4);
    assert_eq!(run(&mut rt, forward).await, ambiguous(2), "forward");
    assert_refused_cold(&wm, &mut rt, 2).await;
    // Answered on the head its history has, the question is settled.
    let answer = repick(&wm, &mut rt, body, [-20.0, -15.0, 12.5]).await;
    assert_eq!(run(&mut rt, answer).await, bound_to(3));
    assert!(opened(&wm, &rt, body, -15.0).await, "prong L");
    assert_eq!(run(&mut rt, REPLAY).await, bound_to(3));
    wm.shutdown().await;
}

/// The mirror case: the head has a Move above the hidden Shell that its history has
/// not. Prong L's shown tip stands where prong R's is without the Move.
#[tokio::test]
async fn a_pick_made_above_a_shown_move_is_not_an_accepted_one() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = prism(&mut rt).await;
    append_shell(&wm, &mut rt, body, TIP).await;
    append(&mut rt, vec![move_record(MOVE, body, 20.0)]).await;
    let hidden = suppress(&mut rt, SHELL, true);
    run(&mut rt, hidden).await;
    repick(&wm, &mut rt, body, [-20.0, 25.0, 12.5]).await;
    let shown = suppress(&mut rt, SHELL, false);
    assert_eq!(run(&mut rt, shown).await, ambiguous(1));
    assert_refused_cold(&wm, &mut rt, 1).await;
    wm.shutdown().await;
}

/// The pick arrives before the removal of the Move is published.
#[tokio::test]
async fn a_pick_on_a_head_that_still_has_a_removed_move_is_not_an_accepted_one() {
    let Some(bin) = real_worker() else { return };
    for delete in [true, false] {
        let (wm, mut rt) = fresh(&bin).await;
        let body = prism(&mut rt).await;
        append(&mut rt, vec![move_record(MOVE, body, 20.0)]).await;
        let at = [-20.0, 25.0, 12.5];
        append_shell(&wm, &mut rt, body, at).await;
        let hidden = suppress(&mut rt, SHELL, true);
        run(&mut rt, hidden).await;
        if delete {
            let record = rid(MOVE);
            rt.apply(EditCommand::RemoveOperation { record }).unwrap();
        } else {
            suppress(&mut rt, MOVE, true);
        }
        repick(&wm, &mut rt, body, at).await;
        let shown = suppress(&mut rt, SHELL, false);
        assert_eq!(run(&mut rt, shown).await, ambiguous(1), "delete {delete}");
        assert_refused_cold(&wm, &mut rt, 1).await;
        wm.shutdown().await;
    }
}

/// A Move of another body moves nothing the user picked: it must not make the
/// question unanswerable.
#[tokio::test]
async fn a_hidden_move_of_another_body_does_not_disqualify_a_pick() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = prism(&mut rt).await;
    let id = SketchId(Uuid::from_u128(0x9999));
    append(&mut rt, vec![unrelated(), extrude_record(0xE2, id, 25.0)]).await;
    let bodies = rt.head_body_ids();
    let other = *bodies.iter().find(|id| **id != body).unwrap();
    append(&mut rt, vec![move_record(MOVE, other, 50.0)]).await;
    append_shell(&wm, &mut rt, body, TIP).await;
    shift(&mut rt, -20.0);
    assert_eq!(run(&mut rt, EDIT).await, ambiguous(4));
    let back = roll_to(&mut rt, 4);
    run(&mut rt, back).await;
    repick(&wm, &mut rt, body, [-20.0, -15.0, 12.5]).await;
    let forward = roll_to(&mut rt, 6);
    assert_eq!(run(&mut rt, forward).await, bound_to(5));
    assert!(opened(&wm, &rt, body, -15.0).await, "prong L");
    wm.shutdown().await;
}

/// The suppressed step can never be the last valid one, so its edit stayed owed.
#[tokio::test]
async fn the_question_after_a_suppression_can_be_answered() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = prism(&mut rt).await;
    append(&mut rt, vec![unrelated()]).await;
    append_shell(&wm, &mut rt, body, TIP).await;
    let hidden = suppress(&mut rt, UNRELATED, true);
    assert_eq!(run(&mut rt, hidden).await, ambiguous(1), "the suppression");
    let answer = repick(&wm, &mut rt, body, TIP).await;
    assert_eq!(run(&mut rt, answer).await, bound_to(3), "the answer");
    assert!(opened(&wm, &rt, body, 5.0).await, "prong L");
    assert_eq!(run(&mut rt, REPLAY).await, bound_to(3), "its replay");
    wm.shutdown().await;
}

fn screw(target: serde_json::Value, kind: MateKind, at: [f64; 3]) -> OperationRecord {
    let source = ComponentSourceRef::Generator {
        generator_id: "iso4762".into(),
        generator_version: 1,
        params: Default::default(),
        extra: Default::default(),
    };
    let params = serde_json::json!({
        "componentId": "onecad.std.iso4762", "componentVersion": "1.0.0",
        "componentRevision": format!("sha256:{}", "0".repeat(64)),
        "params": {"thread": "M6"}, "source": source,
        "mate": {
            "selfAttachment": "shankAxis", "target": target, "kind": kind, "flipped": false,
        },
        "placement": {"translate": at.map(|v| serde_json::json!({"value": v}))},
    });
    let op = KnownOperation::PlaceComponent(serde_json::from_value(params).unwrap());
    known(SCREW, "Place Component", op)
}

/// The published seat of a mate is derived, and an undo does not restore it.
#[tokio::test]
async fn an_undo_below_a_mated_component_returns_to_the_accepted_history() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = prism(&mut rt).await;
    let cap = [-10.0, 15.0, 25.0];
    let id = picked(&wm, &mut rt, body, cap).await;
    let target = face_ref(body, &id, cap);
    append(&mut rt, vec![screw(target, MateKind::Coincident, cap)]).await;
    append_shell(&wm, &mut rt, body, TIP).await;
    assert_eq!(run(&mut rt, REPLAY).await, bound_to(3), "clean control");
    set_extrude_depth(&mut rt, 26.0);
    let edit = RegenRequest::ToEnd { from: 1 };
    assert_eq!(run(&mut rt, edit).await, ambiguous(2), "the edit");
    revert(&mut rt, false).await;
    assert!(rt.repair_items().is_empty(), "undo");
    assert!(opened(&wm, &rt, body, 5.0).await, "prong L");
    revert(&mut rt, true).await;
    assert_eq!(rt.repair_items().len(), 1, "redo");
    wm.shutdown().await;
}

fn disc_sketch(id: SketchId) -> Sketch {
    let e = |n: u128| EntityId(Uuid::from_u128(0xD15C_0000 + n));
    let mut sketch = Sketch::on_world_plane(id, "Disc", WorldPlane::XY);
    let centre = SketchEntity::point(e(0), Vec2::new_unchecked(100.0, 0.0), false, false);
    sketch.add_entity(centre).unwrap();
    let circle = SketchEntity::circle(e(1), e(0), 5.0, false).unwrap();
    sketch.add_entity(circle).unwrap();
    sketch
}

/// The first build of a cylindrical mate freezes its target axis on the record. A
/// redo restores the record without it.
#[tokio::test]
async fn a_redo_over_an_adopted_mate_axis_returns_to_the_accepted_history() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = prism(&mut rt).await;
    let id = SketchId(Uuid::from_u128(0xD15C));
    let disc = vec![
        sketch_record(0xD1, &disc_sketch(id)),
        extrude_record(0xD2, id, 25.0),
    ];
    append(&mut rt, disc).await;
    let bodies = rt.head_body_ids();
    let post = *bodies.iter().find(|id| **id != body).unwrap();
    let mut side = None;
    for n in 1..=3 {
        let key = format!("f:{n}");
        let snapshot = rt.head_snapshot_id().unwrap();
        let info = wm.query_element_by_topo_key(snapshot, post, &key).await;
        let centre = info.unwrap().unwrap().center;
        if (centre[2] - 12.5).abs() < 1e-6 {
            side = Some(TopoKey::new(key));
        }
    }
    let at = [0.0, 105.0, 12.5];
    let id = promote(&mut rt, post, side.expect("side face"), at).await;
    let target = face_ref(post, &id, at);
    append(&mut rt, vec![screw(target, MateKind::Concentric, at)]).await;
    let axis = |rt: &DocumentRuntime| {
        rt.operation_params(rid(SCREW)).unwrap()["mate"]
            .get("targetAxis")
            .cloned()
    };
    assert!(axis(&rt).is_some(), "control: the build froze the axis");
    append_shell(&wm, &mut rt, body, TIP).await;
    rt.undo().unwrap();
    let request = rt.undo().unwrap().regen.unwrap();
    run(&mut rt, request).await;
    rt.redo().unwrap();
    let request = rt.redo().unwrap().unwrap().regen.unwrap();
    println!("axis after redo: {:?}", axis(&rt));
    assert_eq!(run(&mut rt, request).await, bound_to(5), "both redone");
    assert!(opened(&wm, &rt, body, 5.0).await, "prong L");
    wm.shutdown().await;
}

/// The marks of the inserted file outlive the insertion.
#[tokio::test]
async fn an_inserted_project_keeps_its_refused_input() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut source) = fresh(&bin).await;
    let body = shelled_prong(&wm, &mut source).await;
    let (_clean, accepted) = save(&mut source);
    shift(&mut source, -20.0);
    assert_eq!(run(&mut source, EDIT).await, refused());
    let (_temp, path) = save(&mut source);

    let host = |wm: &WorkerManager| {
        DocumentRuntime::new_blank(
            Arc::new(wm.clone()),
            Arc::new(wm.clone()),
            Arc::new(wm.clone()),
        )
    };
    let mut rt = host(&wm);
    append(&mut rt, vec![unrelated()]).await;
    let insertion = request(&rt.import_project(&path).unwrap());
    let (_early, unpublished) = save(&mut rt);
    assert_eq!(run(&mut rt, insertion).await, ambiguous(2), "insertion");
    assert_refused_cold(&wm, &mut rt, 2).await;
    let mut cold = reopen(&unpublished, &wm);
    assert_eq!(run(&mut cold, REPLAY).await, ambiguous(2), "saved early");
    assert_eq!(run(&mut rt, REPLAY).await, ambiguous(2), "back");
    let answer = repick(&wm, &mut rt, body, [-20.0, -15.0, 12.5]).await;
    assert_eq!(run(&mut rt, answer).await, bound_to(3), "answered");

    // Control: what the file does not mark is accepted, so nothing is asked.
    let mut rt = host(&wm);
    append(&mut rt, vec![unrelated()]).await;
    let insertion = request(&rt.import_project(&accepted).unwrap());
    assert_eq!(run(&mut rt, insertion).await, bound_to(3), "accepted file");
    assert!(opened(&wm, &rt, body, 5.0).await, "prong L");
    wm.shutdown().await;
}

/// A variable nothing uses changes no effective record, so no anchor is outdated.
#[tokio::test]
async fn an_unused_variable_asks_for_nothing() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    shelled_prong(&wm, &mut rt).await;
    let id = VariableId::new();
    let variable = Variable {
        id,
        name: "unused".into(),
        value: Scalar::new(3.0),
        unit: Unit::Mm,
    };
    let added = request(&rt.apply(EditCommand::AddVariable { variable }).unwrap());
    assert_eq!(run(&mut rt, added).await, clean(), "added");
    let value = Scalar::new(4.0);
    let set = EditCommand::SetVariable {
        variable: id,
        value,
    };
    let changed = request(&rt.apply(set).unwrap());
    assert_eq!(run(&mut rt, changed).await, clean(), "changed");
    wm.shutdown().await;
}

/// A plan whose first step halts on a checkpoint reports no valid step of its own.
/// The steps below it are shown all the same.
#[tokio::test]
async fn the_question_on_a_checkpoint_base_can_be_answered() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let body = prism(&mut rt).await;
    append_shell(&wm, &mut rt, body, TIP).await;
    let back = roll_to(&mut rt, 2);
    run(&mut rt, back).await;
    let moved = move_record(MOVE, body, -20.0);
    append_at_cursor(&mut rt, moved).await;
    rt.take_checkpoint_at_head().await;
    let forward = roll_to(&mut rt, 4);
    let halted = run(&mut rt, forward).await;
    assert!(rt.last_regen_used_checkpoint(), "control: checkpoint base");
    assert_eq!(halted, (None, vec!["ambiguous".into()]), "the Move");
    let answer = repick(&wm, &mut rt, body, [-20.0, -15.0, 12.5]).await;
    assert_eq!(run(&mut rt, answer).await, bound_to(3), "the answer");
    assert!(opened(&wm, &rt, body, -15.0).await, "prong L");
    wm.shutdown().await;
}

/// Inserts at the rollback cursor and publishes up to it.
async fn append_at_cursor(rt: &mut DocumentRuntime, record: OperationRecord) {
    let insertion = EditCommand::AddOperation {
        record,
        at_cursor: true,
    };
    let inserted = request(&rt.apply(insertion).unwrap());
    let last = rt.run_regen(inserted, CancelToken::new()).await;
    assert_eq!(published(&last, "insertion").step_index, Some(2));
}
