//! Text owns editing shortcuts; model history is only used without text focus.
use crate::{app::App, bridge::Command, document_flow::Request, menu};

pub(crate) mod ordered;
mod overlay;
mod tool_keys;

pub(crate) fn overlay_owns_keyboard(app: &App, ctx: &egui::Context) -> bool {
    app.input_routing.overlay_blocks(ctx.cumulative_pass_nr())
        || modal(app, ctx).is_some()
        || ui_owns_keyboard(&app.ui, app.doc.sketch_entry.open, ctx)
}

/// The dialog or editor over the document that owns raw keys and menu actions alike.
fn modal(app: &App, ctx: &egui::Context) -> Option<overlay::Owner> {
    let document = app.doc.documents.confirm.is_some()
        || app.doc.items.blocks()
        || crate::constraint_authoring::editor_open(ctx)
        || crate::sketch_numeric::editor_open(ctx);
    if document {
        Some(overlay::Owner::Document)
    } else {
        component_dialog(app)
    }
}

/// The top component dialog, in the reverse of the order `App::ui` draws them.
fn component_dialog(app: &App) -> Option<overlay::Owner> {
    if app.doc.instances.confirm_detach.is_some() {
        Some(overlay::Owner::Detach)
    } else if app.doc.instances.review.is_some() {
        Some(overlay::Owner::Review)
    } else if crate::component_wizard::modal_open(app) {
        Some(overlay::Owner::Wizard)
    } else {
        None
    }
}

pub(crate) fn component_dialog_open(app: &App) -> bool {
    component_dialog(app).is_some()
}

pub(crate) fn ui_owns_keyboard(
    ui: &crate::ui_state::UiState,
    entry_open: bool,
    ctx: &egui::Context,
) -> bool {
    overlay::owner(ui, entry_open, None, egui::Popup::is_any_open(ctx)).is_some()
}

pub(crate) fn navigation_blocked(app: &App, ctx: &egui::Context) -> bool {
    overlay::navigation_blocked(
        &app.ui,
        app.doc.sketch_entry.open,
        modal(app, ctx),
        egui::Popup::is_any_open(ctx),
    )
}

#[derive(Default)]
pub(crate) struct RoutingState {
    pass: u64,
    retained: usize,
    overlay_blocked: bool,
}

impl RoutingState {
    fn overlay_blocks(&self, pass: u64) -> bool {
        self.pass == pass && self.overlay_blocked
    }
}

fn route_events(
    state: &mut RoutingState,
    pass: u64,
    raw: &mut egui::RawInput,
    fresh: impl FnOnce(&mut egui::RawInput),
) {
    // Logic-only eframe ticks prepend input that egui has not consumed yet.
    // Keep that prefix for text widgets without dispatching its CAD actions again.
    let retained = if state.pass == pass {
        state.retained.min(raw.events.len())
    } else {
        0
    };
    let events = raw.events.split_off(retained);
    let mut prefix = std::mem::replace(&mut raw.events, events);
    fresh(raw);
    prefix.append(&mut raw.events);
    raw.events = prefix;
    state.pass = pass;
    state.retained = raw.events.len();
}

fn history_shortcut(event: &egui::Event, text: bool, focused: bool) -> Option<Command> {
    match event {
        egui::Event::Key {
            key: egui::Key::Z,
            pressed: true,
            modifiers,
            ..
        } if modifiers.command && !text && focused => Some(if modifiers.shift {
            Command::Redo
        } else {
            Command::Undo
        }),
        _ => None,
    }
}

pub fn route(app: &mut App, ctx: &egui::Context, raw: &mut egui::RawInput) {
    let mut state = std::mem::take(&mut app.input_routing);
    let pass = ctx.cumulative_pass_nr();
    let owned =
        modal(app, ctx).is_some() || ui_owns_keyboard(&app.ui, app.doc.sketch_entry.open, ctx);
    state.overlay_blocked = owned || state.overlay_blocks(pass);
    route_events(&mut state, pass, raw, |raw| route_fresh(app, ctx, raw));
    app.input_routing = state;
}

/// Fences the previous frame's CAD submission and its sampling by the host's UI pass; call
/// only after the host submitted that pass.
pub(crate) fn fence_previous_frame(app: &mut App, ctx: &egui::Context) {
    let correlation = ctx.cumulative_frame_nr().saturating_sub(1);
    let sampled = app.sampled && app.viewport_ready();
    let mut cad = false;
    if app.sampled && app.viewport_ready() {
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = done.clone();
        app.gpu.queue.on_submitted_work_done(move || {
            finished.store(true, std::sync::atomic::Ordering::Release);
            crate::performance::record(
                crate::performance::Stage::GpuSamplingComplete,
                correlation,
                [0; 3],
            );
        });
        app.sampling_done = done;
        app.sampled = false;
    }
    if app.cad_needs_fence && app.viewport_ready() {
        // No wake on completion: it is only noticed by polling the device, and everything that
        // waits for it (`render`, a retired preview, memory pressure) polls until it is over.
        if let Err(error) = app.renderer.after_submit(move || {
            crate::performance::record(
                crate::performance::Stage::GpuCadComplete,
                correlation,
                [0; 3],
            );
        }) {
            app.fail_viewport(error.to_string());
        } else {
            cad = true;
        }
        app.cad_needs_fence = false;
    }
    if sampled || cad {
        crate::performance::record(
            crate::performance::Stage::CadFenceRegistered,
            correlation,
            [u64::from(sampled), u64::from(cad), 0],
        );
    }
}

fn route_fresh(app: &mut App, ctx: &egui::Context, raw: &mut egui::RawInput) {
    app.poll_device_failure();
    app.sync_document_state();
    app.sync_extension_menu();
    crate::input_trace::input(app, ctx, raw);
    crate::native_extensions::route_shortcut(app, ctx, raw);
    crate::sketch_gestures::route_raw(app, ctx, raw);
    // The switcher runs later, in event order; its abandoning Escape must not
    // first cancel the shown document's chain.
    // route_raw cancels the capture on this same Escape, so sample it first.
    let chain_capture_was_active = crate::sketch_creation::chain_input::pointer_owned(ctx);
    let primitive_escape = match crate::tab_switcher::without_own_escape(app, &raw.events) {
        Some(events) => {
            let unowned = egui::RawInput {
                events,
                ..raw.clone()
            };
            crate::sketch_creation::chain_input::route_raw(app, ctx, &unowned);
            crate::sketch_creation::primitive_drag::route_raw(app, ctx, &unowned)
        }
        None => {
            crate::sketch_creation::chain_input::route_raw(app, ctx, raw);
            crate::sketch_creation::primitive_drag::route_raw(app, ctx, raw)
        }
    };
    fence_previous_frame(app, ctx);
    let modal = modal(app, ctx);
    let popup = egui::Popup::is_any_open(ctx);
    let owner = overlay::owner(&app.ui, app.doc.sketch_entry.open, modal, popup);
    // The in-app File menu is itself a popup: enable its rows as if it were closed.
    let menu_owner = if cfg!(feature = "desktop") {
        owner
    } else {
        overlay::owner(&app.ui, app.doc.sketch_entry.open, modal, false)
    };
    if let Some(menu) = &app.menu {
        let text = text_owns_keyboard(ctx);
        menu.set_history_enabled(
            text || menu_owner.is_none() && history_available(app, false),
            text || menu_owner.is_none() && history_available(app, true),
        );
        menu.set_document_enabled(
            menu_owner.is_none() && crate::bars::replacement_allowed(app),
            menu_owner.is_none() && crate::bars::insert_allowed(app),
            menu_owner.is_none() && crate::bars::save_allowed(app),
            menu_owner.is_none() && crate::bars::export_allowed(app),
        );
        if let Ok(recents) = app.doc.bridge.shared.recents.lock() {
            let names: Vec<String> = recents.iter().map(|recent| recent.name.clone()).collect();
            menu.set_recents(&names);
        }
    }
    let actions = app.menu.as_ref().map_or_else(Vec::new, |menu| menu.drain());
    menu::remove_duplicate_events(&actions, &mut raw.events);
    let text = text_owns_keyboard(ctx);
    let composition = app.composing
        || raw
            .events
            .iter()
            .any(|event| matches!(event, egui::Event::Ime(_)));
    if let Some(owner) = owner {
        for action in actions {
            if app.doc.bridge.shared.input_trace.enabled() {
                crate::input_trace::app(
                    app,
                    "menu.route",
                    serde_json::json!({"action": format!("{action:?}"), "text_focus": text, "focused": raw.focused, "overlay": true, "allowed": overlay::text_menu(action, text, raw.focused)}),
                );
            }
            if overlay::text_menu(action, text, raw.focused) {
                route_menu(app, ctx, &mut raw.events, action, text);
            }
        }
        let switched = ordered::route(app, raw, false, text, composition);
        protect_composition(&mut app.composing, raw, text);
        // `owner` was the previous document's; the new one starts undisturbed.
        if !switched {
            overlay::dismiss(&mut app.ui, &mut app.doc.sketch_entry, owner, raw, text);
        }
        return;
    }
    for action in actions {
        if app.doc.bridge.shared.input_trace.enabled() {
            crate::input_trace::app(
                app,
                "menu.route",
                serde_json::json!({"action": format!("{action:?}"), "text_focus": text, "focused": raw.focused, "overlay": false}),
            );
        }
        route_menu(app, ctx, &mut raw.events, action, text);
    }
    // Native menu actions arrive on their own queue, unordered against raw
    // events, so they go first; raw shortcuts and tab switches then apply in
    // event order, each to the document active at its position.
    ordered::route(app, raw, true, text, composition);
    protect_composition(&mut app.composing, raw, text);
    crate::parameter_drag::route_escape(app, raw, composition);
    if app.doc.documents.confirm.is_some() {
        return;
    }
    // Home and Settings own the keyboard: Delete, Esc, Enter and tool keys must not
    // act on the document hidden behind them (or steal a key being recorded).
    if app.ui.start_open {
        return;
    }
    if !text && raw.focused && !composition && app.sketch_active() && app.viewport_ready() {
        sketch_arc_keys(app, ctx, &mut raw.events);
    }
    if !text && !composition && raw.focused && crate::sketch_numeric::route(app, ctx, raw) {
        return;
    }
    if raw.focused && !composition {
        crate::editor_facade::keys(app, raw, text);
        crate::placement_gesture::keys(app, raw, text);
        crate::component_wizard::pick::keys(app, raw);
    }
    tool_keys::route(app, ctx, raw, text, composition);
    if !text && !composition && raw.focused && app.sketch_active() {
        let delete = raw.events.iter().any(|event| matches!(event,
            egui::Event::Key { key: egui::Key::Delete | egui::Key::Backspace, pressed: true, modifiers, .. }
                if !modifiers.command && !modifiers.alt && !modifiers.ctrl));
        if delete {
            crate::sketch_repair::delete_selected(app);
            raw.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Delete | egui::Key::Backspace,
                        ..
                    }
                )
            });
        }
    }
    if !text && !composition && raw.focused && !app.sketch_active() {
        let delete = raw.events.iter().any(|event| matches!(event,
            egui::Event::Key { key: egui::Key::Delete | egui::Key::Backspace, pressed: true, repeat: false, modifiers, .. }
            if modifiers.is_none()));
        if delete && let Some(target) = crate::document_items::selected(app) {
            crate::document_items::request(app, target);
            raw.events.retain(|event| {
                !matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::Delete | egui::Key::Backspace,
                        ..
                    }
                )
            });
        }
    }
    if !text && !composition && raw.focused && app.sketch_active() && app.viewport_ready() {
        let keys: Vec<_> = raw
            .events
            .iter()
            .filter_map(|event| match event {
                egui::Event::Key {
                    key,
                    pressed: true,
                    modifiers,
                    repeat: false,
                    ..
                } if !modifiers.command && matches!(key, egui::Key::Enter | egui::Key::Escape) => {
                    Some(*key)
                }
                _ => None,
            })
            .collect();
        raw.events.retain(|event| {
            !matches!(event, egui::Event::Key {
            key: egui::Key::Enter | egui::Key::Escape, pressed: true, modifiers, ..
        } if !modifiers.command)
        });
        for key in keys {
            if key == egui::Key::Escape && primitive_escape {
                continue;
            }
            if key == egui::Key::Escape
                && !chain_capture_was_active
                && !app
                    .doc
                    .sketch
                    .session
                    .as_ref()
                    .is_some_and(|session| session.draft.is_some())
                && crate::sketch_creation::discard_snap(ctx, app)
            {
                continue;
            }
            app.sketch_dispatch(if key == egui::Key::Enter {
                onecad_interaction::sketch::SketchAction::Enter
            } else {
                onecad_interaction::sketch::SketchAction::Escape
            });
        }
    }
    if !text
        && !composition
        && raw.focused
        && !app.sketch_active()
        && raw.events.iter().any(|event| {
            matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Escape,
                    pressed: true,
                    ..
                }
            )
        })
    {
        crate::pill::cancel_or_deselect(app);
    }
}

fn route_menu(
    app: &mut App,
    ctx: &egui::Context,
    events: &mut Vec<egui::Event>,
    action: menu::Action,
    text: bool,
) {
    // AppKit consumes menu key equivalents before winit, so the raw-chord check in
    // `sync_recording` never sees them; any menu command ends a shortcut recording.
    app.ui.settings.shortcuts.cancel();
    if text && route_text_menu(events, action) {
        return;
    }
    match action {
        menu::Action::Undo => submit_history(app, Command::Undo),
        menu::Action::Redo => submit_history(app, Command::Redo),
        menu::Action::New => app.document_request(Request::New),
        menu::Action::NewTab => app.open_home(),
        menu::Action::Open => app.document_request(Request::Open(None)),
        menu::Action::OpenRecent(index) => {
            let path = app
                .doc
                .bridge
                .shared
                .recents
                .lock()
                .ok()
                .and_then(|recents| {
                    recents
                        .get(usize::from(index))
                        .map(|recent| recent.path.clone())
                });
            if let Some(path) = path {
                app.document_request(Request::Open(Some(path.into())));
            }
        }
        menu::Action::CloseTab => app.request_close_tab(),
        menu::Action::SaveAll => app.save_all(),
        menu::Action::Import => app.document_request(Request::Import(None)),
        menu::Action::InsertStep => app.document_request(Request::InsertStep),
        menu::Action::Save => app.document_request(Request::Save { save_as: false }),
        menu::Action::SaveAs => app.document_request(Request::Save { save_as: true }),
        menu::Action::Export(format) => app.document_request(Request::Export(format)),
        #[cfg(not(feature = "desktop"))]
        menu::Action::ExportDocument => crate::touch_menu::send_copy(app),
        menu::Action::ExtensionCommand(token) => {
            if let Some(id) = app
                .menu
                .as_ref()
                .and_then(|menu| menu.extension_command(token))
            {
                app.run_extension_command(&id);
            }
        }
        menu::Action::Quit => app.close_prompt = true,
        menu::Action::Fit => app.doc.fit_pending = true,
        menu::Action::Home => {
            app.doc.camera = crate::camera_fov::default_camera(app.ui.camera_fov_degrees);
            app.doc.fit_pending = true;
        }
        menu::Action::Settings => open_settings(app),
        menu::Action::Appearance(choice) => set_appearance(app, ctx, choice),
        menu::Action::Paste if text => {
            #[cfg(all(target_os = "macos", feature = "desktop"))]
            if let Ok(text) =
                arboard::Clipboard::new().and_then(|mut clipboard| clipboard.get_text())
            {
                events.push(egui::Event::Paste(text));
            }
        }
        _ => {}
    }
}

/// Applies and persists an appearance choice; the menu and Settings page share it.
pub(crate) fn set_appearance(
    app: &mut App,
    ctx: &egui::Context,
    choice: crate::ui_state::Appearance,
) {
    app.ui.appearance = choice;
    crate::appearance::sync(app, ctx);
    if let Some(menu) = &app.menu {
        menu.set_appearance(choice);
    }
}

/// ⌘, / App menu › Settings…: Home on its Settings page.
pub(crate) fn open_settings(app: &mut App) {
    app.open_home();
    if app.ui.start_open {
        app.ui.start_page = crate::ui_state::StartPage::Settings;
    }
}

/// ⌘, with no Shift or Option; the native menu owns it on macOS.
fn settings_shortcut(key: egui::Key, modifiers: egui::Modifiers) -> bool {
    key == egui::Key::Comma && modifiers.command && !modifiers.shift && !modifiers.alt
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabShortcut {
    Close,
    Cycle(isize),
}

/// Cmd+W closes the active document's tab; Cmd+Shift+] / [ cycles open documents.
fn tab_shortcut(key: egui::Key, modifiers: egui::Modifiers) -> Option<TabShortcut> {
    if !modifiers.command || modifiers.alt {
        return None;
    }
    match key {
        egui::Key::W if !modifiers.shift => Some(TabShortcut::Close),
        // macOS reports Cmd+Shift+] as the shifted character, `}`.
        egui::Key::CloseBracket | egui::Key::CloseCurlyBracket if modifiers.shift => {
            Some(TabShortcut::Cycle(1))
        }
        egui::Key::OpenBracket | egui::Key::OpenCurlyBracket if modifiers.shift => {
            Some(TabShortcut::Cycle(-1))
        }
        _ => None,
    }
}

fn document_shortcut(key: egui::Key, modifiers: egui::Modifiers) -> Option<Request> {
    if !modifiers.command || modifiers.alt {
        return None;
    }
    match key {
        egui::Key::N if !modifiers.shift => Some(Request::New),
        egui::Key::O if !modifiers.shift => Some(Request::Open(None)),
        egui::Key::S => Some(Request::Save {
            save_as: modifiers.shift,
        }),
        _ => None,
    }
}

pub(crate) fn history_available(app: &App, redo: bool) -> bool {
    if app.busy() {
        return false;
    }
    if app.sketch_active() {
        return crate::sketch_ui::tools_enabled(app)
            && app.doc.sketch.session.as_ref().is_some_and(|session| {
                session.draft.is_some()
                    || session.history.as_ref().is_some_and(|history| {
                        if redo {
                            history.redo_depth > 0
                        } else {
                            history.undo_depth > 0
                        }
                    })
            });
    }
    if !redo && crate::assembly_controls::recovery_undo_available(app) {
        return true;
    }
    app.viewport_ready()
        && app.doc.bridge.valid()
        && !crate::viewport_selection::sectioned(app)
        && app.doc.display.as_ref().is_some_and(|display| {
            if redo {
                display.projection.redo_depth > 0
            } else {
                display.projection.undo_depth > 0
            }
        })
}

pub(crate) fn submit_history(app: &mut App, command: Command) {
    if app.sketch_active() {
        let direction = match command {
            Command::Undo => onecad_core::edit::HistoryDirection::Undo,
            Command::Redo => onecad_core::edit::HistoryDirection::Redo,
            _ => return,
        };
        app.sketch_dispatch(onecad_interaction::sketch::SketchAction::History(direction));
    } else {
        app.submit(command);
    }
}

fn route_text_menu(events: &mut Vec<egui::Event>, action: menu::Action) -> bool {
    match action {
        menu::Action::Undo | menu::Action::Redo => {
            menu::push_command(events, egui::Key::Z, action == menu::Action::Redo);
        }
        menu::Action::Cut => events.push(egui::Event::Cut),
        menu::Action::Copy => events.push(egui::Event::Copy),
        menu::Action::SelectAll => menu::push_command(events, egui::Key::A, false),
        _ => return false,
    }
    true
}

/// All native editors use egui text state, independent of their widget IDs.
pub(crate) fn text_owns_keyboard(ctx: &egui::Context) -> bool {
    ctx.text_edit_focused()
}

pub(crate) fn protect_composition(composing: &mut bool, raw: &mut egui::RawInput, text: bool) {
    let mut protected = *composing || !raw.focused;
    for event in &raw.events {
        match event {
            egui::Event::Ime(egui::ImeEvent::Preedit { text, .. }) => {
                *composing = !text.is_empty();
                protected = true;
            }
            egui::Event::Ime(egui::ImeEvent::Commit(_)) => {
                *composing = false;
                protected = true;
            }
            #[allow(deprecated)]
            egui::Event::Ime(egui::ImeEvent::Disabled) => {
                protected = true;
                *composing = false;
            }
            _ => {}
        }
    }
    if !text || !raw.focused {
        *composing = false;
    }
    if protected {
        raw.events.retain(|event| {
            !matches!(
                event,
                egui::Event::Key {
                    key: egui::Key::Enter | egui::Key::Escape,
                    pressed: true,
                    ..
                }
            )
        });
    }
}

#[cfg(test)]
mod overlay_tests;
#[cfg(test)]
mod tests;

fn arc_key(event: &egui::Event, arc: Option<egui::Key>) -> Option<bool> {
    match event {
        egui::Event::Key {
            key,
            pressed: true,
            repeat: false,
            modifiers,
            ..
        } if Some(*key) == arc
            && !modifiers.command
            && !modifiers.ctrl
            && !modifiers.alt
            && !modifiers.mac_cmd =>
        {
            Some(modifiers.shift)
        }
        _ => None,
    }
}

fn sketch_arc_keys(app: &mut App, ctx: &egui::Context, events: &mut Vec<egui::Event>) {
    let arc = crate::tool_registry::effective_key(
        &app.ui.shortcut_overrides,
        crate::tool_registry::ToolId::Arc,
        crate::shortcut_prefs::KeyContext::Sketch,
    );
    events.retain(|event| {
        let Some(three_point) = arc_key(event, arc) else {
            return true;
        };
        if !three_point
            && let Some(session) = app
                .doc
                .sketch
                .session
                .as_ref()
                .filter(|session| session.can_tangent_arc())
        {
            let key = session.key.clone();
            let enabled = !session
                .draft
                .as_ref()
                .is_some_and(|draft| draft.tangent_arc);
            app.sketch_dispatch(onecad_interaction::sketch::SketchAction::SetTangentArc {
                key,
                enabled,
            });
        } else {
            app.ui.arc_three_point = three_point;
            crate::pill::activate(app, ctx, crate::tool_registry::ToolId::Arc);
        }
        false
    });
}

#[cfg(test)]
mod arc_key_tests {
    use super::*;
    fn key(modifiers: egui::Modifiers, repeat: bool) -> egui::Event {
        key_of(egui::Key::A, modifiers, repeat)
    }
    fn key_of(key: egui::Key, modifiers: egui::Modifiers, repeat: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        }
    }
    #[test]
    fn arc_keys_keep_modifiers_and_repeat_distinct() {
        let a = Some(egui::Key::A);
        assert_eq!(arc_key(&key(egui::Modifiers::NONE, false), a), Some(false));
        assert_eq!(arc_key(&key(egui::Modifiers::SHIFT, false), a), Some(true));
        for modifiers in [
            egui::Modifiers::ALT,
            egui::Modifiers::CTRL,
            egui::Modifiers::COMMAND,
            egui::Modifiers::MAC_CMD,
        ] {
            assert_eq!(arc_key(&key(modifiers, false), a), None);
        }
        assert_eq!(arc_key(&key(egui::Modifiers::NONE, true), a), None);
    }

    #[test]
    fn arc_follows_remap_and_unbound_arc_matches_nothing() {
        let n = egui::Modifiers::NONE;
        let q = Some(egui::Key::Q);
        assert_eq!(arc_key(&key_of(egui::Key::Q, n, false), q), Some(false));
        assert_eq!(
            arc_key(&key_of(egui::Key::Q, egui::Modifiers::SHIFT, false), q),
            Some(true)
        );
        assert_eq!(arc_key(&key(n, false), q), None);
        assert_eq!(arc_key(&key(n, false), None), None);
    }
}

#[cfg(test)]
mod tab_shortcut_tests {
    use super::*;

    fn command(shift: bool) -> egui::Modifiers {
        egui::Modifiers {
            command: true,
            mac_cmd: true,
            shift,
            ..Default::default()
        }
    }

    #[test]
    fn tab_shortcuts_match_what_macos_reports() {
        assert_eq!(
            tab_shortcut(egui::Key::W, command(false)),
            Some(TabShortcut::Close)
        );
        assert_eq!(tab_shortcut(egui::Key::W, command(true)), None);
        for (key, step) in [
            (egui::Key::CloseCurlyBracket, 1),
            (egui::Key::CloseBracket, 1),
            (egui::Key::OpenCurlyBracket, -1),
            (egui::Key::OpenBracket, -1),
        ] {
            assert_eq!(
                tab_shortcut(key, command(true)),
                Some(TabShortcut::Cycle(step))
            );
        }
        assert_eq!(tab_shortcut(egui::Key::W, egui::Modifiers::NONE), None);
    }
}
