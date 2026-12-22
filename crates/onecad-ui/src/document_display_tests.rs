//! Section and display options belong to the document they were chosen in.
use crate::{app::App, headless_app_tests::Headless, viewport_selection::sectioned};
use onecad_interaction::selection_set::{SelectionItem, SelectionMode, SelectionSet};
use onecad_render::{DisplayMode, RenderOptions};

const SECTION: [f32; 4] = [0.0, 0.0, 1.0, 4.25];

fn choose(app: &mut App, options: RenderOptions) {
    app.doc.display_options.choose(options);
}

fn section() -> RenderOptions {
    RenderOptions {
        section: SECTION,
        ..Default::default()
    }
}

fn wireframe() -> RenderOptions {
    RenderOptions {
        display_mode: DisplayMode::Wireframe,
        ..Default::default()
    }
}

fn shows(host: &mut Headless, options: RenderOptions) {
    host.until("matching display options", |app| {
        *app.renderer.options() == options
            && app.renderer.scene_identity()
                == app
                    .doc
                    .display
                    .as_ref()
                    .map(|display| display.scene.identity())
            && !app.doc.awaiting_scene
    });
}

/// Document A with a section, then B active in wireframe.
fn sectioned_then_wireframe() -> (Headless, crate::documents::TabId, crate::documents::TabId) {
    let mut host = Headless::with_document();
    choose(&mut host.app, section());
    shows(&mut host, section());
    let a = host.app.doc.tab;
    host.new_document();
    let b = host.app.doc.tab;
    assert_ne!(a, b);
    assert!(!sectioned(&host.app), "a new document has no section");
    shows(&mut host, RenderOptions::default());
    choose(&mut host.app, wireframe());
    shows(&mut host, wireframe());
    (host, a, b)
}

#[test]
fn each_document_keeps_its_own_section_and_display_mode() {
    let (mut host, a, b) = sectioned_then_wireframe();
    host.app.activate_tab(a);
    assert!(sectioned(&host.app), "known before anything is redrawn");
    while host.app.doc.awaiting_scene {
        host.frame(vec![]);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(
        *host.app.renderer.options(),
        section(),
        "no image is shown under this tab before its own section"
    );
    shows(&mut host, section());
    host.app.activate_tab(b);
    assert!(!sectioned(&host.app));
    shows(&mut host, wireframe());
}

#[test]
fn closing_the_sectioned_document_leaves_the_other_unchanged() {
    let (mut host, a, _) = sectioned_then_wireframe();
    host.app.activate_tab(a);
    shows(&mut host, section());
    host.app.close_active_tab(None).unwrap();
    assert!(!sectioned(&host.app));
    shows(&mut host, wireframe());
}

#[test]
fn a_switch_before_the_choice_is_applied_does_not_leak_it() {
    let mut host = Headless::with_document();
    let a = host.app.doc.tab;
    host.new_document();
    let b = host.app.doc.tab;
    shows(&mut host, RenderOptions::default());
    choose(&mut host.app, section());
    host.app.activate_tab(a);
    assert!(!sectioned(&host.app));
    for _ in 0..20 {
        host.frame(vec![]);
        assert_eq!(*host.app.renderer.options(), RenderOptions::default());
    }
    host.app.activate_tab(b);
    assert!(sectioned(&host.app), "the choice waited with its document");
    shows(&mut host, section());
}

#[test]
fn another_documents_section_does_not_drop_this_ones_selection() {
    let (mut host, a, b) = sectioned_then_wireframe();
    let body = SelectionItem::Body(onecad_core::ids::BodyId::new());
    let mut selection = SelectionSet::default();
    selection
        .apply(SelectionMode::Replace, [body.clone()])
        .unwrap();
    host.app.activate_tab(a);
    shows(&mut host, section());
    host.app.activate_tab(b);
    host.app.doc.selection = selection;
    shows(&mut host, wireframe());
    assert_eq!(host.app.doc.selection.items(), std::slice::from_ref(&body));
    // Its own section still clears picks: sectioned geometry is not pickable.
    choose(&mut host.app, section());
    shows(&mut host, section());
    assert!(host.app.doc.selection.items().is_empty());
}

#[test]
fn a_replaced_document_starts_with_defaults() {
    let mut host = Headless::with_document();
    choose(&mut host.app, section());
    shows(&mut host, section());
    let tab = host.app.doc.tab;
    let session = |app: &App| {
        let display = app.doc.display.as_ref().unwrap();
        display.context.runtime_session.clone()
    };
    let before = session(&host.app);
    // In place, as the service replaces a document without opening a tab.
    host.app
        .doc
        .bridge
        .submit(crate::bridge::Command::Document(
            crate::document_flow::Request::New,
        ))
        .unwrap();
    host.until("the replacement", |app| session(app) != before);
    assert_eq!(host.app.doc.tab, tab);
    assert!(!sectioned(&host.app));
    shows(&mut host, RenderOptions::default());
}

#[test]
fn a_profile_downgrade_is_shown_but_never_stored() {
    let mut host = Headless::with_document_on(onecad_render::RenderProfile::Mobile);
    let wanted = RenderOptions {
        ssaa: 2.0,
        ..wireframe()
    };
    choose(&mut host.app, wanted);
    shows(&mut host, wireframe());
    assert_eq!(*host.app.doc.display_options.wanted(), wanted);
    // The downgrade must not make a later choice fail as a whole.
    let wanted = RenderOptions {
        section: SECTION,
        ..wanted
    };
    choose(&mut host.app, wanted);
    let shown = RenderOptions {
        section: SECTION,
        ..wireframe()
    };
    shows(&mut host, shown);
    assert_eq!(*host.app.doc.display_options.wanted(), wanted);
}

#[test]
fn refused_quality_steps_down_and_keeps_the_choice() {
    let wanted = RenderOptions {
        ssaa: 2.0,
        display_mode: DisplayMode::Xray,
        ..section()
    };
    let mut choice = crate::viewport_options::Choice::default();
    choice.choose(wanted);
    assert_eq!(choice.shown(true, true), wanted);
    let sharp = RenderOptions {
        ssaa: 1.0,
        ..wanted
    };
    assert!(choice.downgrade());
    assert_eq!(choice.shown(true, true), sharp);
    assert!(choice.downgrade());
    assert_eq!(choice.shown(true, true), section());
    assert!(!choice.downgrade(), "nothing cheaper is left");
    assert_eq!(*choice.wanted(), wanted);
    // A device without the feature shows edges; a return to the tab asks again in full.
    choice.reapply();
    assert_eq!(choice.shown(true, true), wanted);
    assert_eq!(choice.shown(false, false), section());
}
