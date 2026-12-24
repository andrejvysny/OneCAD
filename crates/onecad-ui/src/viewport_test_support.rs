//! Drives the real viewport over the no-op GPU with a known scene: which frames encoded a
//! CAD draw, what they drew and when the next frame is due.
use crate::{app::App, bridge::Display, headless_app_tests::Headless};
use onecad_core::document::record::{KnownOperation, Operation};
use onecad_interaction::{
    Action, PreviewStatus, ProfileSelection,
    selection_set::{SelectionItem, SelectionMode},
    sketch::{SketchAction, SketchPhase, SketchTool},
};
use onecad_render::{PreparationBudget, PreparedScene, RenderLimits, Renderer};
use onecad_scene::{
    BodyId, Camera, DVec2, DVec3, Projection, SceneBody, SceneIdentity, SceneLimits, SceneSnapshot,
};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// What one host frame did.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Frame {
    /// The CAD scene was encoded and submitted.
    pub drawn: bool,
    /// The renderer held a highlight when the frame ended.
    pub highlighted: bool,
    /// When egui wants the next frame; `Duration::MAX` when it is idle.
    pub delay: Duration,
}

pub(crate) fn step(host: &mut Headless, events: Vec<egui::Event>) -> Frame {
    let output = host.frame(events);
    Frame {
        // Set by the submission and taken by the fence at the start of the next frame.
        drawn: host.app.cad_needs_fence,
        highlighted: host.app.renderer.has_highlights(),
        delay: output.viewport_output[&egui::ViewportId::ROOT].repaint_delay,
    }
}

/// Frames until the host asks for no more; every one of them is returned.
pub(crate) fn settle(host: &mut Headless) -> Vec<Frame> {
    let mut frames = Vec::new();
    while frames.len() < 5000 {
        let frame = step(host, vec![]);
        frames.push(frame);
        if frame.delay == Duration::MAX && host.app.doc.topology.settled() {
            return frames;
        }
        // Workers deliver from other threads.
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!(
        "the viewport never went idle: {}, last {:?}",
        host.app.doc.status,
        frames.last()
    );
}

/// Input for one frame, then every follow-up frame until the host is idle.
pub(crate) fn act(host: &mut Headless, events: Vec<egui::Event>) -> Vec<Frame> {
    let mut frames = vec![step(host, events)];
    frames.extend(settle(host));
    frames
}

/// Follow-up frames until `done`.
pub(crate) fn wait(host: &mut Headless, what: &str, done: impl Fn(&App) -> bool) -> Vec<Frame> {
    let mut frames = Vec::new();
    while !done(&host.app) {
        assert!(frames.len() < 10_000, "no {what}: {}", host.app.doc.status);
        frames.push(step(host, vec![]));
        std::thread::sleep(Duration::from_millis(1));
    }
    frames
}

pub(crate) fn drawn(frames: &[Frame]) -> usize {
    frames.iter().filter(|frame| frame.drawn).count()
}

pub(crate) fn fillet_block() -> SceneBody {
    body(include_bytes!(
        "../../../fixtures/render/fillet-block/00000000-0000-0000-0000-00000000f101.mesh1"
    ))
}

pub(crate) fn body(mesh: &[u8]) -> SceneBody {
    SceneBody::new(BodyId::new(), 1, Arc::from(mesh), Default::default()).unwrap()
}

/// Adopts `bodies` as the next scene of the open document, prepared as capture does.
pub(crate) fn adopt(host: &mut Headless, bodies: Vec<SceneBody>) {
    let old = host.app.doc.display.clone().unwrap();
    let identity = SceneIdentity {
        scene: old.scene.identity().scene + 1,
        ..old.scene.identity()
    };
    let scene = Arc::new(SceneSnapshot::new(identity, bodies, SceneLimits::default()).unwrap());
    // The upload, not the preparation, meets this host's limits.
    let prepared = PreparedScene::new(&scene, PreparationBudget::cpu_validation()).unwrap();
    host.app.adopt_display(Arc::new(Display {
        epoch: old.epoch,
        projection: old.projection.clone(),
        assembly: old.assembly.clone(),
        context: old.context.clone(),
        scene,
        profiles: Vec::new(),
        profile_anchors: Vec::new(),
        profile_failures: Vec::new(),
        prepared: Mutex::new(Some(prepared)),
        records: Vec::new(),
        render_receipt: None,
        _lease: old._lease.clone(),
    }));
    host.app.doc.fit_pending = true;
}

/// The renderer shows the document's current scene.
pub(crate) fn current(app: &App) -> bool {
    let shown = app.doc.display.as_ref();
    app.renderer.scene_identity() == shown.map(|display| display.scene.identity())
}

/// GPU bytes the renderer holds now: scene, targets and environment.
pub(crate) fn resident(host: &Headless) -> u64 {
    host.app.display_ledger().resident
}

/// Starts over with a renderer bounded by `limits`; the shown scene is prepared for it again.
pub(crate) fn limit(host: &mut Headless, limits: RenderLimits) {
    let app = &mut host.app;
    let (device, queue) = (&app.gpu.device, &app.gpu.queue);
    let profile = app.renderer.profile();
    app.renderer = Renderer::with_profile(device, queue, [0, 0], limits, profile).unwrap();
    let display = app.doc.display.as_ref().unwrap();
    let budget = PreparationBudget::cpu_validation();
    let prepared = PreparedScene::new(&display.scene, budget).unwrap();
    *display.prepared.lock().unwrap() = Some(prepared);
    app.draw_dirty = true;
}

/// The host's own limits with another GPU allowance.
pub(crate) fn gpu_limit(host: &mut Headless, bytes: u64) {
    let limits = RenderLimits {
        max_gpu_bytes: bytes,
        ..host.app.display_budget.render_limits()
    };
    limit(host, limits);
}

/// A document showing the fillet block, idle.
pub(crate) fn with_block() -> Headless {
    let mut host = Headless::with_document();
    adopt(&mut host, vec![fillet_block()]);
    settle(&mut host);
    assert!(host.app.viewport_ready() && host.app.doc.view.is_some());
    host
}

pub(crate) fn viewport(host: &Headless) -> egui::Rect {
    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, host.size);
    crate::layout::chrome(screen, &host.app.ui).viewport
}

/// One pointer position on each face visible in the current view, with its face ID.
pub(crate) fn faces(host: &Headless) -> Vec<(egui::Pos2, String)> {
    let mut found: Vec<(egui::Pos2, String)> = Vec::new();
    for (position, topology) in samples(host) {
        if let Some(id) = topology
            && found.iter().all(|(_, known)| *known != id)
        {
            found.push((position, id));
        }
    }
    found
}

/// A position inside the viewport, beside the model.
pub(crate) fn beside(host: &Headless) -> egui::Pos2 {
    let mut samples = samples(host).into_iter();
    samples.find(|(_, topology)| topology.is_none()).unwrap().0
}

/// The middle of the viewport, clear of its floating chrome.
fn samples(host: &Headless) -> Vec<(egui::Pos2, Option<String>)> {
    let rect = viewport(host);
    let (view, scene) = (
        host.app.doc.view.unwrap(),
        &host.app.doc.display.as_ref().unwrap().scene,
    );
    let mut samples = Vec::new();
    for row in 0..48 {
        for column in 0..48 {
            let at = |step: i32| 0.2 + 0.6 * step as f32 / 47.0;
            let local = egui::vec2(rect.width() * at(column), rect.height() * at(row));
            let hit = onecad_scene::pick_with_tolerance(
                scene,
                &view,
                view.identity(),
                DVec2::new(f64::from(local.x), f64::from(local.y)),
                onecad_scene::PickPolicy::FacesAndEdges,
                crate::viewport_widgets::edge_tolerance(&host.ctx),
            )
            .unwrap();
            let face = match &hit {
                Some(hit) if hit.kind == onecad_scene::PickKind::Face => {
                    Some(hit.topology_id.to_owned())
                }
                Some(_) => continue,
                None => None,
            };
            samples.push((rect.min + local, face));
        }
    }
    samples
}

pub(crate) fn button(position: egui::Pos2, pressed: bool) -> egui::Event {
    egui::Event::PointerButton {
        pos: position,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    }
}

/// A line in model space, for screen positions on a handle's axis.
#[derive(Clone, Copy)]
pub(crate) struct Axis {
    pub base: DVec3,
    pub direction: DVec3,
}

impl Axis {
    pub(crate) fn at(self, host: &Headless, distance: f64) -> egui::Pos2 {
        let view = host.app.doc.view.unwrap();
        let point = self.base + self.direction * distance;
        crate::gizmo::project(&view, viewport(host), point).unwrap()
    }
}

fn sketch_point(host: &Headless, x: f64, y: f64) -> egui::Pos2 {
    let plane = host.app.doc.sketch.session.as_ref().unwrap().plane;
    let point = plane.to_world(onecad_core::math::Vec2::new(x, y).unwrap());
    let base = DVec3::new(point.x, point.y, point.z);
    let direction = DVec3::ZERO;
    Axis { base, direction }.at(host, 0.0)
}

fn click(host: &mut Headless, position: egui::Pos2) {
    act(host, vec![egui::Event::PointerMoved(position)]);
    act(host, vec![button(position, true)]);
    act(host, vec![button(position, false)]);
}

/// Draws a rectangle in a new sketch; the axis runs from its profile's centre along the
/// sketch normal.
fn rectangle(host: &mut Headless) -> Axis {
    host.app.new_sketch();
    wait(host, "a sketch", |app| {
        let session = app.doc.sketch.session.as_ref();
        session.is_some_and(|session| session.phase == SketchPhase::Active)
    });
    let plane = host.app.doc.sketch.session.as_ref().unwrap().plane;
    let vector = |v: onecad_core::math::Vec3| DVec3::new(v.x, v.y, v.z);
    host.app.doc.fit_pending = false;
    host.app.doc.camera = Camera {
        target: vector(plane.origin),
        offset: vector(plane.normal) * 160.0,
        projection: Projection::Orthographic,
        ..Default::default()
    };
    host.app
        .sketch_dispatch(SketchAction::SetTool(SketchTool::Rectangle));
    host.app.draw_dirty = true;
    step(host, vec![]);
    settle(host);
    for corner in [(0.0, 0.0), (60.0, 40.0)] {
        let position = sketch_point(host, corner.0, corner.1);
        click(host, position);
    }
    wait(host, "a rectangle", |app| {
        app.doc.sketch.session.as_ref().is_some_and(|session| {
            session.phase == SketchPhase::Active && session.authoritative.entities().len() >= 8
        })
    });
    host.app.sketch_dispatch(SketchAction::Finish);
    wait(host, "a profile", |app| {
        let display = app.doc.display.as_ref();
        !app.sketch_active() && display.is_some_and(|display| !display.profiles.is_empty())
    });
    let display = host.app.doc.display.as_ref().unwrap();
    let profile = &display.profiles[0];
    Axis {
        base: profile.centroid(),
        direction: vector(profile.plane().normal).normalize(),
    }
}

/// An Extrude tool on a new rectangle, before any distance is typed.
pub(crate) fn extruding() -> (Headless, Axis) {
    let mut host = Headless::with_document();
    let axis = rectangle(&mut host);
    host.app.doc.camera = Camera {
        target: axis.base,
        offset: DVec3::new(70.0, -110.0, 90.0),
        ..Default::default()
    };
    host.app.draw_dirty = true;
    step(&mut host, vec![]);
    settle(&mut host);
    let display = host.app.doc.display.clone().unwrap();
    host.app
        .dispatch(Action::SelectProfile(Box::new(ProfileSelection {
            profile: display.profiles[0].reference.clone(),
            context: crate::sketch_services::document_context(&display),
            capture: host.app.doc.view.unwrap().identity(),
        })));
    host.app.dispatch(Action::BeginExtrude {
        record_id: onecad_core::ids::RecordId::new(),
        gesture: 1,
        step_index: display.projection.applied_ops as u32,
    });
    (host, axis)
}

/// A document with one extruded block, idle.
pub(crate) fn extruded() -> Headless {
    let (mut host, _) = extruding();
    host.app.dispatch(Action::DraftChanged("12".into()));
    wait(&mut host, "a preview", preview_ready);
    host.app.dispatch(Action::Confirm);
    wait(&mut host, "a block", |app| {
        app.doc.interaction.tool.is_none()
            && !app.busy()
            && current(app)
            && !app.doc.display.as_ref().unwrap().scene.bodies().is_empty()
    });
    settle(&mut host);
    host
}

/// A Move/Rotate tool on a new block, previewed and idle, and the screen position of its
/// gizmo's ball.
pub(crate) fn moving() -> (Headless, egui::Pos2) {
    let mut host = extruded();
    let block = host.app.doc.display.as_ref().unwrap().scene.bodies()[0].body_id();
    let selected = SelectionItem::Body(block);
    crate::item_selection::apply(&mut host.app, SelectionMode::Replace, vec![selected]);
    host.app.begin_transform();
    wait(&mut host, "a placement", preview_ready);
    settle(&mut host);
    let ball = gizmo_ball(&host);
    (host, ball)
}

/// Where the open Move/Rotate gizmo shows its ball.
pub(crate) fn gizmo_ball(host: &Headless) -> egui::Pos2 {
    let view = host.app.doc.view.unwrap();
    let triad = crate::transform_ui::triad(&host.app).unwrap();
    crate::gizmo::project(&view, viewport(host), triad.center).unwrap()
}

/// The translation the open Move/Rotate tool holds.
pub(crate) fn translation(host: &Headless) -> [f64; 3] {
    let tool = host.app.doc.interaction.tool.as_ref().unwrap();
    let Operation::Known(KnownOperation::TransformBody(params)) = tool.effective_op() else {
        panic!("no Move/Rotate tool")
    };
    params.translate.map(|value| value.value)
}

pub(crate) fn preview_ready(app: &App) -> bool {
    let tool = app.doc.interaction.tool.as_ref();
    tool.is_some_and(|tool| tool.preview == PreviewStatus::Ready)
        && app.renderer.preview_identity().is_some()
}
