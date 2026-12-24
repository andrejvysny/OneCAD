//! Transient topology highlights never become persistent authoring references.
use crate::{app::App, bridge::Display};
use onecad_interaction::selection_set::SelectionItem;
use onecad_render::{HighlightKind, HighlightTarget, PreparedHighlights, RenderError};
use onecad_scene::{BodyId, DVec2, PickHit, SceneIdentity, SceneSnapshot, ViewSnapshot};
use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq)]
struct Target {
    scene: SceneIdentity,
    body_id: BodyId,
    mesh_revision: u64,
    kind: HighlightKind,
    topology_id: String,
}
impl Target {
    fn from_hit(hit: &PickHit<'_>) -> Self {
        Self {
            scene: hit.capture.scene,
            body_id: hit.body_id,
            mesh_revision: hit.mesh_revision,
            kind: hit.kind,
            topology_id: hit.topology_id.to_owned(),
        }
    }
    /// A selected face or edge drawn against `scene`; other kinds have no highlight.
    fn from_item(item: &SelectionItem, scene: &SceneSnapshot) -> Option<Self> {
        let (kind, topology) = match item {
            SelectionItem::Face(topology) => (HighlightKind::Face, topology),
            SelectionItem::Edge(topology) => (HighlightKind::Edge, topology),
            _ => return None,
        };
        let body = scene
            .bodies()
            .iter()
            .find(|body| body.body_id() == topology.body)?;
        (topology.scene == scene.identity()).then(|| Self {
            scene: topology.scene,
            body_id: topology.body,
            mesh_revision: body.mesh_revision(),
            kind,
            topology_id: crate::model_pick::label(&topology.id).to_owned(),
        })
    }
    fn borrowed(&self) -> HighlightTarget<'_> {
        HighlightTarget {
            scene: self.scene,
            body_id: self.body_id,
            mesh_revision: self.mesh_revision,
            kind: self.kind,
            topology_id: &self.topology_id,
        }
    }
}

/// An occurrence pick retains definition-local topology authority alongside its display target.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OccurrenceSelection {
    pub scene: SceneIdentity,
    pub display_body: BodyId,
    pub source_body: BodyId,
    pub path: onecad_scene::instances::OccurrencePath,
    pub topology_id: String,
    pub kind: HighlightKind,
}

/// Hover plus the highlight pipeline for the shared model selection.
#[derive(Default)]
pub struct Selection {
    hover: Option<Target>,
    pub(crate) occurrence: Option<OccurrenceSelection>,
    dirty: bool,
    sequence: u64,
    pending: Option<mpsc::Receiver<Delivery>>,
    /// Preparations of the current targets that could not be started, one after another.
    refusals: u32,
    /// Draw count of the last uploaded highlights (selection plus hover).
    #[cfg(test)]
    pub(crate) uploaded: usize,
    #[cfg(test)]
    pub(crate) hover_picks: u64,
}
struct Delivery {
    sequence: u64,
    scene: SceneIdentity,
    result: Result<PreparedHighlights, String>,
}
impl Selection {
    pub fn invalidate(&mut self, scene: SceneIdentity) {
        self.hover = self.hover.take().filter(|target| target.scene == scene);
        self.occurrence = self
            .occurrence
            .take()
            .filter(|selection| selection.scene == scene);
        self.changed();
    }
    pub(crate) fn changed(&mut self) {
        self.sequence = self.sequence.wrapping_add(1);
        self.dirty = true;
        self.refusals = 0;
    }
    pub fn invalidate_pending(&mut self) {
        self.hover = None;
        self.occurrence = None;
        self.changed();
        self.pending = None;
    }
    #[cfg(test)]
    pub(crate) fn settled(&self) -> bool {
        !self.dirty && self.pending.is_none()
    }
    fn accepts(&self, sequence: u64, scene: SceneIdentity, current: SceneIdentity) -> bool {
        self.sequence == sequence && scene == current
    }

    fn clear_hover(&mut self) -> bool {
        if self.hover.take().is_none() {
            return false;
        }
        self.changed();
        true
    }
}

impl OccurrenceSelection {
    pub(crate) fn from_hit(hit: &PickHit<'_>) -> Option<Self> {
        Some(Self {
            scene: hit.capture.scene,
            display_body: hit.body_id,
            source_body: hit.source_body_id,
            path: hit.occurrence_path?.clone(),
            topology_id: hit.topology_id.to_owned(),
            kind: hit.kind,
        })
    }
}

pub(crate) fn select_occurrence(app: &mut App, hit: &PickHit<'_>) {
    let Some(selection) = OccurrenceSelection::from_hit(hit) else {
        return;
    };
    crate::item_selection::clear(app);
    app.doc.topology.occurrence = Some(selection);
    app.doc.topology.changed();
    app.doc.status = "Occurrence selected; component modeling is unavailable here".into();
    app.draw_dirty = true;
}

pub(crate) fn clear_occurrence(app: &mut App) {
    if app.doc.topology.occurrence.take().is_some() {
        app.doc.topology.changed();
        app.draw_dirty = true;
    }
}

/// The next `upload` replaces the highlight and draws; called before it in the same frame.
pub(crate) fn clear_hover(app: &mut App) {
    app.doc.topology.clear_hover();
}

pub fn hover(
    app: &mut App,
    ui: &egui::Ui,
    rect: egui::Rect,
    view: &ViewSnapshot,
    display: &Display,
) {
    let pointer = ui.input(|input| input.pointer.hover_pos());
    let allowed = app.viewport_ready()
        && !app.doc.navigation.active(ui.input(|input| input.time))
        && app.doc.bridge.valid()
        && !sectioned(app)
        && !app.sketch_active()
        && !app.busy()
        && crate::model_pick::allowed(app)
        && !crate::viewport_widgets::owns_pointer(app, ui, rect);
    let target = pointer
        .filter(|point| allowed && crate::viewport_widgets::allows_pointer(ui, rect, *point))
        .and_then(|point| {
            let _timing = crate::performance::span(
                crate::performance::Stage::HoverPick,
                ui.ctx().cumulative_frame_nr(),
                [
                    view.identity().view,
                    app.doc.navigation.generation(),
                    display.scene.identity().scene,
                ],
            );
            #[cfg(test)]
            {
                app.doc.topology.hover_picks += 1;
            }
            let logical = point - rect.min;
            let hit = onecad_scene::pick_with_tolerance(
                &display.scene,
                view,
                view.identity(),
                DVec2::new(f64::from(logical.x), f64::from(logical.y)),
                crate::model_pick::policy(app),
                crate::viewport_widgets::edge_tolerance(ui.ctx()),
            )
            .ok()??;
            Some(Target::from_hit(&hit))
        });
    if target != app.doc.topology.hover {
        app.doc.topology.hover = target;
        app.doc.topology.changed();
        // The scene is drawn once, with the new highlight, when `upload` has it. One frame:
        // an immediate request would schedule two.
        ui.ctx().request_repaint_after(Duration::from_nanos(1));
    }
}

/// Whether the active document asks for a section, drawn yet or not.
pub fn sectioned(app: &App) -> bool {
    let section = app.doc.display_options.wanted().section;
    section[..3].iter().any(|value| *value != 0.0)
}

/// Brings the renderer's highlight up to the wanted targets: takes a finished preparation,
/// then starts the next one. What is shown stays until its successor is accepted. A highlight
/// is optional, so only a lost GPU device is an error; every other failure drops it.
pub fn upload(
    app: &mut App,
    scene: &Arc<SceneSnapshot>,
    ctx: &egui::Context,
) -> Result<(), String> {
    receive(app, scene.identity())?;
    if !app.doc.topology.dirty {
        return Ok(());
    }
    let targets = wanted(app, scene);
    if targets.is_empty() {
        app.doc.topology.dirty = false;
        return drop_highlights(app);
    }
    if app.doc.topology.pending.is_some() {
        return Ok(());
    }
    if let Err(error) = start_preparation(app, scene.clone(), targets, ctx.clone()) {
        // Nothing was started, so the set stays dirty and is asked for again.
        let refusals = app.doc.topology.refusals;
        if refusals == 0 {
            tracing::warn!(%error, "Highlight delayed");
        }
        app.doc.topology.refusals = refusals.saturating_add(1);
        ctx.request_repaint_after(crate::budget::retry_delay(refusals));
        return drop_highlights(app);
    }
    app.doc.topology.refusals = 0;
    Ok(())
}

/// Accepts a finished preparation if it still answers the current targets and scene.
fn receive(app: &mut App, scene: SceneIdentity) -> Result<(), String> {
    let Some(receiver) = &app.doc.topology.pending else {
        return Ok(());
    };
    let delivery = match receiver.try_recv() {
        Ok(delivery) => delivery,
        Err(mpsc::TryRecvError::Empty) => return Ok(()),
        Err(mpsc::TryRecvError::Disconnected) => {
            app.doc.topology.pending = None;
            return fail(app, "preparation worker stopped");
        }
    };
    app.doc.topology.pending = None;
    if !app
        .doc
        .topology
        .accepts(delivery.sequence, delivery.scene, scene)
    {
        return Ok(());
    }
    let prepared = match delivery.result {
        Ok(prepared) => prepared,
        Err(error) => return fail(app, &error),
    };
    #[cfg(test)]
    let count = prepared.len();
    match app.renderer.replace_highlights(prepared) {
        Ok(()) => {
            #[cfg(test)]
            {
                app.doc.topology.uploaded = count;
            }
            app.draw_dirty = true;
            Ok(())
        }
        Err(error @ RenderError::Device(_)) => Err(error.to_string()),
        Err(error) => fail(app, &error.to_string()),
    }
}

/// The same targets would fail again, so they are not retried until they change.
fn fail(app: &mut App, error: &str) -> Result<(), String> {
    app.doc.status = format!("Highlight unavailable: {error}");
    drop_highlights(app)
}

/// Removes what is highlighted, drawing again only if there was anything.
fn drop_highlights(app: &mut App) -> Result<(), String> {
    #[cfg(test)]
    {
        app.doc.topology.uploaded = 0;
    }
    if !app.renderer.has_highlights() {
        return Ok(());
    }
    app.renderer
        .clear_highlights()
        .map_err(|error| error.to_string())?;
    app.draw_dirty = true;
    Ok(())
}

/// Topology to highlight in one scene.
struct Targets {
    selected: Vec<Target>,
    hover: Option<Target>,
}
impl Targets {
    fn is_empty(&self) -> bool {
        self.selected.is_empty() && self.hover.is_none()
    }
}

/// The selection, the picked occurrence and the hovered topology.
fn wanted(app: &App, scene: &SceneSnapshot) -> Targets {
    let mut selected = highlighted(app, scene);
    if let Some(occurrence) = &app.doc.topology.occurrence
        && occurrence.scene == scene.identity()
        && let Some(body) = scene.bodies().iter().find(|body| {
            body.body_id() == occurrence.display_body
                && body.source_body_id() == occurrence.source_body
                && body.occurrence_path() == Some(&occurrence.path)
        })
    {
        selected.push(Target {
            scene: occurrence.scene,
            body_id: occurrence.display_body,
            mesh_revision: body.mesh_revision(),
            kind: occurrence.kind,
            topology_id: occurrence.topology_id.clone(),
        });
    }
    Targets {
        selected,
        hover: app.doc.topology.hover.clone(),
    }
}

/// Resolves `targets` on a worker; an error means that nothing was started.
fn start_preparation(
    app: &mut App,
    scene: Arc<SceneSnapshot>,
    targets: Targets,
    ctx: egui::Context,
) -> Result<(), String> {
    let lease = app.doc.bridge.shared.host_budget.reserve_kind(
        crate::budget::MAX_PREPARED_BYTES as usize,
        crate::budget::Kind::Highlight,
    )?;
    let source_lease = app
        .doc
        .display
        .as_ref()
        .filter(|display| display.scene.identity() == scene.identity())
        .map(|display| display._lease.clone())
        .ok_or("highlight scene has no retained source owner")?;
    let sequence = app.doc.topology.sequence;
    let budget = app
        .renderer
        .highlight_preparation_budget()
        .limit_cpu_prepared_bytes(crate::budget::MAX_PREPARED_BYTES);
    let (sender, receiver) = mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("viewport-highlights".into())
        .spawn(move || {
            let source = (scene, source_lease);
            let result = prepare(&source.0, &targets, budget, Arc::new(lease));
            let _ = sender.send(Delivery {
                sequence,
                scene: source.0.identity(),
                result,
            });
            ctx.request_repaint();
        })
        .map_err(|error| error.to_string())?;
    app.doc.topology.pending = Some(receiver);
    app.doc.topology.dirty = false;
    Ok(())
}

/// Admitted at the preparation bound, retained at the real size: a shown highlight is a few
/// kilobytes and must not keep previews and other documents out of the ledger.
fn prepare(
    scene: &SceneSnapshot,
    targets: &Targets,
    budget: onecad_render::PreparationBudget,
    lease: Arc<crate::budget::Lease>,
) -> Result<PreparedHighlights, String> {
    let selected: Vec<_> = targets.selected.iter().map(Target::borrowed).collect();
    let prepared = PreparedHighlights::new_retained(
        scene,
        &selected,
        targets.hover.as_ref().map(Target::borrowed),
        budget,
        Some(lease.clone()),
    )
    .map_err(|error| error.to_string())?;
    let bytes = prepared.cpu_bytes().map_err(|error| error.to_string())?;
    lease.shrink_to(usize::try_from(bytes).map_err(|error| error.to_string())?)?;
    Ok(prepared)
}

/// Staged operands while a tool feeds them, else the shared selection.
fn highlighted(app: &App, scene: &SceneSnapshot) -> Vec<Target> {
    let items: Vec<&SelectionItem> = match &app.doc.operand_staging {
        Some(staging) if crate::model_pick::staging(app) => staging
            .operands
            .stages()
            .iter()
            .flat_map(|stage| stage.items.iter())
            .collect(),
        _ => app.doc.selection.items().iter().collect(),
    };
    items
        .into_iter()
        .filter_map(|item| Target::from_item(item, scene))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use onecad_interaction::selection_set::{TopologyId, TopologyRef};
    use onecad_scene::{MeshLimits, SceneBody, SceneLimits};

    #[test]
    fn occurrence_selection_retains_source_path_and_drops_on_scene_change() {
        use onecad_scene::{
            Camera, CaptureIdentity, DVec3, ViewSnapshot, Viewport,
            instances::{OccurrenceKey, OccurrencePath},
        };
        let scene = SceneIdentity {
            session: 1,
            scene: 1,
        };
        let capture: CaptureIdentity = ViewSnapshot::new(
            scene,
            1,
            Camera::default(),
            Viewport {
                width: 800.0,
                height: 600.0,
                scale_factor: 1.0,
            },
        )
        .unwrap()
        .identity();
        let path = OccurrencePath(vec![OccurrenceKey(7)]);
        let source = BodyId::new();
        let display = BodyId::new();
        let hit = PickHit {
            body_id: display,
            source_body_id: source,
            occurrence_path: Some(&path),
            mesh_revision: 3,
            capture,
            kind: HighlightKind::Face,
            topology_id: "el_face",
            ids_have_element_ids: true,
            world_position: DVec3::ZERO,
            normal: None,
            ray_distance: 1.0,
            depth: 1.0,
        };
        let picked = OccurrenceSelection::from_hit(&hit).unwrap();
        assert_eq!(
            (
                picked.display_body,
                picked.source_body,
                &picked.path,
                picked.topology_id.as_str()
            ),
            (display, source, &path, "el_face")
        );
        let mut selection = Selection {
            occurrence: Some(picked),
            ..Default::default()
        };
        selection.invalidate(SceneIdentity { scene: 2, ..scene });
        assert!(selection.occurrence.is_none());
    }

    #[test]
    fn replacement_scene_discards_hover_topology() {
        let scene = SceneIdentity {
            session: 1,
            scene: 1,
        };
        let mut selection = Selection {
            hover: Some(Target {
                scene,
                body_id: BodyId::new(),
                mesh_revision: 7,
                kind: HighlightKind::Face,
                topology_id: "f:1".into(),
            }),
            ..Default::default()
        };
        selection.invalidate(SceneIdentity { scene: 2, ..scene });
        assert!(selection.hover.is_none());
        assert!(selection.dirty);
    }

    #[test]
    fn clearing_transient_hover_invalidates_it_once_without_repeated_highlight_work() {
        let mut selection = Selection {
            hover: Some(Target {
                scene: SceneIdentity {
                    session: 1,
                    scene: 1,
                },
                body_id: BodyId::new(),
                mesh_revision: 7,
                kind: HighlightKind::Face,
                topology_id: "f:1".into(),
            }),
            ..Default::default()
        };
        assert!(selection.clear_hover());
        assert!(selection.hover.is_none());
        assert_eq!(selection.sequence, 1);
        assert!(!selection.clear_hover());
        assert_eq!(
            selection.sequence, 1,
            "continuous navigation must not churn highlight work"
        );
    }

    #[test]
    fn every_selected_face_and_edge_of_the_current_scene_is_highlighted() {
        let body = SceneBody::new(
            BodyId::new(),
            4,
            Arc::from(&include_bytes!("../../../fixtures/render/edge-policy/box.mesh1")[..]),
            MeshLimits::default(),
        )
        .unwrap();
        let id = body.body_id();
        let identity = SceneIdentity {
            session: 1,
            scene: 3,
        };
        let scene = SceneSnapshot::new(identity, vec![body], SceneLimits::default()).unwrap();
        let topology = |scene, raw: &str| TopologyRef {
            scene,
            body: id,
            id: TopologyId::Snapshot(onecad_core::ids::TopoKey::new(raw)),
        };
        let stale = SceneIdentity {
            scene: 2,
            ..identity
        };
        let items = [
            SelectionItem::Face(topology(identity, "f:1")),
            SelectionItem::Face(topology(identity, "f:2")),
            SelectionItem::Edge(topology(identity, "e:3")),
            SelectionItem::Body(id),
            SelectionItem::Face(topology(stale, "f:4")),
        ];
        let targets: Vec<_> = items
            .iter()
            .filter_map(|item| Target::from_item(item, &scene))
            .collect();
        let labels: Vec<_> = targets
            .iter()
            .map(|t| (t.kind, t.topology_id.as_str(), t.mesh_revision))
            .collect();
        assert_eq!(
            labels,
            [
                (HighlightKind::Face, "f:1", 4),
                (HighlightKind::Face, "f:2", 4),
                (HighlightKind::Edge, "e:3", 4)
            ]
        );
    }
    #[test]
    fn old_highlights_rejected_after_selection_scene_or_session_change() {
        let scene = SceneIdentity {
            session: 1,
            scene: 1,
        };
        let mut selection = Selection::default();
        let sequence = selection.sequence;
        assert!(selection.accepts(sequence, scene, scene));
        selection.changed();
        assert!(!selection.accepts(sequence, scene, scene));
        assert!(!selection.accepts(
            selection.sequence,
            scene,
            SceneIdentity { scene: 2, ..scene }
        ));
        assert!(!selection.accepts(
            selection.sequence,
            scene,
            SceneIdentity {
                session: 2,
                ..scene
            }
        ));
    }
}

#[cfg(all(test, feature = "desktop"))]
#[path = "viewport_highlight_tests.rs"]
mod highlight_tests;
