//! Highlights are an optional overlay: a change draws the scene once, keeps what was
//! highlighted until its successor is ready, and no failure takes the viewport down.
use super::*;
use crate::{
    headless_app_tests::Headless,
    viewport::test_support::{
        Frame, act, adopt, beside, drawn, faces, fillet_block, gpu_limit, resident, settle, step,
        with_block,
    },
};
use onecad_interaction::selection_set::{SelectionMode, TopologyId, TopologyRef};
use std::time::Duration;

fn to(position: egui::Pos2) -> Vec<egui::Event> {
    vec![egui::Event::PointerMoved(position)]
}

/// Selects `face` as a click does and waits for its highlight.
fn select(host: &mut Headless, face: &str) {
    let scene = host.app.doc.display.as_ref().unwrap().scene.clone();
    let item = SelectionItem::Face(TopologyRef {
        scene: scene.identity(),
        body: scene.bodies()[0].body_id(),
        id: TopologyId::Snapshot(onecad_core::ids::TopoKey::new(face)),
    });
    crate::item_selection::apply(&mut host.app, SelectionMode::Replace, vec![item]);
    settle(host);
    assert_eq!(host.app.doc.topology.uploaded, 1, "{face} is highlighted");
}

fn hovered(host: &Headless) -> Option<&str> {
    let hover = host.app.doc.topology.hover.as_ref();
    hover.map(|target| target.topology_id.as_str())
}

/// Every CAD draw showed a highlight.
fn always_highlighted(frames: &[Frame]) -> bool {
    frames.iter().all(|frame| !frame.drawn || frame.highlighted)
}

fn highlight_bytes(host: &Headless) -> usize {
    let snapshot = host.app.doc.bridge.shared.host_budget.snapshot();
    let mut bytes = 0;
    for portion in &snapshot.portions {
        if portion.kind == crate::budget::Kind::Highlight {
            bytes += portion.bytes;
        }
    }
    bytes
}

/// Holds the shared CPU ledger so that no highlight can be admitted.
fn exhaust(host: &Headless) -> Vec<crate::budget::Lease> {
    let ledger = &host.app.doc.bridge.shared.host_budget;
    let mut held = Vec::new();
    while let Ok(lease) = ledger.reserve_kind(8 << 20, crate::budget::Kind::Preview) {
        held.push(lease);
    }
    assert!(!ledger.has_capacity(crate::budget::MAX_PREPARED_BYTES as usize));
    held
}

#[test]
fn a_hover_change_draws_once_and_never_blanks_the_selection() {
    let mut host = with_block();
    let faces = faces(&host);
    assert!(faces.len() >= 3, "{faces:?}");
    select(&mut host, &faces[0].1);
    for (position, id) in &faces[1..] {
        let frames = act(&mut host, to(*position));
        assert_eq!(hovered(&host), Some(id.as_str()));
        assert_eq!(host.app.doc.topology.uploaded, 2, "selection plus hover");
        assert!(always_highlighted(&frames), "blank draw: {frames:?}");
        assert_eq!(drawn(&frames), 1, "{frames:?}");
    }
}

#[test]
fn a_fast_sweep_keeps_the_selection_highlighted_in_every_draw() {
    let mut host = with_block();
    let faces = faces(&host);
    select(&mut host, &faces[0].1);
    let mut frames = Vec::new();
    for (position, _) in faces[1..].iter().cycle().take(24) {
        frames.push(step(&mut host, to(*position)));
    }
    frames.extend(settle(&mut host));
    assert!(always_highlighted(&frames), "blank draw: {frames:?}");
    assert!(drawn(&frames) <= 24, "{frames:?}");
    assert_eq!(host.app.doc.topology.uploaded, 2);
}

#[test]
fn leaving_the_model_draws_once_with_only_the_selection() {
    let mut host = with_block();
    let faces = faces(&host);
    select(&mut host, &faces[0].1);
    act(&mut host, to(faces[1].0));
    let away = beside(&host);
    let frames = act(&mut host, to(away));
    assert_eq!(hovered(&host), None);
    assert_eq!(host.app.doc.topology.uploaded, 1, "only the selection");
    assert!(always_highlighted(&frames), "blank draw: {frames:?}");
    assert_eq!(drawn(&frames), 1, "{frames:?}");
}

#[test]
fn a_highlight_without_a_target_is_removed_by_the_next_draw() {
    let mut host = with_block();
    let faces = faces(&host);
    act(&mut host, to(faces[0].0));
    assert!(host.app.renderer.has_highlights());
    let away = beside(&host);
    let frames = act(&mut host, to(away));
    assert_eq!(drawn(&frames), 1, "{frames:?}");
    let last = frames.iter().find(|frame| frame.drawn).unwrap();
    assert!(!last.highlighted, "the hovered face stays lit");
    // Nothing was prepared for an empty set, so no worker is waited for.
    assert!(!host.app.renderer.has_highlights());
    assert_eq!(host.app.doc.topology.uploaded, 0);
}

#[test]
fn a_new_scene_drops_highlights_of_the_old_one() {
    let mut host = with_block();
    let faces = faces(&host);
    act(&mut host, to(faces[0].0));
    let old = host.app.renderer.scene_identity();
    let away = beside(&host);
    adopt(&mut host, vec![fillet_block()]);
    step(&mut host, to(away));
    for frame in settle(&mut host) {
        assert!(host.app.renderer.scene_identity() != old || !frame.drawn);
    }
    assert!(!host.app.renderer.has_highlights());
}

#[test]
fn a_refused_reservation_leaves_the_viewport_ready_and_recovers() {
    let mut host = with_block();
    let faces = faces(&host);
    act(&mut host, to(faces[0].0));
    assert!(host.app.renderer.has_highlights());
    let held = exhaust(&host);
    let mut delays = Vec::new();
    step(&mut host, to(faces[1].0));
    for _ in 0..40 {
        delays.push(step(&mut host, vec![]).delay);
    }
    assert!(host.app.viewport_ready(), "{:?}", host.app.viewport_failure);
    assert!(host.app.doc.view.is_some());
    assert!(
        !host.app.renderer.has_highlights(),
        "a face no longer hovered stays lit"
    );
    let last = *delays.last().unwrap();
    assert!(last < Duration::MAX, "nothing retries");
    assert!(last >= Duration::from_millis(100), "a busy retry: {last:?}");
    assert!(
        last <= Duration::from_secs(5),
        "too rare to notice: {last:?}"
    );
    drop(held);
    settle(&mut host);
    assert_eq!(host.app.doc.topology.uploaded, 1);
    assert!(host.app.renderer.has_highlights());
}

/// GPU bytes of each hovered face's highlight.
fn highlight_sizes(host: &mut Headless, faces: &[(egui::Pos2, String)]) -> Vec<u64> {
    let away = beside(host);
    act(host, to(away));
    let bare = resident(host);
    let mut sizes = Vec::new();
    for (position, _) in faces {
        act(host, to(*position));
        assert!(host.app.renderer.has_highlights());
        sizes.push(resident(host) - bare);
    }
    act(host, to(away));
    sizes
}

#[test]
fn a_highlight_takes_the_room_of_the_one_it_replaces() {
    let mut host = with_block();
    let faces = faces(&host);
    let sizes = highlight_sizes(&mut host, &faces);
    // Two of the smallest faces: either highlight is admitted alone, not beside the other.
    let size = *sizes.iter().min().unwrap();
    let mut smallest = (0..faces.len()).filter(|face| sizes[*face] == size);
    let (first, second) = (smallest.next().unwrap(), smallest.next().unwrap());
    let bytes = resident(&host) + 2 * size - 1;
    gpu_limit(&mut host, bytes);
    step(&mut host, vec![]);
    settle(&mut host);
    for face in [first, second, first] {
        act(&mut host, to(faces[face].0));
        assert_eq!(hovered(&host), Some(faces[face].1.as_str()));
        assert!(
            host.app.renderer.has_highlights(),
            "{}",
            host.app.doc.status
        );
    }
}

#[test]
fn a_shown_highlight_holds_its_own_size_of_the_ledger() {
    let mut host = with_block();
    let faces = faces(&host);
    act(&mut host, to(faces[0].0));
    assert!(host.app.renderer.has_highlights());
    let bytes = highlight_bytes(&host);
    assert!(bytes > 0, "the highlight is not accounted for");
    assert!(bytes < 1 << 20, "{bytes} bytes for one face");
}

/// Replaces the preparation in flight with `result`, or with a worker that died.
fn deliver(host: &mut Headless, result: Option<Result<PreparedHighlights, String>>) {
    let topology = &mut host.app.doc.topology;
    let (sender, receiver) = mpsc::sync_channel(1);
    topology.changed();
    topology.dirty = false;
    if let Some(result) = result {
        let scene = host.app.doc.display.as_ref().unwrap().scene.identity();
        let sequence = topology.sequence;
        let delivery = Delivery {
            sequence,
            scene,
            result,
        };
        assert!(sender.send(delivery).is_ok());
    }
    topology.pending = Some(receiver);
}

#[test]
fn a_failed_or_lost_preparation_drops_only_the_highlight() {
    for result in [Some(Err("no such face".to_owned())), None] {
        let mut host = with_block();
        let faces = faces(&host);
        act(&mut host, to(faces[0].0));
        assert!(host.app.renderer.has_highlights());
        deliver(&mut host, result);
        let frames = settle(&mut host);
        assert!(host.app.viewport_ready(), "{:?}", host.app.viewport_failure);
        assert!(!host.app.renderer.has_highlights(), "a stale highlight");
        assert_eq!(drawn(&frames), 1, "{frames:?}");
        assert!(
            host.app.doc.status.starts_with("Highlight unavailable: "),
            "{}",
            host.app.doc.status
        );
        // The next target is prepared as usual.
        act(&mut host, to(faces[1].0));
        assert!(host.app.renderer.has_highlights());
    }
}

#[test]
fn a_highlight_the_renderer_refuses_is_dropped() {
    let mut host = with_block();
    let faces = faces(&host);
    act(&mut host, to(faces[0].0));
    // Prepared against another document's scene: the renderer must not draw it.
    let shown = host.app.doc.display.as_ref().unwrap().scene.clone();
    let foreign = SceneSnapshot::new(
        SceneIdentity {
            session: shown.identity().session + 1,
            ..shown.identity()
        },
        shown.bodies().to_vec(),
        onecad_scene::SceneLimits::default(),
    )
    .unwrap();
    let budget = host.app.renderer.preparation_budget();
    let prepared = PreparedHighlights::new(&foreign, &[], None, budget).unwrap();
    deliver(&mut host, Some(Ok(prepared)));
    settle(&mut host);
    assert!(host.app.viewport_ready(), "{:?}", host.app.viewport_failure);
    assert!(!host.app.renderer.has_highlights());
}
