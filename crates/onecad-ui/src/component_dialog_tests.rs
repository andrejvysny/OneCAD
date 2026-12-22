//! The Create Component wizard, the update review and the detach confirmation own the
//! keyboard: nothing typed at them reaches the model beneath.
use crate::{
    app::App,
    component_instances,
    component_wizard::{self, Phase, WizardState},
    headless_app_tests::Headless,
    input::overlay_owns_keyboard,
};
use onecad_core::ids::BodyId;
use onecad_interaction::{
    selection_set::SelectionItem,
    sketch::{SketchAction, SketchPhase},
};

#[derive(Clone, Copy, Debug)]
enum Kind {
    Wizard,
    Review,
    Detach,
}

const KINDS: [Kind; 3] = [Kind::Wizard, Kind::Review, Kind::Detach];

fn key(key: egui::Key, modifiers: egui::Modifiers) -> Vec<egui::Event> {
    [true, false]
        .map(|pressed| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        })
        .to_vec()
}

fn plain(name: egui::Key) -> Vec<egui::Event> {
    key(name, egui::Modifiers::NONE)
}

fn settle(host: &mut Headless) {
    for _ in 0..5 {
        host.frame(vec![]);
    }
}

/// A document with one selected sketch, so Undo, Delete and Escape all have a target.
fn host() -> Headless {
    let mut host = Headless::with_document();
    host.app
        .new_sketch_on_plane(onecad_core::sketch::WorldPlane::XY);
    host.until("the open sketch", |app| {
        let session = app.doc.sketch.session.as_ref();
        session.is_some_and(|session| session.phase == SketchPhase::Active)
    });
    host.app.sketch_dispatch(SketchAction::Finish);
    host.until("the finished sketch", |app| {
        !app.sketch_active() && !app.busy()
    });
    settle(&mut host);
    let display = host.app.doc.display.as_ref().unwrap();
    let sketch = display.projection.sketches.keys().next().unwrap().parse();
    crate::item_selection::sketch(&mut host.app, sketch.unwrap());
    settle(&mut host);
    host
}

fn open(app: &mut App, kind: Kind) {
    let scope = component_instances::scope(app).unwrap();
    match kind {
        Kind::Wizard => {
            app.doc.wizard = Some(WizardState::new(scope, BodyId::new(), "Plate".into()));
        }
        Kind::Review => {
            app.doc.instances.review = Some(Default::default());
        }
        Kind::Detach => app.doc.instances.confirm_detach = Some("missing".into()),
    }
}

fn is_open(app: &App, kind: Kind) -> bool {
    match kind {
        Kind::Wizard => app.doc.wizard.is_some(),
        Kind::Review => app.doc.instances.review.is_some(),
        Kind::Detach => app.doc.instances.confirm_detach.is_some(),
    }
}

/// Everything a leaked key would change.
#[derive(Debug, PartialEq)]
struct Model {
    revision: u64,
    generation: u64,
    history: (usize, usize),
    selection: Vec<SelectionItem>,
    status: String,
    tool: bool,
    sketching: bool,
    deleting: bool,
}

fn model(app: &App) -> Model {
    let display = app.doc.display.as_ref().unwrap();
    Model {
        revision: app.doc.document_state.as_ref().unwrap().revision,
        generation: display.assembly.persisted_generation,
        history: (display.projection.undo_depth, display.projection.redo_depth),
        selection: app.doc.selection.items().to_vec(),
        status: app.doc.status.clone(),
        tool: app.doc.interaction.tool.is_some() || app.doc.sketch_entry.open,
        sketching: app.sketch_active(),
        deleting: app.doc.items.blocks(),
    }
}

#[test]
fn each_component_dialog_owns_the_keyboard() {
    let mut host = host();
    assert!(!overlay_owns_keyboard(&host.app, &host.ctx));
    for kind in KINDS {
        open(&mut host.app, kind);
        assert!(overlay_owns_keyboard(&host.app, &host.ctx), "{kind:?}");
        settle(&mut host);
        host.frame(plain(egui::Key::Escape));
        assert!(!is_open(&host.app, kind), "{kind:?}");
        settle(&mut host);
        assert!(!overlay_owns_keyboard(&host.app, &host.ctx), "{kind:?}");
    }
}

#[test]
fn model_keys_stay_in_the_component_dialogs() {
    let mut host = host();
    let command = egui::Modifiers {
        command: true,
        ..Default::default()
    };
    for kind in KINDS {
        let before = model(&host.app);
        assert_eq!(before.selection.len(), 1);
        for events in [
            key(egui::Key::Z, command),
            key(egui::Key::S, command),
            plain(egui::Key::Delete),
            plain(egui::Key::Backspace),
            plain(egui::Key::S),
            plain(egui::Key::E),
            plain(egui::Key::Enter),
        ] {
            // Enter may answer the dialog itself; every key starts with it open.
            open(&mut host.app, kind);
            settle(&mut host);
            host.frame(events.clone());
            settle(&mut host);
            assert_eq!(model(&host.app), before, "{kind:?} {events:?}");
        }
        open(&mut host.app, kind);
        settle(&mut host);
        host.frame(plain(egui::Key::Escape));
        settle(&mut host);
        assert!(!is_open(&host.app, kind));
        assert_eq!(model(&host.app), before, "{kind:?} Escape");
    }
}

#[cfg(not(all(target_os = "macos", feature = "desktop")))]
#[test]
fn menu_actions_stay_out_of_the_model_under_a_component_dialog() {
    use crate::menu::{Action, NativeMenu};
    let mut host = host();
    host.app.menu = Some(NativeMenu::default());
    settle(&mut host);
    for kind in KINDS {
        let before = model(&host.app);
        for action in [Action::Undo, Action::Save, Action::New] {
            // Queued while enabled, routed once the dialog is open.
            let menu = host.app.menu.as_ref().unwrap();
            assert!(menu.enabled(action), "{action:?}");
            menu.push(action);
            open(&mut host.app, kind);
            settle(&mut host);
            assert_eq!(model(&host.app), before, "{kind:?} {action:?}");
            assert!(is_open(&host.app, kind));
            host.frame(plain(egui::Key::Escape));
            settle(&mut host);
        }
    }
}

#[test]
fn one_escape_closes_only_the_top_dialog() {
    let mut host = host();
    let before = model(&host.app);
    host.app.ui.shell_facade.layers_open = true;
    for kind in KINDS {
        open(&mut host.app, kind);
        settle(&mut host);
    }
    for (open, kind) in [(2, Kind::Detach), (1, Kind::Review), (0, Kind::Wizard)] {
        host.frame(plain(egui::Key::Escape));
        assert!(!is_open(&host.app, kind), "{kind:?}");
        let left = KINDS.iter().filter(|kind| is_open(&host.app, **kind));
        assert_eq!(left.count(), open);
        assert!(host.app.ui.shell_facade.layers_open);
        // A held key repeats; that is still the one Escape.
        let mut held = plain(egui::Key::Escape);
        if let egui::Event::Key { repeat, .. } = &mut held[0] {
            *repeat = true;
        }
        if open > 0 {
            held.truncate(1);
            host.frame(held);
            let left = KINDS.iter().filter(|kind| is_open(&host.app, **kind));
            assert_eq!(left.count(), open, "a repeat closed another dialog");
        }
        settle(&mut host);
        assert_eq!(model(&host.app), before);
    }
}

#[test]
fn escape_does_not_dismiss_a_save_in_progress() {
    let mut host = host();
    let before = model(&host.app);
    open(&mut host.app, Kind::Wizard);
    host.app.doc.wizard.as_mut().unwrap().phase = Phase::Saving;
    settle(&mut host);
    host.frame(plain(egui::Key::Escape));
    settle(&mut host);
    let wizard = host.app.doc.wizard.as_ref().expect("the save stays shown");
    assert_eq!(wizard.phase, Phase::Saving);
    assert_eq!(model(&host.app), before);
}

#[test]
fn wizard_text_keeps_its_own_undo_and_composition() {
    let mut host = host();
    let before = model(&host.app);
    open(&mut host.app, Kind::Wizard);
    host.app.doc.wizard.as_mut().unwrap().step = 1;
    settle(&mut host);
    // Tab reaches the form's fields; typing shows which one has the focus.
    let name = |app: &App| app.doc.wizard.as_ref().unwrap().name.clone();
    for _ in 0..12 {
        host.frame(plain(egui::Key::Tab));
        host.frame(vec![egui::Event::Text("x".into())]);
        if name(&host.app) != "Plate" {
            break;
        }
    }
    assert!(name(&host.app).contains('x'), "no name field reached");
    assert!(crate::input::text_owns_keyboard(&host.ctx));
    let typed = name(&host.app);
    let command = egui::Modifiers {
        command: true,
        ..Default::default()
    };
    for _ in 0..5 {
        host.frame(key(egui::Key::Z, command));
    }
    assert_ne!(name(&host.app), typed, "text undo");
    assert_eq!(model(&host.app), before);
    // The Escape that ends a composition does not close the form.
    let mut commit = vec![egui::Event::Ime(egui::ImeEvent::Commit("確定".into()))];
    commit.extend(plain(egui::Key::Escape));
    host.frame(commit);
    settle(&mut host);
    assert!(name(&host.app).contains("確定"), "{}", name(&host.app));
    assert_eq!(model(&host.app), before);
}

#[test]
fn picking_still_takes_viewport_clicks_and_its_own_escape() {
    let mut host = host();
    let before = model(&host.app);
    open(&mut host.app, Kind::Wizard);
    let wizard = host.app.doc.wizard.as_mut().unwrap();
    wizard.begin_pick().unwrap();
    settle(&mut host);
    assert!(!overlay_owns_keyboard(&host.app, &host.ctx));
    let pos = egui::pos2(600.0, 500.0);
    let button = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    host.frame(vec![egui::Event::PointerMoved(pos)]);
    host.frame(vec![button(true)]);
    host.frame(vec![button(false)]);
    // No body lies under the pointer; the pick says so and keeps waiting.
    let wizard = host.app.doc.wizard.as_ref().unwrap();
    assert_eq!(
        wizard.error.as_deref(),
        Some("Click Plate to place the attachment")
    );
    assert!(component_wizard::picking(&host.app));
    host.frame(plain(egui::Key::Escape));
    settle(&mut host);
    let wizard = host.app.doc.wizard.as_ref().unwrap();
    assert_eq!(wizard.phase, Phase::Editing);
    assert_eq!(model(&host.app), before);
}

#[test]
fn a_document_prompt_takes_the_keys_from_the_component_dialog_beneath() {
    for kind in [Kind::Review, Kind::Detach] {
        for answer in [egui::Key::Escape, egui::Key::Enter] {
            let mut host = host();
            open(&mut host.app, kind);
            settle(&mut host);
            host.app.close_prompt = true;
            settle(&mut host);
            assert!(host.app.doc.documents.confirm.is_some());
            host.frame(plain(answer));
            assert!(
                host.app.doc.documents.confirm.is_none(),
                "{kind:?} {answer:?}: the prompt never got the key"
            );
            assert!(is_open(&host.app, kind), "{kind:?} {answer:?}");
            // Enter saves; without a chosen file that ends like a cancelled prompt.
            host.until("the end of the save", |app| !app.doc.documents.running);
            settle(&mut host);
            let title = match kind {
                Kind::Review => "Review component updates",
                _ => "Detach component?",
            };
            assert!(host.texts().iter().any(|text| text == title), "{kind:?}");
            host.frame(plain(egui::Key::Escape));
            assert!(!is_open(&host.app, kind), "{kind:?} {answer:?}");
        }
    }
}

#[test]
fn escape_keeps_the_review_until_its_running_update_answers() {
    let mut host = host();
    let scope = component_instances::scope(&host.app).unwrap();
    open(&mut host.app, Kind::Review);
    settle(&mut host);
    let update = component_instances::Op::Upgrade { approved: vec![] };
    let instances = &mut host.app.doc.instances;
    assert!(instances.mutate(&scope, "Update components", update));
    // Held back from the service, so the update runs until the reply below.
    let sent = instances.take_outbox();
    assert_eq!(sent.len(), 1);
    settle(&mut host);
    host.frame(plain(egui::Key::Escape));
    settle(&mut host);
    assert!(host.app.doc.instances.blocks());
    assert!(is_open(&host.app, Kind::Review), "Escape hid the update");
    let stale = Err("upgrade plan is stale".into());
    component_instances::receive(&mut host.app, sent[0].sequence, stale);
    let review = host.app.doc.instances.review.as_ref().unwrap();
    assert_eq!(
        review.notice.as_deref(),
        Some("The document changed; review the updated plan")
    );
    settle(&mut host);
    host.frame(plain(egui::Key::Escape));
    assert!(!is_open(&host.app, Kind::Review));
}

#[test]
fn history_waits_while_the_wizard_picks() {
    let mut host = host();
    open(&mut host.app, Kind::Wizard);
    let wizard = host.app.doc.wizard.as_mut().unwrap();
    wizard.begin_pick().unwrap();
    settle(&mut host);
    let before = model(&host.app);
    let command = egui::Modifiers {
        command: true,
        ..Default::default()
    };
    host.frame(key(egui::Key::Z, command));
    // Long enough for an admitted undo to come back from the service.
    for _ in 0..100 {
        host.frame(vec![]);
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let after = model(&host.app);
    assert_eq!(after.status, "Finish the current operation first");
    assert_eq!(
        after,
        Model {
            status: after.status.clone(),
            ..before
        }
    );
    assert!(component_wizard::picking(&host.app));
    // Cancelling the wizard gives history back.
    host.app.doc.wizard = None;
    let undone = after.revision;
    host.frame(key(egui::Key::Z, command));
    host.until("the undo", |app| model(app).revision > undone);
}
