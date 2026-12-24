//! Explorer: panel toggle, workspace selector and the Bodies / Sketches / Datums tree.
use crate::{
    app::App,
    bridge::Display,
    inspector::list_window::{ListWindow, Listing},
    layout::Chrome,
};
use egui::{Context, Margin, Order, Sense, Ui};
use onecad_widgets::{
    components::{
        inputs::SearchField,
        lists::{RowState, SectionLabel, TreeRow},
        shell::{FloatingPanel, PanelToggle, Side, WorkspaceSelector},
        tooltip::Tip,
    },
    frame,
    metrics::{Elevation, RADIUS_XL},
    theme::look,
};

fn matches(filter: &str, name: &str) -> bool {
    filter.is_empty() || name.to_lowercase().contains(&filter.to_lowercase())
}

pub fn show(app: &mut App, ctx: &Context, chrome: &Chrome) {
    if !app.ui.explorer_open {
        toggle(app, ctx, chrome);
    }
    let rect = chrome.explorer;
    let open = app.ui.explorer_open;
    FloatingPanel::new(egui::Id::unique("explorer"), Side::Left)
        .open(open)
        .rect(rect)
        .show(ctx, |ui| {
            egui::Frame::new()
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_min_size(ui.available_size());
                    header(app, ui);
                    ui.add_space(10.0);
                    crate::editor_facade::mode_switch(&mut app.ui.editor_facade, ui);
                    if app.ui.editor_facade.library_mode {
                        crate::editor_facade::library_list(app, ui);
                    } else {
                        tree(app, ui);
                    }
                    crate::editor_facade::footer(app, ui, rect);
                });
        });
}

fn toggle(app: &mut App, ctx: &Context, chrome: &Chrome) {
    let tip = Tip::new("Explorer").shortcut(Some("⌘1"));
    let l = look(ctx);
    let chip =
        frame::surface(&l.theme, l.dark, RADIUS_XL, Elevation::Pill).inner_margin(Margin::same(3));
    // The collapsed toggle lands exactly where the open header draws it, using both
    // measurements from earlier frames; the layout rect is only the first-frame fallback.
    let measured = ctx.data(|data| {
        Some((
            data.get_temp::<egui::Pos2>(open_toggle_id())?,
            data.get_temp::<egui::Vec2>(chip_inset_id())?,
        ))
    });
    let origin = measured.map_or(chrome.explorer_toggle.min, |(toggle, inset)| toggle - inset);
    frame::floating(egui::Id::unique("explorer-toggle"), origin, Order::Middle).show(ctx, |ui| {
        let chip_origin = ui.max_rect().min;
        chip.show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.horizontal(|ui| {
                let button = PanelToggle::new(Side::Left)
                    .icon("layers")
                    .compact(true)
                    .tip(tip);
                let toggle_resp = ui.add(button);
                let inset = toggle_resp.rect.min - chip_origin;
                ctx.data_mut(|data| data.insert_temp(chip_inset_id(), inset));
                if toggle_resp.clicked() {
                    app.ui.explorer_open = !app.ui.explorer_open;
                }
                if app.ui.start_open {
                    return;
                }
                let (line, _) = ui.allocate_exact_size(egui::vec2(1.0, 18.0), Sense::hover());
                ui.painter().rect_filled(line, 0.0, l.theme.border_strong);
                let selector = WorkspaceSelector::new(app.ui.workbench.label(), "body")
                    .compact(true)
                    .open(app.ui.workspace_menu_open);
                let response = ui.add(selector);
                let bounds = toggle_resp.rect.union(response.rect);
                crate::workspace_ui::workspace_menu(app, ctx, &response, bounds);
            });
        });
    });
}

fn open_toggle_id() -> egui::Id {
    egui::Id::unique("explorer-open-toggle")
}

fn chip_inset_id() -> egui::Id {
    egui::Id::unique("explorer-chip-toggle-inset")
}

fn header(app: &mut App, ui: &mut Ui) {
    let ctx = ui.ctx().clone();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let toggle = PanelToggle::new(Side::Left)
            .icon("layers")
            .open(true)
            .compact(true)
            .tip(Tip::new("Hide explorer").shortcut(Some("⌘1")));
        let toggle_resp = ui.add(toggle);
        // Closing slides the panel away; only the settled open position is a valid target.
        if app.ui.explorer_open {
            ctx.data_mut(|data| data.insert_temp(open_toggle_id(), toggle_resp.rect.min));
        }
        if toggle_resp.clicked() {
            app.ui.explorer_open = false;
        }
        if !app.ui.start_open {
            let selector = WorkspaceSelector::new(app.ui.workbench.label(), "body")
                .open(app.ui.workspace_menu_open);
            let response = ui.add(selector);
            let bounds = toggle_resp.rect.union(response.rect);
            crate::workspace_ui::workspace_menu(app, &ctx, &response, bounds);
        }
    });
}

fn tree(app: &mut App, ui: &mut Ui) {
    ui.spacing_mut().item_spacing.y = 0.0;
    let width = ui.available_width() - 4.0;
    ui.add(
        SearchField::new("explorer-filter", &mut app.ui.explorer_filter)
            .placeholder("Filter")
            .width(width),
    );
    if let Some(error) = &app.doc.display_error {
        ui.label("Geometry unavailable");
        ui.label(error);
    }
    let Some(display) = app.doc.display.clone() else {
        if app.doc.display_error.is_none() {
            ui.label("Opening document…");
        }
        return;
    };
    let filter = app.ui.explorer_filter.clone();
    let scroll_h = (ui.available_height() - 36.0).max(0.0);
    egui::ScrollArea::vertical()
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let listing = Listing::new(&display, &filter);
            ui.add(SectionLabel::new("BODIES"));
            body_rows(app, ui, &display, &listing, &filter);
            ui.add(SectionLabel::new("SKETCHES"));
            sketch_rows(app, ui, &display, &listing, &filter);
            crate::component_instances::section(app, ui, &filter);
            ui.add(SectionLabel::new("DATUMS"));
            datum_rows(app, ui, &display, &listing, &filter);
        });
}

fn body_rows(app: &mut App, ui: &mut Ui, display: &Display, listing: &Listing, filter: &str) {
    let bodies = display.projection.bodies.values();
    let bodies: Vec<_> = bodies.filter(|body| matches(filter, &body.name)).collect();
    let mut window = ListWindow::begin(ui, "explorer-body-rows", listing, bodies.len());
    for body in bodies {
        let id = body.id.parse().ok();
        let selected = id.is_some_and(|id| row_selected(app, id));
        window.row(ui, selected, |ui| body_row(app, ui, id, &body.name));
    }
    window.finish(ui);
}

fn sketch_rows(app: &mut App, ui: &mut Ui, display: &Display, listing: &Listing, filter: &str) {
    let sketches = display.projection.sketches.values();
    let sketches: Vec<_> = sketches.filter(|s| matches(filter, &s.name)).collect();
    let mut window = ListWindow::begin(ui, "explorer-sketch-rows", listing, sketches.len());
    let selected = app.doc.selected_sketch().map(|id| id.to_string());
    let session = app.doc.sketch.session.as_ref();
    let edited = session.map(|session| session.authoritative.id.to_string());
    for sketch in sketches {
        // The edited sketch also lists its geometry, which the display does not cover.
        let pinned = [&selected, &edited].map(|id| id.as_ref() == Some(&sketch.id));
        window.row(ui, pinned.contains(&true), |ui| sketch_row(app, ui, sketch));
    }
    window.finish(ui);
}

fn datum_rows(app: &mut App, ui: &mut Ui, display: &Display, listing: &Listing, filter: &str) {
    let datums = display.projection.datums.values();
    let datums: Vec<_> = datums
        .filter(|datum| matches(filter, &datum.name))
        .collect();
    let mut window = ListWindow::begin(ui, "explorer-datum-rows", listing, datums.len());
    for datum in datums {
        window.row(ui, false, |ui| datum_row(app, ui, datum));
    }
    window.finish(ui);
}

fn datum_row(app: &mut App, ui: &mut Ui, datum: &onecad_app::dto::DatumDto) {
    let enabled = datum.resolved_valid
        && app.viewport_ready()
        && app.doc.bridge.valid()
        && !app.busy()
        && !app.sketch_active();
    let response = ui.add(TreeRow::new("datum", &datum.name).enabled(enabled));
    if response.double_clicked()
        && enabled
        && let Ok(id) = datum.id.parse()
    {
        app.new_sketch_on_datum(id);
    }
    response.on_hover_text(if datum.resolved_valid {
        "Double-click to create a sketch on this datum"
    } else {
        "Datum frame is unresolved"
    });
}

fn body_row(app: &mut App, ui: &mut Ui, id: Option<onecad_core::ids::BodyId>, name: &str) {
    let state = if app.sketch_active() {
        RowState::Reference
    } else if id.is_some_and(|id| row_selected(app, id)) {
        RowState::Selected
    } else {
        RowState::Normal
    };
    let enabled = app.viewport_ready() && app.doc.bridge.valid() && !app.busy();
    let row = TreeRow::new("body", name).state(state).enabled(enabled);
    let response = ui.add(row);
    let mode = crate::model_pick::row_mode(ui, &response);
    if response.clicked() || response.secondary_clicked() {
        if let Some(id) = id
            && crate::extrude_ui::select_target(app, id)
        {
            return;
        }
        if let Some(id) = id {
            crate::item_selection::body(app, id, mode);
        }
    }
    if let Some(id) = id {
        response.context_menu(|ui| delete_menu(app, ui, onecad_app::api::DeleteTarget::Body(id)));
    }
}

/// The row of a body in the shared selection, a staged operand, or Extrude's target.
fn row_selected(app: &App, id: onecad_core::ids::BodyId) -> bool {
    let item = onecad_interaction::selection_set::SelectionItem::Body(id);
    let staged = app.doc.operand_staging.as_ref().is_some_and(|staging| {
        crate::model_pick::staging(app)
            && staging
                .operands
                .stages()
                .iter()
                .any(|stage| stage.items.contains(&item))
    });
    staged
        || app.doc.selection.contains(&item)
        || crate::item_selection::whole_body_selected(app, id)
}

fn sketch_row(app: &mut App, ui: &mut Ui, sketch: &onecad_app::dto::SketchDto) {
    let editing = app
        .doc
        .sketch
        .session
        .as_ref()
        .is_some_and(|s| s.authoritative.id.to_string() == sketch.id)
        && app.sketch_active();
    let can_edit =
        app.viewport_ready() && app.doc.bridge.valid() && !app.busy() && !app.sketch_active();
    let meta = sketch.dof.map(|dof| format!("{dof} DOF"));
    let row = TreeRow::new("sketch", &sketch.name)
        .meta(meta.as_deref())
        .state(if editing {
            RowState::Editing
        } else if app
            .doc
            .selected_sketch()
            .is_some_and(|id| id.to_string() == sketch.id)
        {
            RowState::Selected
        } else {
            RowState::Normal
        })
        .enabled(can_edit || editing);
    let response = ui.add(row);
    if (response.clicked() || response.double_clicked() || response.secondary_clicked())
        && can_edit
        && let Ok(id) = sketch.id.parse()
    {
        crate::item_selection::sketch(app, id);
        if response.double_clicked() {
            app.edit_sketch(id);
        }
    }
    if let Ok(id) = sketch.id.parse() {
        response.context_menu(|ui| {
            if ui
                .add_enabled(can_edit, egui::Button::new("Edit sketch"))
                .clicked()
            {
                app.edit_sketch(id);
                ui.close();
            }
            delete_menu(app, ui, onecad_app::api::DeleteTarget::Sketch(id));
        });
    }
    if editing {
        sketch_children(app, ui);
    }
}

fn delete_menu(app: &mut App, ui: &mut Ui, target: onecad_app::api::DeleteTarget) {
    let reason = crate::document_items::unavailable(app);
    let response = ui.add_enabled(
        reason.is_none(),
        egui::Button::new("Delete").shortcut_text("Delete / Backspace"),
    );
    if response.clicked() {
        crate::document_items::request(app, target);
        ui.close();
    }
    if let Some(reason) = reason {
        response.on_disabled_hover_text(reason);
    }
}

/// Counts from the live sketch session; no extra queries.
fn sketch_children(app: &App, ui: &mut Ui) {
    use onecad_core::sketch::SketchEntity;
    let Some(session) = app.doc.sketch.session.as_ref() else {
        return;
    };
    let (mut lines, mut circles, mut arcs) = (0usize, 0usize, 0usize);
    for entity in session.authoritative.entities() {
        match entity {
            SketchEntity::Line { .. } => lines += 1,
            SketchEntity::Circle { .. } => circles += 1,
            SketchEntity::Arc { .. } => arcs += 1,
            _ => {}
        }
    }
    let constraints = session.authoritative.constraints().len();
    let plural = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let rows = [
        ("line", plural(lines, "line"), lines),
        ("circle", plural(circles, "circle"), circles),
        ("arc", plural(arcs, "arc"), arcs),
        ("coincident", plural(constraints, "constraint"), constraints),
    ];
    for (icon, label, count) in rows {
        if count > 0 {
            ui.add(TreeRow::new(icon, &label).child(true));
        }
    }
}

pub(crate) fn selected_sketch_edit_button(app: &mut App, ui: &mut Ui) {
    if app.sketch_active() || app.doc.interaction.tool.is_some() {
        return;
    }
    let Some(sketch) = app.doc.selected_sketch().and_then(|id| {
        app.doc
            .display
            .as_ref()?
            .projection
            .sketches
            .values()
            .find(|sketch| sketch.id == id.to_string())
            .cloned()
    }) else {
        return;
    };
    let can_edit = app.viewport_ready() && app.doc.bridge.valid() && !app.busy();
    if ui
        .add(
            onecad_widgets::components::button::Button::new("Edit sketch")
                .kind(onecad_widgets::components::button::ButtonKind::Secondary)
                .enabled(can_edit),
        )
        .clicked()
        && let Ok(id) = sketch.id.parse()
    {
        app.edit_sketch(id);
    }
}
