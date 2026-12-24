//! When the viewport draws, waits and stays idle.
use super::test_support::{
    act, adopt, button, current, drawn, extruded, extruding, faces, fillet_block, gizmo_ball,
    moving, preview_ready, settle, step, translation, wait, with_block,
};
use crate::headless_app_tests::Headless;
use onecad_core::document::record::{KnownOperation, Operation};
use onecad_interaction::{Action, NumericParameter};
use onecad_render::{DisplayMode, RenderOptions};
use std::{
    sync::{Arc, atomic::AtomicBool, atomic::Ordering},
    time::Duration,
};

/// Keeps the previous UI pass sampling the scene image until the flag is set.
fn sampling(host: &mut Headless) -> Arc<AtomicBool> {
    let done = Arc::new(AtomicBool::new(false));
    host.app.sampled = false;
    host.app.sampling_done = done.clone();
    done
}

#[test]
fn a_camera_move_does_not_wait_for_the_previous_ui_pass() {
    let mut host = with_block();
    for turn in 1..4 {
        sampling(&mut host);
        host.app.doc.camera.roll_radians = 0.1 * f64::from(turn);
        let frame = step(&mut host, vec![]);
        assert!(frame.drawn, "the picture is stale: {frame:?}");
        assert_eq!(
            host.app.doc.view.unwrap().camera(),
            host.app.doc.camera,
            "the latest camera is drawn"
        );
    }
}

#[test]
fn a_replaced_resource_waits_for_the_previous_ui_pass() {
    type Change = (&'static str, fn(&mut Headless), fn(&Headless) -> bool);
    let changes: [Change; 5] = [
        (
            "scene",
            |host| adopt(host, vec![fillet_block()]),
            |host| current(&host.app),
        ),
        (
            "options",
            |host| {
                host.app.doc.display_options.choose(RenderOptions {
                    display_mode: DisplayMode::Wireframe,
                    ..Default::default()
                });
            },
            |host| host.app.renderer.options().display_mode == DisplayMode::Wireframe,
        ),
        (
            "size",
            |host| host.size.x += 40.0,
            |host| {
                host.app.renderer.size()[0] as f32 == super::test_support::viewport(host).width()
            },
        ),
        (
            "preview",
            |host| host.app.doc.clear_preview = true,
            |host| !host.app.doc.clear_preview,
        ),
        (
            "refused targets",
            |host| {
                let [width, height] = host.app.renderer.size();
                host.app.resize_refusal = Some(([width + 1, height], "refused".into()));
                host.app.draw_dirty = true;
            },
            |host| host.app.resize_refusal.is_none(),
        ),
    ];
    let mut host = with_block();
    for (what, change, applied) in changes {
        let done = sampling(&mut host);
        change(&mut host);
        assert!(!applied(&host), "{what}");
        for _ in 0..5 {
            let frame = step(&mut host, vec![]);
            assert!(!frame.drawn, "{what} was drawn while still sampled");
            assert!(!applied(&host), "{what} was replaced while still sampled");
            assert!(
                frame.delay <= Duration::from_millis(16),
                "{what} is forgotten: {frame:?}"
            );
            host.app.sampled = false;
        }
        done.store(true, Ordering::Release);
        assert!(drawn(&settle(&mut host)) >= 1, "{what}");
        assert!(applied(&host), "{what}");
    }
}

/// Presses the handle at `from`, drags it to `to` and holds it there.
fn hold(host: &mut Headless, from: egui::Pos2, to: egui::Pos2) {
    act(host, vec![egui::Event::PointerMoved(from)]);
    act(host, vec![button(from, true)]);
    act(host, vec![egui::Event::PointerMoved(to)]);
}

#[test]
fn an_extrude_handle_held_still_stops_the_frames() {
    let (mut host, axis) = extruding();
    host.app.dispatch(Action::DraftChanged("12".into()));
    wait(&mut host, "a preview", preview_ready);
    settle(&mut host);
    let (from, to) = (axis.at(&host, 12.0), axis.at(&host, 20.0));
    hold(&mut host, from, to);
    assert!(host.app.doc.extrude_handle.active());
    let held = settle(&mut host);
    assert_eq!(held.len(), 1, "{held:?}");
    let draft = |host: &Headless| {
        host.app
            .doc
            .interaction
            .tool
            .as_ref()
            .unwrap()
            .draft
            .clone()
    };
    assert_ne!(draft(&host), "12", "the last value reached the tool");
    let shown = host.app.renderer.preview_identity();
    // Every later move is still authored and previewed.
    let further = axis.at(&host, 28.0);
    act(&mut host, vec![egui::Event::PointerMoved(further)]);
    wait(&mut host, "the last preview", |app| {
        preview_ready(app) && app.renderer.preview_identity() != shown
    });
    act(&mut host, vec![button(further, false)]);
    assert!(!host.app.doc.extrude_handle.active());
}

#[test]
fn a_model_handle_held_still_stops_the_frames() {
    let mut host = Headless::with_document();
    host.app.doc.gesture += 1;
    let context = host.app.doc.interaction.context.clone().unwrap();
    let gear = onecad_interaction::modeling_records::gear(onecad_core::ids::RecordId::new(), 0);
    let begin = onecad_interaction::operand_binding::begin_bound(gear, 1, context).unwrap();
    host.app.dispatch(begin);
    host.app.doc.camera.offset = onecad_scene::DVec3::new(70.0, -110.0, 90.0);
    host.app.doc.fit_pending = false;
    wait(&mut host, "a preview", preview_ready);
    settle(&mut host);
    let tip = |host: &Headless, value| {
        let rect = super::test_support::viewport(host);
        crate::model_handle::testing_tip(&host.app, rect, Some(NumericParameter::GearHeight), value)
            .unwrap()
    };
    let (from, to) = (tip(&host, 5.0), tip(&host, 15.0));
    hold(&mut host, from, to);
    assert!(host.app.doc.model_handle.active());
    let held = settle(&mut host);
    assert_eq!(held.len(), 1, "{held:?}");
    act(&mut host, vec![button(to, false)]);
    assert!(!host.app.doc.model_handle.active());
    let tool = host.app.doc.interaction.tool.as_ref().unwrap();
    let height = tool.value(NumericParameter::GearHeight).unwrap();
    assert!(height > 6.0, "the released value stays: {height}");
}

#[test]
fn a_value_refused_during_a_file_action_is_authored_after_it() {
    let (mut host, axis) = extruding();
    host.app.dispatch(Action::DraftChanged("12".into()));
    wait(&mut host, "a preview", preview_ready);
    settle(&mut host);
    let (from, to) = (axis.at(&host, 12.0), axis.at(&host, 20.0));
    step(&mut host, vec![egui::Event::PointerMoved(from)]);
    step(&mut host, vec![button(from, true)]);
    host.app.doc.documents.running = true;
    step(&mut host, vec![egui::Event::PointerMoved(to)]);
    let draft = |host: &Headless| {
        host.app
            .doc
            .interaction
            .tool
            .as_ref()
            .unwrap()
            .draft
            .clone()
    };
    assert_eq!(draft(&host), "12", "authoring is refused while it runs");
    // The message about it first fades in a scroll bar.
    let waiting = (0..1000)
        .map(|_| step(&mut host, vec![]).delay)
        .find(|delay| !delay.is_zero());
    let waiting = waiting.expect("a busy loop");
    assert!(waiting < Duration::MAX, "the held value is forgotten");
    assert!(waiting >= Duration::from_millis(50), "{waiting:?}");
    host.app.doc.documents.running = false;
    settle(&mut host);
    assert_ne!(draft(&host), "12", "the held value was lost");
    act(&mut host, vec![button(to, false)]);
}

/// When the next frame is due once a message has faded in.
fn next_wake(host: &mut Headless) -> Duration {
    (0..1000)
        .map(|_| step(host, vec![]).delay)
        .find(|delay| !delay.is_zero())
        .expect("a busy loop")
}

#[test]
fn a_gizmo_held_still_stops_the_frames() {
    let (mut host, ball) = moving();
    let to = ball + egui::vec2(60.0, 0.0);
    hold(&mut host, ball, to);
    assert!(host.app.doc.transform_gizmo.gizmo.active());
    let held = settle(&mut host);
    assert_eq!(held.len(), 1, "{held:?}");
    let placed = translation(&host);
    assert_ne!(placed, [0.0; 3], "the drag reached the tool");
    // A move that snaps to the same placement authors nothing and draws nothing.
    let mut same = 0;
    for offset in [0.01, 0.02, 0.03, 0.02] {
        let frames = act(
            &mut host,
            vec![egui::Event::PointerMoved(to + egui::vec2(offset, 0.0))],
        );
        if translation(&host) == placed {
            same += 1;
            assert_eq!(drawn(&frames), 0, "{offset}: {frames:?}");
        }
    }
    assert!(same > 0, "every move changed the snapped placement");
    // Every other move is still authored, and the released gizmo shows where it ended.
    let further = to + egui::vec2(60.0, 0.0);
    act(&mut host, vec![egui::Event::PointerMoved(further)]);
    assert_ne!(translation(&host), placed);
    act(&mut host, vec![button(further, false)]);
    assert!(!host.app.doc.transform_gizmo.gizmo.active());
    assert_ne!(translation(&host), placed, "the released value stays");
    assert!((gizmo_ball(&host) - further).length() < 30.0);
}

#[test]
fn a_placement_refused_during_a_file_action_is_authored_after_it() {
    let (mut host, ball) = moving();
    let to = ball + egui::vec2(60.0, 0.0);
    step(&mut host, vec![egui::Event::PointerMoved(ball)]);
    step(&mut host, vec![button(ball, true)]);
    host.app.doc.documents.running = true;
    step(&mut host, vec![egui::Event::PointerMoved(to)]);
    assert_eq!(translation(&host), [0.0; 3], "authoring is refused");
    let waiting = next_wake(&mut host);
    assert!(waiting < Duration::MAX, "the held placement is forgotten");
    assert!(waiting >= Duration::from_millis(50), "{waiting:?}");
    host.app.doc.documents.running = false;
    settle(&mut host);
    let placed = translation(&host);
    assert_ne!(placed, [0.0; 3], "the held placement was lost");
    act(&mut host, vec![button(to, false)]);
    assert_eq!(translation(&host), placed);
}

#[test]
fn an_edit_waits_for_its_operands_without_frames() {
    let mut host = extruded();
    let display = host.app.doc.display.clone().unwrap();
    let mut records = display.records.iter();
    let extrude =
        records.find(|record| matches!(record.op, Operation::Known(KnownOperation::Extrude(_))));
    let begin = Action::BeginEdit {
        record: Box::new(extrude.unwrap().clone()),
        gesture: 1,
        context: host.app.doc.interaction.context.clone().unwrap(),
    };
    // The worker's read of the operands waits for the document.
    let document = host.app.doc.bridge.shared.test_state().runtime.clone();
    let held = loop {
        match document.clone().try_lock_owned() {
            Ok(held) => break held,
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    };
    let ready = |host: &Headless| crate::model_handle::testing_operands_read(&host.app);
    host.app.dispatch(begin);
    act(&mut host, vec![]);
    assert!(!ready(&host), "the read did not wait");
    drop(held);
    let start = std::time::Instant::now();
    while !ready(&host) {
        let waited = start.elapsed();
        assert!(waited < Duration::from_secs(10), "nothing drew the reply");
        // Only the frames the host is asked for.
        if host.ctx.has_requested_repaint() {
            step(&mut host, vec![]);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn one_draw_is_followed_by_one_frame() {
    let mut host = with_block();
    host.app.doc.camera.roll_radians += 0.2;
    let frame = step(&mut host, vec![]);
    assert!(frame.drawn);
    assert!(frame.delay < Duration::MAX, "nothing fences the draw");
    let after = settle(&mut host);
    assert_eq!(drawn(&after), 0, "{after:?}");
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(host.app.renderer.poll_idle().unwrap());
    assert!(!host.app.cad_needs_fence, "the draw was never fenced");
    assert!(!faces(&host).is_empty());
}
