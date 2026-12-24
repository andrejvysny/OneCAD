//! The long lists of the real application: history, explorer and sketch constraints.
use super::{MIN_ROWS, testing};
use crate::{
    bridge::Display, component_instances::InstanceView, headless_app_tests::Headless,
    ui_state::InspectorTab,
};
use egui::accesskit::{Action, ActionRequest, Node, NodeId, Role, TreeId};
use onecad_app::dto::*;
use onecad_core::{
    ids::*,
    math::Vec2 as Point,
    sketch::{Constraint, Sketch, SketchEntity, WorldPlane},
};
use onecad_scene::{SceneIdentity, SceneLimits, SceneSnapshot};
use std::{collections::BTreeMap, sync::Arc};

const ROWS: usize = 300;
/// Rows of one list that fit its viewport and margins, with both ends and the pinned rows.
const FEW: usize = 45;

fn feature(index: usize) -> FeatureDto {
    let (op_type, kind) = [
        ("Sketch", FeatureKind::Sketch),
        ("Extrude", FeatureKind::Extrude),
        ("Fillet", FeatureKind::Fillet),
    ][index % 3];
    let failed = index % 50 == 10;
    FeatureDto {
        id: RecordId::new().to_string(),
        kind,
        op_type: op_type.into(),
        label: format!("{op_type} {index}"),
        value_text: format!("{index}.0 mm"),
        primary_value: None,
        primary_value_kind: None,
        primary_expr: None,
        status: if failed {
            FeatureStatus::NeedsRepair
        } else {
            FeatureStatus::Ok
        },
        status_message: failed.then(|| "The edge no longer exists after the last change".into()),
        diagnostics: Vec::new(),
        suppressed: false,
    }
}

fn body(index: usize) -> (String, BodyDto) {
    let id = BodyId::new().to_string();
    let body = BodyDto {
        id: id.clone(),
        created_by: RecordId::new().to_string(),
        name: format!("Body {index}"),
        visible: true,
        health: Default::default(),
        color: None,
        face_colors: Default::default(),
    };
    (id, body)
}

fn sketch(index: usize) -> (String, SketchDto) {
    let id = SketchId::new().to_string();
    let sketch = SketchDto {
        id: id.clone(),
        name: format!("Profile {index}"),
        visible: true,
        dof: Some(index as u32 % 5),
        status: Some(SketchStatus::Under),
        solve_geometry_token: None,
        geometry_token: format!("token {index}"),
        host_face: None,
    };
    (id, sketch)
}

/// The open document, displayed with `rows` features, bodies and sketches.
fn with_rows(rows: usize) -> Headless {
    let mut host = Headless::with_document();
    host.ctx.enable_accesskit();
    let old = host.app.doc.display.clone().unwrap();
    let identity = SceneIdentity {
        scene: old.scene.identity().scene + 1,
        ..old.scene.identity()
    };
    let scene = SceneSnapshot::new(identity, Vec::new(), SceneLimits::default()).unwrap();
    let budget = host.app.renderer.preparation_budget();
    let prepared = onecad_render::PreparedScene::new(&scene, budget).unwrap();
    let mut projection = old.projection.clone();
    projection.features = (0..rows).map(feature).collect();
    projection.bodies = (0..rows).map(body).collect();
    projection.sketches = (0..rows).map(sketch).collect();
    projection.applied_ops = rows;
    projection.total_ops = rows;
    host.app.adopt_display(Arc::new(Display {
        epoch: old.epoch,
        projection,
        assembly: old.assembly.clone(),
        context: old.context.clone(),
        scene: Arc::new(scene),
        profiles: Vec::new(),
        profile_anchors: Vec::new(),
        profile_failures: Vec::new(),
        prepared: std::sync::Mutex::new(Some(prepared)),
        records: old.records.clone(),
        render_receipt: None,
        _lease: old._lease.clone(),
    }));
    host.until("the new scene", |app| {
        app.renderer.scene_identity() == Some(identity)
    });
    host.app.ui.explorer_open = true;
    host.app.ui.inspector_open = true;
    host.app.ui.inspector_tab = InspectorTab::History;
    settle(&mut host);
    host
}

/// Lets panels, scrolling and hover animations come to rest.
fn settle(host: &mut Headless) {
    for _ in 0..40 {
        host.frame(vec![]);
    }
}

type Nodes = BTreeMap<NodeId, Node>;

struct View {
    nodes: Nodes,
    shapes: Vec<egui::epaint::ClippedShape>,
}

fn view(host: &mut Headless, full: bool) -> View {
    testing::set_full(&host.ctx, full);
    host.frame(vec![]);
    let output = host.frame(vec![]);
    let nodes = output.platform_output.accesskit_update.unwrap().nodes;
    let shapes = output.shapes.into_iter().filter(|clipped| {
        let bounds = clipped.shape.visual_bounding_rect();
        bounds.is_positive() && bounds.intersects(clipped.clip_rect)
    });
    View {
        nodes: nodes.into_iter().collect(),
        shapes: shapes.collect(),
    }
}

/// The windowed list paints the same picture; what it leaves out is only a part of the tree.
fn assert_same_picture(host: &mut Headless) -> (View, View) {
    let full = view(host, true);
    let windowed = view(host, false);
    assert_eq!(windowed.shapes, full.shapes);
    for (id, node) in &windowed.nodes {
        let all = &full.nodes[id];
        assert_eq!(node.bounds(), all.bounds());
        assert_eq!(node.author_id(), all.author_id());
        assert_eq!((node.label(), node.role()), (all.label(), all.role()));
    }
    (windowed, full)
}

fn component(index: usize) -> InstanceView {
    let status = match index % 4 {
        0 => ComponentStatusDto::DefinitionMissing,
        1 => ComponentStatusDto::Detached,
        _ => ComponentStatusDto::Linked,
    };
    InstanceView {
        dto: ComponentInstanceDto {
            record_id: RecordId::new().to_string(),
            name: format!("Screw {index}"),
            component_id: "iso".into(),
            component_version: "1.0.0".into(),
            source_kind: "generator".into(),
            linked: status != ComponentStatusDto::Detached,
            designation: None,
            effective: BTreeMap::new(),
            defaults: BTreeMap::new(),
            overrides: Vec::new(),
            status,
        },
        component: None,
    }
}

/// A short document, displayed with `rows` placed components.
fn with_components(rows: usize) -> Headless {
    let mut host = with_rows(2);
    host.app
        .doc
        .instances
        .show_listing((0..rows).map(component).collect());
    settle(&mut host);
    host
}

fn count(nodes: &Nodes, matching: impl Fn(&Node) -> bool) -> usize {
    nodes.values().filter(|node| matching(node)).count()
}

fn labelled(prefix: &str) -> impl Fn(&Node) -> bool {
    move |node| {
        let text = node.label().or(node.value());
        text.is_some_and(|text| text.starts_with(prefix)) && node.role() != Role::Image
    }
}

fn history_row(node: &Node) -> bool {
    let id = node.author_id();
    id.is_some_and(|id| id.starts_with("onecad.history."))
}

fn centre(node: &Node) -> egui::Pos2 {
    let bounds = node.bounds().unwrap();
    egui::pos2(
        (bounds.x0 + bounds.x1) as f32 / 2.0,
        (bounds.y0 + bounds.y1) as f32 / 2.0,
    )
}

fn scroll(host: &mut Headless, at: egui::Pos2, points: f32) {
    host.frame(vec![egui::Event::PointerMoved(at)]);
    host.frame(vec![egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -points),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Unknown,
        modifiers: Default::default(),
    }]);
    settle(host);
}

fn click(host: &mut Headless, pos: egui::Pos2) {
    let button = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    host.frame(vec![egui::Event::PointerMoved(pos)]);
    host.frame(vec![button(true)]);
    host.frame(vec![button(false)]);
    host.frame(vec![egui::Event::PointerGone]);
    settle(host);
}

/// The row of feature `index` that is on screen.
fn on_screen<'a>(host: &Headless, nodes: &'a Nodes, index: usize) -> Option<&'a Node> {
    let id = crate::automation::history(index);
    let mut nodes = nodes.values();
    let node = nodes.find(|node| node.author_id() == Some(&*id))?;
    (100.0..host.size.y - 100.0)
        .contains(&centre(node).y)
        .then_some(node)
}

#[test]
fn history_and_explorer_lay_out_only_the_rows_near_their_viewport() {
    let mut host = with_rows(ROWS);
    for step in 0..4 {
        let (windowed, full) = assert_same_picture(&mut host);
        type Matching = Box<dyn Fn(&Node) -> bool>;
        let lists: [(&str, Matching); 3] = [
            ("features", Box::new(history_row)),
            ("bodies", Box::new(labelled("Body "))),
            ("sketches", Box::new(labelled("Profile "))),
        ];
        for (name, matching) in lists {
            assert!(count(&full.nodes, &matching) >= ROWS, "{name}");
            let near = count(&windowed.nodes, &matching);
            assert!((1..=2 * FEW).contains(&near), "{near} {name} at {step}");
        }
        testing::take_count(&host.ctx);
        host.frame(vec![]);
        let laid_out = testing::take_count(&host.ctx);
        assert!(laid_out <= 3 * FEW, "{laid_out} rows at {step}");
        let (left, right) = (egui::pos2(120.0, 400.0), host.size.x - 120.0);
        scroll(&mut host, left, 3777.0);
        scroll(&mut host, egui::pos2(right, 400.0), 3333.0);
    }
}

#[test]
fn a_selected_feature_keeps_its_row_wherever_the_list_is_scrolled() {
    let mut host = with_rows(ROWS);
    let list = egui::pos2(host.size.x - 120.0, 400.0);
    scroll(&mut host, list, 5000.0);
    let nodes = view(&mut host, false).nodes;
    let index = (0..ROWS).find(|index| on_screen(&host, &nodes, *index).is_some());
    let index = index.unwrap() + 4;
    assert!(index > 50, "{index}");
    let row = centre(on_screen(&host, &nodes, index).unwrap());
    click(&mut host, row);
    let selected = |host: &Headless| host.app.doc.selected_feature().map(|id| id.to_string());
    let display = host.app.doc.display.clone().unwrap();
    let id = &display.projection.features[index].id;
    assert_eq!(selected(&host).as_ref(), Some(id));
    assert_same_picture(&mut host);

    scroll(&mut host, list, -1.0e5);
    let (windowed, _) = assert_same_picture(&mut host);
    let name = crate::automation::history(index);
    let row = |node: &Node| node.author_id() == Some(&*name);
    assert_eq!(count(&windowed.nodes, row), 1);
    // Its caption is gone after another selection, and so is the caption's height.
    host.app.doc.selection.clear();
    let (windowed, _) = assert_same_picture(&mut host);
    assert_eq!(count(&windowed.nodes, row), 0);
}

/// VoiceOver walks the exported tree and activates what it finds there. It cannot scroll.
#[test]
fn assistive_technology_reaches_and_selects_a_feature_far_outside_the_viewport() {
    let mut host = with_rows(ROWS);
    let output = host.frame(vec![]);
    let nodes = output.platform_output.accesskit_update.unwrap().nodes;
    let nodes: Nodes = nodes.into_iter().collect();
    for matching in [labelled("Body "), labelled("Profile ")] {
        assert!(count(&nodes, matching) >= ROWS);
    }
    let index = ROWS / 2;
    let name = crate::automation::history(index);
    let row = nodes
        .iter()
        .find(|(_, node)| node.author_id() == Some(&*name));
    let (target_node, _) = row.expect("the row is exported");
    host.frame(vec![egui::Event::AccessKitActionRequest(ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node: *target_node,
        data: None,
    })]);
    let display = host.app.doc.display.clone().unwrap();
    let selected = host.app.doc.selected_feature().map(|id| id.to_string());
    assert_eq!(
        selected.as_ref(),
        Some(&display.projection.features[index].id)
    );
}

#[test]
fn an_open_context_menu_survives_its_row_scrolling_out_of_sight() {
    let mut host = with_rows(ROWS);
    let nodes = view(&mut host, false).nodes;
    let row = nodes.values().filter(|node| labelled("Body ")(node));
    let row = row.map(centre).find(|at| (200.0..400.0).contains(&at.y));
    let pos = row.unwrap();
    // The second click of the pair takes the body out of the selection again.
    click(&mut host, pos);
    assert_eq!(host.app.doc.selection.items().len(), 1);
    let modifiers = egui::Modifiers::COMMAND;
    host.frame(vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        host.frame(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers,
        }]);
    }
    assert_eq!(host.app.doc.selection.items().len(), 0);
    assert!(egui::Popup::is_any_open(&host.ctx));
    // Beside the menu, which would take the wheel itself.
    scroll(&mut host, pos - egui::vec2(0.0, 40.0), 3000.0);
    let nodes = view(&mut host, false).nodes;
    let top = nodes.values().filter(|node| labelled("Body ")(node));
    let top = top.map(|node| centre(node).y).fold(f32::INFINITY, f32::min);
    assert!(top < -1000.0, "the list did not scroll: {top}");
    assert!(egui::Popup::is_any_open(&host.ctx));
}

#[test]
fn short_lists_are_laid_out_in_full() {
    let mut host = with_rows(MIN_ROWS);
    testing::take_count(&host.ctx);
    let full = view(&mut host, true);
    let windowed = view(&mut host, false);
    assert_eq!(windowed.shapes, full.shapes);
    assert_eq!(windowed.nodes, full.nodes);
    assert_eq!(testing::take_count(&host.ctx), 0);
}

#[test]
fn the_component_list_lays_out_only_the_rows_near_its_viewport() {
    let mut host = with_components(ROWS);
    let row = labelled("Screw ");
    for step in 0..4 {
        let (windowed, full) = assert_same_picture(&mut host);
        assert!(count(&full.nodes, &row) >= ROWS);
        let near = count(&windowed.nodes, &row);
        assert!((1..=2 * FEW).contains(&near), "{near} rows at {step}");
        scroll(&mut host, egui::pos2(120.0, 400.0), 3777.0);
    }
    // A new listing is measured again, also with as many rows.
    host.app
        .doc
        .instances
        .show_listing((ROWS..2 * ROWS).map(component).collect());
    settle(&mut host);
    assert_same_picture(&mut host);
}

#[test]
fn a_selected_component_keeps_its_row() {
    let mut host = with_components(ROWS);
    let id = host.app.doc.instances.items()[ROWS / 2]
        .dto
        .record_id
        .clone();
    let name = format!("Screw {}", ROWS / 2);
    let row = |node: &Node| labelled(&name)(node);
    let before = count(&view(&mut host, false).nodes, row);
    assert_eq!(before, 0, "the row is on screen");
    crate::pill::select_feature(&mut host.app, id.parse().unwrap());
    let (windowed, _) = assert_same_picture(&mut host);
    assert!(count(&windowed.nodes, row) >= 1);
}

#[test]
fn a_short_component_list_is_laid_out_in_full() {
    let mut host = with_components(MIN_ROWS);
    testing::take_count(&host.ctx);
    let full = view(&mut host, true);
    let windowed = view(&mut host, false);
    assert!(count(&full.nodes, labelled("Screw ")) >= MIN_ROWS);
    assert_eq!(windowed.shapes, full.shapes);
    assert_eq!(windowed.nodes, full.nodes);
    assert_eq!(testing::take_count(&host.ctx), 0);
}

fn lines(id: SketchId, count: usize) -> Sketch {
    let mut sketch = Sketch::on_world_plane(id, "Lines", WorldPlane::XY);
    for index in 0..count {
        let y = index as f64;
        let ends = [(0.0, y), (10.0, y)].map(|(x, y)| {
            let point =
                SketchEntity::point(EntityId::new(), Point::new(x, y).unwrap(), false, false);
            let id = point.id();
            sketch.add_entity(point).unwrap();
            id
        });
        let line = SketchEntity::line(EntityId::new(), ends[0], ends[1], false);
        let id = ConstraintId::new();
        let line_id = line.id();
        sketch.add_entity(line).unwrap();
        let constraint = Constraint::Horizontal { id, line: line_id };
        sketch.add_constraint(constraint).unwrap();
    }
    sketch
}

#[test]
fn the_constraint_list_lays_out_only_the_rows_near_its_viewport() {
    let mut host = Headless::with_document();
    host.ctx.enable_accesskit();
    host.app.new_sketch_on_plane(WorldPlane::XY);
    host.until("an active sketch", |app| {
        let session = app.doc.sketch.session.as_ref();
        session
            .is_some_and(|session| session.phase == onecad_interaction::sketch::SketchPhase::Active)
    });
    let session = host.app.doc.sketch.session.as_mut().unwrap();
    session.authoritative = lines(session.authoritative.id, ROWS);
    host.app.ui.inspector_open = true;
    settle(&mut host);
    let remove = |node: &Node| node.label() == Some("Remove");
    let nodes = view(&mut host, true).nodes;
    let rows = nodes.values().filter(|node| remove(node)).map(centre);
    // The unscrolled list starts at its first row and is 220 points high.
    let first = rows.min_by(|a, b| a.y.total_cmp(&b.y)).unwrap();
    let inside = first + egui::vec2(0.0, 60.0);
    let mut top = f64::INFINITY;
    for step in 0..4 {
        let (windowed, full) = assert_same_picture(&mut host);
        let first = full.nodes.values().filter(|node| remove(node));
        let first = first.map(|node| node.bounds().unwrap().y0);
        let first = first.fold(f64::INFINITY, f64::min);
        assert!(first < top, "the list did not scroll before {step}");
        top = first;
        assert_eq!(count(&full.nodes, remove), ROWS);
        let near = count(&windowed.nodes, remove);
        assert!((5..=FEW).contains(&near), "{near} rows at {step}");
        scroll(&mut host, inside, [900.0, 2100.0, 1.0e5, 0.0][step]);
    }
}
