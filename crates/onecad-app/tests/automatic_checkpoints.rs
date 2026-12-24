//! ONECAD-374: a long replay leaves a checkpoint behind, and nothing but the number of
//! replayed steps can tell.
//!
//! Every test runs the production regen driver on the real OCCT worker
//! (`ONECAD_WORKER_PATH`; `ONECAD_REQUIRE_WORKER=1` turns a missing binary into a
//! failure).

#[path = "automatic_checkpoints/model.rs"]
mod model;
#[path = "automatic_checkpoints/twin.rs"]
mod twin;

use onecad_app::api;
use onecad_app::dto::NativeGestureSource;
use onecad_app::imports::prepare_import;
use onecad_app::state::AppState;
use onecad_app::worker::wire::GestureTarget;
use onecad_core::document::record::OperationRecord;
use onecad_core::document::repair::{RepairItem, RepairReason};
use onecad_core::edit::EditCommand;
use onecad_core::ids::{EntityId, SketchId};
use onecad_core::math::Vec2;
use onecad_core::regen::{Outcome, StoppedReason};
use onecad_core::sketch::{Sketch, SketchEntity, WorldPlane};
use std::path::Path;
use twin::{real_worker, request_of, Side, Twins};

fn append(records: impl IntoIterator<Item = OperationRecord>) -> Vec<EditCommand> {
    records
        .into_iter()
        .map(|record| EditCommand::AddOperation {
            record,
            at_cursor: true,
        })
        .collect()
}

fn set(record: OperationRecord) -> Vec<EditCommand> {
    vec![EditCommand::UpdateOperationParams {
        record: record.record_id,
        op: record.op,
    }]
}

fn ten_steps() -> Vec<EditCommand> {
    let mut part: Vec<OperationRecord> = model::prism().into();
    part.extend(model::split_plate());
    part.extend(model::rebound_block());
    append(part)
}

fn blocks(range: std::ops::Range<usize>) -> Vec<EditCommand> {
    append(range.flat_map(model::block))
}

fn depth_of_block(n: usize, depth: f64) -> Vec<EditCommand> {
    let record = 0x1_0000 + n as u128;
    vec![EditCommand::UpdateOperationParams {
        record: model::id(record),
        op: model::extrusion(record, depth, None),
    }]
}

async fn warnings(twins: &Twins) -> Vec<String> {
    let shown = twins.warm.with(|rt| rt.projection().features).await;
    let diagnostics = shown.into_iter().flat_map(|feature| feature.diagnostics);
    diagnostics.map(|diagnostic| diagnostic.code).collect()
}

/// One document with everything a checkpoint has to carry over: a split and its
/// ordinals, a standing warning, referenced and coloured elements with a congruent twin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkpointed_document_equals_its_replay() {
    let Some(bin) = real_worker() else { return };
    let mut twins = Twins::open(&bin).await;
    twins.edit("ten steps", |_| ten_steps()).await;
    twins.ran("nothing to start from", 10, 10);

    twins.pick("tip", model::TIP, model::TIP).await;
    twins.pick("cap", model::CAP, model::CAP_PICK).await;
    twins.pick("edge", model::EDGE, model::EDGE).await;
    let colour = |element, color| EditCommand::SetFaceColor {
        body: model::body(model::PRISM),
        element_id: element,
        color: Some(color),
    };
    twins
        .edit("references below the head", |side| {
            let mut commands = vec![
                colour(side.element("tip"), [0, 0, 255, 255]),
                colour(side.element("cap"), [255, 0, 0, 255]),
            ];
            commands.extend(append([
                model::fillet(&side.element("edge"), 1.0),
                model::hole(&side.element("cap"), model::CAP_PICK, 3.0),
            ]));
            commands
        })
        .await;
    twins.ran("only the new steps", 2, 12);
    assert_eq!(warnings(&twins).await, ["REGION_REBOUND_BY_ANCHOR"]);

    twins.edit("four more boxes", |_| blocks(0..4)).await;
    twins.ran("from the only checkpoint", 10, 20);
    twins.edit("last feature", |_| depth_of_block(3, 7.0)).await;
    twins
        .edit("a referencing feature in the middle", |side| {
            set(model::fillet(&side.element("edge"), 2.0))
        })
        .await;
    twins.ran("from below the edit", 10, 20);
    twins.undo("undo in the middle").await;
    twins.redo("redo in the middle").await;

    twins
        .edit("the halves trade places", |_| set(model::slab_sketch(19.0)))
        .await;
    let gate = |item: &RepairItem| item.reason == RepairReason::OrdinalPermutation;
    let gated = twins
        .warm
        .with(|rt| rt.repair_items().iter().any(gate))
        .await;
    assert!(gated, "the ordinal evidence came through the checkpoints");
    twins.edit("on top of the halt", |_| blocks(4..5)).await;
    twins.undo("undo on top of the halt").await;
    twins.undo("the halves trade back").await;

    twins
        .edit("roll back", |_| {
            vec![EditCommand::SetRollback { cursor: 11 }]
        })
        .await;
    twins
        .edit("insert at the bar", |_| append([model::shift(-20.0)]))
        .await;
    twins
        .edit("roll forward", |_| {
            vec![EditCommand::SetRollback { cursor: 21 }]
        })
        .await;
    twins
        .edit("append after the insert", |_| blocks(5..6))
        .await;

    twins
        .edit("suppress the hole", |_| {
            vec![EditCommand::SetOperationSuppression {
                record: model::id(0xA03),
                suppressed: true,
                cascade: false,
            }]
        })
        .await;
    twins.undo("unsuppress").await;
    twins
        .edit("delete a box in the middle", |_| {
            vec![EditCommand::RemoveOperation {
                record: model::id(0x1_0001),
            }]
        })
        .await;
    twins.undo("bring it back").await;

    twins.restart().await;
    twins.edit("after the restart", |_| blocks(6..7)).await;
    twins.ran("from the new worker's checkpoint", 2, 25);

    let mut twins = twins.reopen(&bin).await;
    twins.ran("a reopened document has no checkpoint", 25, 25);
    twins.edit("after the reopen", |_| blocks(7..8)).await;
    twins.ran("until its first replay left one", 2, 27);
    twins.close().await;
}

/// Undo and the rollback bar can stop where nothing above the checkpoint executes, and the
/// bar can cross the checkpoint without an edit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rolling_around_a_checkpoint_equals_its_replay() {
    let Some(bin) = real_worker() else { return };
    let mut twins = Twins::open(&bin).await;
    twins.edit("ten steps", |_| ten_steps()).await;
    twins
        .edit("move the prism", |_| append([model::shift(5.0)]))
        .await;
    twins
        .edit("suppress the move", |_| {
            vec![EditCommand::SetOperationSuppression {
                record: model::id(0xA04),
                suppressed: true,
                cascade: false,
            }]
        })
        .await;
    twins.edit("a box above it", |_| blocks(0..1)).await;
    twins.undo("the box is gone").await;
    twins.redo("the box is back").await;

    let roll = |cursor| move |_: &twin::Side| vec![EditCommand::SetRollback { cursor }];
    twins
        .edit("roll back to the suppressed step", roll(11))
        .await;
    twins.edit("roll below the checkpoint", roll(6)).await;
    twins.edit("roll forward across it", roll(13)).await;
    twins.ran("the box, from the same checkpoint", 2, 12);
    twins.close().await;
}

/// The worker stands at the checkpoint when the first step on it fails, and a drag starts
/// only on the history the worker stands at.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sketch_drags_on_a_head_that_stopped_at_its_checkpoint() {
    let Some(bin) = real_worker() else { return };
    let mut side = Side::open(&bin, true).await;
    let corner = EntityId(uuid::Uuid::from_u128(2));
    let sketch = {
        let id = SketchId(uuid::Uuid::from_u128(1));
        let mut sketch = Sketch::on_world_plane(id, "Point", WorldPlane::XY);
        let at = Vec2::new_unchecked(50.0, 50.0);
        let point = SketchEntity::point(corner, at, false, false);
        sketch.add_entity(point).unwrap();
        sketch
    };
    let dragged = sketch.id;
    side.commit(vec![EditCommand::AddSketch { sketch }]).await;
    side.commit(ten_steps()).await;
    side.pick("edge", model::body(model::PRISM), model::EDGE, model::EDGE)
        .await;
    let too_wide = model::fillet(&side.element("edge"), 500.0);
    let outcome = side.commit(append([too_wide])).await;
    let Outcome::Published(head) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(head.stopped_reason, StoppedReason::OpFailed);
    assert_eq!(side.replayed, 1, "from the checkpoint");

    let state = AppState::default();
    *state.runtime.lock().await = side.runtime.lock().await.take();
    let scope = {
        let mut guard = state.runtime.lock().await;
        let rt = guard.as_mut().unwrap();
        rt.enter_sketch(dragged).await.expect("sketch opens");
        let source = NativeGestureSource {
            capture: 1,
            generation: 1,
        };
        rt.native_gesture_scope(dragged, source).unwrap()
    };
    let drag = api::begin_native_gesture(&state, scope, GestureTarget::point(corner));
    let handle = drag.await.unwrap();
    api::ready_native_gesture(&handle).await.expect("drags");
    api::cancel_native_gesture(&handle).await.unwrap();
    side.wm.retire();
}

/// The worker erases what stands above an import it reads again, and a document that still
/// offered it would get the replay of a failed restore, not one of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replayed_import_drops_the_checkpoints_above_it() {
    let Some(bin) = real_worker() else { return };
    let mut side = Side::open(&bin, true).await;
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/colored_boxes.step");
    let import = prepare_import(&side.wm, &source).await.expect("import");
    let recorded = side.with(|rt| rt.add_import_record(&import, false)).await;
    side.regen(request_of(&recorded.expect("record"))).await;
    side.commit(blocks(0..4)).await;
    side.commit(blocks(4..5)).await;
    assert_eq!(side.with(|rt| rt.checkpoint_steps()).await, [8]);

    let roll = |cursor| vec![EditCommand::SetRollback { cursor }];
    side.commit(roll(3)).await;
    assert_eq!(side.with(|rt| rt.checkpoint_steps()).await, [2]);
    side.commit(roll(11)).await;
    assert_eq!(side.replayed, 8, "from the checkpoint at the bar");
    side.wm.retire();
}

/// A later feature consumed the picked face, and undoing it brings the face back through
/// the hole that still names it: a row of the element index that only the replay of a
/// step below the checkpoint writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_element_a_reference_brings_back_is_listed_without_replaying_it() {
    let Some(bin) = real_worker() else { return };
    let mut twins = Twins::open(&bin).await;
    twins
        .edit("prism and boxes", |_| {
            let mut part = append(model::prism());
            part.extend(blocks(0..3));
            part
        })
        .await;
    twins.pick("tip", model::TIP, model::TIP).await;
    twins
        .edit("drill the tip", |side| {
            let mut part = append([model::hole(&side.element("tip"), model::TIP, 3.0)]);
            part.extend(blocks(3..7));
            part
        })
        .await;
    twins.edit("one more box", |_| blocks(7..8)).await;
    twins
        .edit("split the prism", |_| append(model::split_prism()))
        .await;
    twins.undo("unsplit").await;
    twins.ran("from above the hole", 2, 19);
    twins.close().await;
}

/// OCCT writes into the shapes it is given, and a preview runs on the head the checkpoint
/// was taken of. Trying a fillet that does not fit, and closing the tool, must not reach
/// the next feature.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_preview_does_not_reach_the_next_feature() {
    let Some(bin) = real_worker() else { return };
    let mut twins = Twins::open(&bin).await;
    twins
        .edit("plate and a box", |_| {
            let mut part = append(model::drilled_plate());
            part.extend(blocks(0..1));
            part
        })
        .await;
    let edge = model::BLOCK_EDGE;
    twins.pick_on(model::DRILLED, "edge", edge, edge).await;
    let fillet = |side: &twin::Side, radius| {
        model::fillet_on(model::DRILLED, &side.element("edge"), edge, radius)
    };
    assert!(twins.preview_is_refused(|side| fillet(side, 3.0)).await);
    twins.edit("a slot", |_| append(model::slot())).await;
    twins.ran("from the checkpoint", 2, 10);
    twins.undo("without the slot").await;
    twins.close().await;
}

/// The checkpoint of an explicit save stands in for a replay in the same way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_head_built_on_a_saved_checkpoint_equals_its_replay() {
    let Some(bin) = real_worker() else { return };
    let mut twins = Twins::open(&bin).await;
    twins
        .edit("split plate", |_| append(model::split_plate()))
        .await;
    twins
        .edit("rebound box", |_| append(model::rebound_block()))
        .await;
    let runtime = twins.warm.runtime.clone();
    let mut saved = runtime.lock().await;
    saved.as_mut().unwrap().take_checkpoint_at_head().await;
    drop(saved);
    twins.edit("one more box", |_| blocks(0..1)).await;
    twins.ran("from the saved head", 2, 10);
    twins.close().await;
}

/// Boxes with a pocket each, built in `commits` commits, then edited everywhere.
async fn long_history(steps: usize, commits: usize) {
    let Some(bin) = real_worker() else { return };
    let mut twins = Twins::open(&bin).await;
    let last = steps / 4 - 1;
    let part = |n: usize| append(model::block(n).into_iter().chain(model::pocket(n)));
    for commit in 0..commits {
        let built = last * commit / commits..last * (commit + 1) / commits;
        let new = built.len() * 4;
        twins
            .edit("build", |_| built.clone().flat_map(part).collect())
            .await;
        twins.ran("the steps of this commit", new, built.end * 4);
    }
    twins.edit("one more", |_| part(last)).await;

    let middle = last / 2;
    twins.edit("tail", |_| depth_of_block(last, 7.0)).await;
    twins.ran("from the last checkpoint", 4, steps);
    twins.edit("middle", |_| depth_of_block(middle, 7.0)).await;
    twins.undo("undo in the middle").await;
    twins.redo("redo in the middle").await;
    twins.edit("first", |_| depth_of_block(0, 7.0)).await;
    twins.undo("undo at the start").await;
    let bar = middle * 4;
    twins
        .edit("roll back", |_| {
            vec![EditCommand::SetRollback { cursor: bar }]
        })
        .await;
    twins
        .edit("insert", |_| append(model::block(last + 1)))
        .await;
    twins.ran("from the bar", 2, bar + 2);
    twins
        .edit("roll forward", |_| {
            vec![EditCommand::SetRollback { cursor: steps + 2 }]
        })
        .await;
    twins.restart().await;
    twins.edit("tail after a restart", |_| part(last + 2)).await;
    twins.ran("from the replay of the restart", 4, steps + 6);
    twins.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn forty_steps_equal_their_replay() {
    long_history(40, 4).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_hundred_steps_equal_their_replay() {
    long_history(200, 2).await;
}
