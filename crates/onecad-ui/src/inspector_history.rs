//! Inspector History tab (README 07a): feature rows, rollback marker and the info box.
use crate::{
    app::App,
    bridge::Display,
    inspector::list_window::{ListWindow, Listing},
};
use egui::{Margin, RichText, Ui};
use onecad_app::dto::{FeatureDto, FeatureStatus};
use onecad_core::document::record::{KnownOperation, Operation};
use onecad_interaction::Action;
use onecad_widgets::components::lists::{HistoryRow, HistoryState, RollbackMarker, SectionLabel};

pub fn feature_icon(op_type: &str) -> &'static str {
    crate::tool_registry::operation_icon(op_type)
}

pub fn history(app: &mut App, ui: &mut Ui) {
    let Some(display) = app.doc.display.clone() else {
        ui.label("Opening document…");
        return;
    };
    let count = display.projection.features.len();
    ui.add(SectionLabel::new(&format!("{count} FEATURES")));
    let cursor = display.projection.applied_ops.min(count);
    egui::ScrollArea::vertical()
        .id_salt("inspector-history")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let listing = Listing::new(&display, "");
            let mut window = ListWindow::begin(ui, "inspector-history-rows", &listing, count);
            let pinned = Pinned::of(app, &display);
            for (index, feature) in display.projection.features.iter().enumerate() {
                if index == cursor {
                    ui.add_enabled(false, RollbackMarker::new());
                }
                window.row(ui, pinned.contains(index, feature), |ui| {
                    feature_row(app, ui, &display, index, feature);
                });
            }
            window.finish(ui);
            if cursor == count {
                ui.add_enabled(false, RollbackMarker::new());
            }
            ui.add_space(12.0);
            info_box(app, ui);
        });
}

/// Rows that show more than the document: the selection's caption and button, a running
/// edit, and the repair whose hint follows the viewport selection.
struct Pinned {
    selected: Option<String>,
    edited: Option<String>,
    repair: Option<usize>,
}

impl Pinned {
    fn of(app: &App, display: &Display) -> Self {
        let tool = app.doc.interaction.tool.as_ref();
        let features = &display.projection.features;
        Self {
            selected: app.doc.selected_feature().map(|id| id.to_string()),
            edited: tool
                .filter(|tool| tool.editing_existing)
                .map(|tool| tool.tag.record_id.to_string()),
            repair: features
                .iter()
                .position(|feature| feature.status == FeatureStatus::NeedsRepair),
        }
    }

    fn contains(&self, index: usize, feature: &FeatureDto) -> bool {
        self.selected.as_ref() == Some(&feature.id)
            || self.edited.as_ref() == Some(&feature.id)
            || self.repair == Some(index)
    }
}

fn feature_row(app: &mut App, ui: &mut Ui, display: &Display, index: usize, feature: &FeatureDto) {
    let selectable =
        app.viewport_ready() && app.doc.bridge.valid() && !app.busy() && !app.sketch_active();
    let state = row_state(app, feature, index >= display.projection.applied_ops);
    let row = HistoryRow::new(index + 1, feature_icon(&feature.op_type), &feature.label)
        .meta(Some(&feature.value_text))
        .state(state);
    let response = row.show(ui, None).response;
    crate::automation::name(ui.ctx(), response.id, &crate::automation::history(index));
    if (response.clicked() || response.double_clicked())
        && selectable
        && let Ok(id) = feature.id.parse()
    {
        crate::pill::select_feature(app, id);
        app.ui.inspector_open = true;
        if response.double_clicked() {
            edit_selected_feature(app);
        }
    }
    if app
        .doc
        .selected_feature()
        .is_some_and(|id| id.to_string() == feature.id)
    {
        ui.label(caption(&feature.op_type, &feature.value_text));
        edit_button(app, ui);
    }
    crate::input_repair_ui::button(app, ui, display, index, feature);
    crate::feature_card::history_editor(app, ui, &feature.id);
    if let Some(message) = crate::reason_text::feature_status(feature) {
        ui.colored_label(app.theme.traffic_close, message);
    } else if let Some(message) = crate::reason_text::feature_advisory(feature) {
        ui.colored_label(app.theme.warn, message);
    }
}

pub(crate) fn edit_selected_feature(app: &mut App) {
    if !app.viewport_ready() || !app.doc.bridge.valid() || app.busy() || app.sketch_active() {
        return;
    }
    let Some(record) = app.doc.selected_feature().and_then(|id| {
        app.doc
            .display
            .as_ref()?
            .records
            .iter()
            .find(|record| record.record_id == id)
            .cloned()
    }) else {
        return;
    };
    if let Operation::Known(KnownOperation::Sketch(params)) = &record.op {
        app.edit_sketch(params.sketch);
        return;
    }
    let Some(context) = app.doc.interaction.context.clone() else {
        return;
    };
    if !crate::modeling_ui::editable(&record.op) {
        return;
    }
    app.ui.inspector_open = true;
    app.ui.inspector_tab = crate::ui_state::InspectorTab::History;
    app.doc.gesture += 1;
    app.dispatch(Action::BeginOperationEdit {
        record: Box::new(record),
        gesture: app.doc.gesture,
        context,
    });
}

/// Omits the separator when the feature has no value text.
fn caption(op_type: &str, value_text: &str) -> String {
    if value_text.is_empty() {
        op_type.to_owned()
    } else {
        format!("{op_type} · {value_text}")
    }
}

pub(crate) fn edit_button(app: &mut App, ui: &mut Ui) {
    if app.doc.selected_feature().is_none()
        || app.doc.interaction.tool.is_some()
        || app.sketch_active()
    {
        return;
    }
    let editable = app.doc.selected_feature().is_some_and(|id| {
        app.doc
            .display
            .as_ref()
            .and_then(|display| display.records.iter().find(|record| record.record_id == id))
            .is_some_and(|record| {
                matches!(record.op, Operation::Known(KnownOperation::Sketch(_)))
                    || crate::modeling_ui::editable(&record.op)
            })
    }) && app.viewport_ready()
        && app.doc.bridge.valid()
        && !app.busy();
    if ui
        .add(
            onecad_widgets::components::button::Button::new("Edit feature")
                .kind(onecad_widgets::components::button::ButtonKind::Secondary)
                .enabled(editable),
        )
        .clicked()
    {
        edit_selected_feature(app);
    }
}

fn info_box(app: &App, ui: &mut Ui) {
    let text = "Changes regenerate everything below. Features that can no longer resolve are flagged here, not deleted.";
    egui::Frame::new()
        .fill(app.theme.well)
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(text).size(12.0).color(app.theme.ink4));
        });
}

fn row_state(app: &App, feature: &FeatureDto, rolled_back: bool) -> HistoryState {
    let selected = app
        .doc
        .selected_feature()
        .as_ref()
        .map(|id| id.to_string())
        .as_deref()
        == Some(feature.id.as_str());
    history_state(feature.status, feature.suppressed, rolled_back, selected)
}

fn history_state(
    status: FeatureStatus,
    suppressed: bool,
    rolled_back: bool,
    selected: bool,
) -> HistoryState {
    if rolled_back {
        HistoryState::RolledBack
    } else if suppressed {
        HistoryState::Suppressed
    } else if matches!(status, FeatureStatus::Error | FeatureStatus::NeedsRepair) {
        HistoryState::Failed
    } else if selected {
        HistoryState::Selected
    } else {
        HistoryState::Default
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_drops_separator_without_value() {
        assert_eq!(caption("Sketch", ""), "Sketch");
        assert_eq!(caption("Extrude", "10 mm"), "Extrude · 10 mm");
    }

    #[test]
    fn history_uses_authoritative_status_and_cursor() {
        assert_eq!(
            history_state(FeatureStatus::Ok, false, false, false),
            HistoryState::Default
        );
        assert_eq!(
            history_state(FeatureStatus::Ok, false, false, true),
            HistoryState::Selected
        );
        for status in [FeatureStatus::Error, FeatureStatus::NeedsRepair] {
            assert_eq!(
                history_state(status, false, false, true),
                HistoryState::Failed
            );
        }
        assert_eq!(
            history_state(FeatureStatus::Dirty, true, false, true),
            HistoryState::Suppressed
        );
        assert_eq!(
            history_state(FeatureStatus::Error, true, true, true),
            HistoryState::RolledBack
        );
    }
}
