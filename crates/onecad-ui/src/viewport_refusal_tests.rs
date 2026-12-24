//! What the viewport shows when the GPU budget, the CPU ledger or a section refuses a part of
//! it: it draws with less, or says why and stays idle. It never polls for a final refusal.
use crate::{
    headless_app_tests::Headless,
    viewport::test_support::{
        Frame, adopt, body, current, drawn, extruding, fillet_block, gpu_limit, limit,
        preview_ready, resident, settle, step, wait, with_block,
    },
    viewport_selection::sectioned,
};
use onecad_interaction::Action;
use onecad_render::{RenderLimits, RenderOptions};
use std::time::Duration;

const SECTION: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

fn section(host: &mut Headless) {
    let options = RenderOptions {
        section: SECTION,
        ..*host.app.doc.display_options.wanted()
    };
    host.app.doc.display_options.choose(options);
}

/// Everything asked for is on screen.
fn assert_shown(host: &Headless) {
    let app = &host.app;
    assert!(app.viewport_ready(), "{:?}", app.viewport_failure);
    assert_eq!(app.resize_refusal, None);
    assert!(current(app), "a stale scene: {}", app.doc.status);
    assert!(app.doc.view.is_some() && app.renderer.has_targets());
    assert!(app.scene_scale >= onecad_render::MIN_SCENE_SCALE);
}

/// Window sizes in points at 2x, with the scene scale that fits the 512 MiB budget.
const MACS: [(&str, f32, f32, f64); 6] = [
    ("default window", 1280.0, 820.0, 1.0),
    ("13-inch Air", 1440.0, 932.0, 1.0),
    ("14-inch Pro", 1512.0, 982.0, 0.875),
    ("16-inch Pro", 1728.0, 1117.0, 0.75),
    ("4K", 1920.0, 1080.0, 0.75),
    ("5K", 2560.0, 1440.0, 0.5),
];

fn resize(host: &mut Headless, width: f32, height: f32) {
    host.size = egui::vec2(width, height);
    step(host, vec![]);
    settle(host);
}

#[test]
fn every_full_screen_mac_viewport_is_drawn() {
    let mut host = with_block();
    host.ctx.set_pixels_per_point(2.0);
    for (name, width, height, scale) in MACS {
        resize(&mut host, width, height);
        assert_shown(&host);
        assert_eq!(host.app.scene_scale, scale, "{name}");
        // A smaller window is sharp again.
        resize(&mut host, 1280.0, 820.0);
        assert_shown(&host);
        assert_eq!(host.app.scene_scale, 1.0, "after {name}");
    }
}

#[test]
fn a_lowered_scale_stays_while_the_size_does() {
    let mut host = with_block();
    host.ctx.set_pixels_per_point(2.0);
    resize(&mut host, 1728.0, 1117.0);
    let size = host.app.renderer.size();
    for turn in 1..30 {
        host.app.doc.camera.roll_radians = 0.05 * f64::from(turn);
        assert!(step(&mut host, vec![]).drawn);
        assert_eq!(host.app.renderer.size(), size, "the scale oscillates");
    }
    settle(&mut host);
    assert_shown(&host);
}

#[test]
fn the_memory_pressure_scale_is_kept_apart() {
    let mut host = with_block();
    host.ctx.set_pixels_per_point(2.0);
    resize(&mut host, 1512.0, 982.0);
    assert_eq!(host.app.scene_scale, 0.875);
    assert_eq!(host.app.render_scale_limit, 1.0, "no memory warning came");
    host.app.render_scale_limit = 0.625;
    resize(&mut host, 1728.0, 1117.0);
    assert_eq!(host.app.scene_scale, 0.625);
    resize(&mut host, 1280.0, 820.0);
    assert_eq!(host.app.scene_scale, 0.625, "pressure outlives a resize");
    assert_eq!(host.app.render_scale_limit, 0.625);
}

#[test]
fn supersampling_yields_before_a_growing_window_goes_blank() {
    let mut host = with_block();
    let options = RenderOptions {
        ssaa: 2.0,
        ..Default::default()
    };
    host.app.doc.display_options.choose(options);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_eq!(host.app.renderer.options().ssaa, 2.0);
    host.ctx.set_pixels_per_point(2.0);
    resize(&mut host, 2560.0, 1440.0);
    assert_shown(&host);
    assert_eq!(host.app.renderer.options().ssaa, 1.0);
    assert_eq!(
        host.app.doc.display_options.wanted().ssaa,
        2.0,
        "the choice is kept"
    );
    // The window it was chosen in shows it again.
    host.ctx.set_pixels_per_point(1.0);
    resize(&mut host, 1200.0, 800.0);
    assert_shown(&host);
    assert_eq!(host.app.renderer.options().ssaa, 2.0);
    assert_eq!(host.app.scene_scale, 1.0);
}

/// GPU bytes of the shown fillet block's geometry.
fn block_bytes(host: &Headless) -> u64 {
    let mut empty = Headless::with_document();
    settle(&mut empty);
    resident(host) - resident(&empty)
}

#[test]
fn a_scene_refused_beside_full_targets_is_drawn_smaller_at_once() {
    let mut host = with_block();
    // The next scene fits only next to smaller targets: both scenes live during the swap.
    let bytes = resident(&host) + block_bytes(&host) / 2;
    gpu_limit(&mut host, bytes);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_shown(&host);
    assert_eq!(host.app.scene_scale, 1.0);
    adopt(&mut host, vec![fillet_block()]);
    let first = step(&mut host, vec![]);
    assert!(first.drawn, "no blank frame in between: {first:?}");
    settle(&mut host);
    assert_shown(&host);
    assert_eq!(host.app.scene_scale, 0.875);
}

#[test]
fn a_lowered_scale_ends_with_the_document_that_needed_it() {
    let heavy = || (0..200).map(|_| fillet_block()).collect();
    let mut host = with_block();
    adopt(&mut host, heavy());
    step(&mut host, vec![]);
    settle(&mut host);
    let bytes = resident(&host) + block_bytes(&host) / 2;
    gpu_limit(&mut host, bytes);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_eq!(host.app.scene_scale, 1.0);
    adopt(&mut host, heavy());
    step(&mut host, vec![]);
    settle(&mut host);
    assert!(host.app.scene_scale < 1.0);
    host.new_document();
    settle(&mut host);
    assert_shown(&host);
    assert_eq!(host.app.scene_scale, 1.0, "a small document stays blurred");
}

#[test]
fn a_preview_refused_beside_full_targets_is_drawn_smaller() {
    let (mut host, _) = extruding();
    settle(&mut host);
    // A renderer that has not shown the tool's first preview.
    let limits = host.app.display_budget.render_limits();
    limit(&mut host, limits);
    step(&mut host, vec![]);
    settle(&mut host);
    let bytes = resident(&host) + 64;
    gpu_limit(&mut host, bytes);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_eq!(host.app.scene_scale, 1.0);
    host.app.dispatch(Action::DraftChanged("12".into()));
    wait(&mut host, "a preview", preview_ready);
    settle(&mut host);
    assert_shown(&host);
    assert_eq!(host.app.scene_scale, 0.875);
}

#[test]
fn a_section_refused_beside_full_targets_is_drawn_smaller() {
    let mut host = with_block();
    let bytes = resident(&host) + 16;
    gpu_limit(&mut host, bytes);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_eq!(host.app.scene_scale, 1.0);
    section(&mut host);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_shown(&host);
    assert_eq!(host.app.renderer.options().section, SECTION);
    assert_eq!(host.app.scene_scale, 0.875);
}

#[test]
fn a_sectioned_scene_makes_room_and_keeps_its_section() {
    let mut host = with_block();
    section(&mut host);
    step(&mut host, vec![]);
    settle(&mut host);
    let bytes = resident(&host) + block_bytes(&host) / 2;
    gpu_limit(&mut host, bytes);
    section(&mut host);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_eq!(host.app.scene_scale, 1.0);
    adopt(&mut host, vec![fillet_block()]);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_shown(&host);
    assert_eq!(host.app.renderer.options().section, SECTION);
    assert_eq!(host.app.scene_scale, 0.875);
}

/// A scene no window size and no option can make room for.
fn refused() -> Headless {
    let mut host = with_block();
    let limits = RenderLimits {
        max_upload_bytes: 1 << 12,
        ..host.app.display_budget.render_limits()
    };
    limit(&mut host, limits);
    host
}

#[test]
fn a_refused_scene_says_so_and_stays_idle() {
    let mut host = refused();
    step(&mut host, vec![]);
    let frames = settle(&mut host);
    assert_eq!(drawn(&frames), 0);
    assert!(host.app.viewport_ready());
    assert!(!current(&host.app));
    assert_eq!(host.app.scene_scale, 1.0, "smaller targets do not help it");
    let texts = host.texts();
    assert!(
        texts.iter().any(|text| text.contains("upload staging")),
        "{texts:?}"
    );
    // Input still draws the window once, without waking a loop.
    host.app.doc.camera.roll_radians += 0.1;
    let frame = step(&mut host, vec![]);
    assert!(!frame.drawn);
    settle(&mut host);
}

/// Gives the refused host a renderer that has room, without telling the viewport.
fn relieve(host: &mut Headless) {
    let display = host.app.doc.display.clone().unwrap();
    let kept = display.prepared.lock().unwrap().is_some();
    assert!(kept, "the refused scene is gone, so nothing can retry it");
    let limits = host.app.display_budget.render_limits();
    limit(host, limits);
}

#[test]
fn a_refused_scene_is_tried_again_when_its_chances_change() {
    type Change = (&'static str, fn(&mut Headless));
    let changes: [Change; 4] = [
        ("size", |host| host.size.x += 40.0),
        ("options", |host| {
            let options = RenderOptions {
                display_mode: onecad_render::DisplayMode::Wireframe,
                ..Default::default()
            };
            host.app.doc.display_options.choose(options);
        }),
        ("scene", |host| adopt(host, vec![fillet_block()])),
        ("activation", |host| host.app.doc.sections.cancel()),
    ];
    for (what, change) in changes {
        let mut host = refused();
        step(&mut host, vec![]);
        settle(&mut host);
        relieve(&mut host);
        step(&mut host, vec![]);
        settle(&mut host);
        assert!(!current(&host.app), "{what}: nothing changed yet");
        change(&mut host);
        step(&mut host, vec![]);
        settle(&mut host);
        assert!(current(&host.app), "{what}: {}", host.app.doc.status);
        assert_shown(&host);
    }
}

#[test]
fn a_section_the_scene_outgrew_is_switched_off_and_the_scene_shown() {
    let mut host = with_block();
    section(&mut host);
    step(&mut host, vec![]);
    settle(&mut host);
    assert_eq!(host.app.renderer.options().section, SECTION);
    // Section caps count overlaps in eight bits, so 256 bodies cannot be cut.
    let cube = include_bytes!("../../../fixtures/render/edge-policy/box.mesh1");
    adopt(&mut host, (0..256).map(|_| body(cube)).collect());
    step(&mut host, vec![]);
    settle(&mut host);
    assert_shown(&host);
    assert_eq!(host.app.renderer.options().section, [0.0; 4]);
    assert!(!sectioned(&host.app), "picking follows what is drawn");
    let status = &host.app.doc.status;
    assert!(status.starts_with("Section switched off: "), "{status}");
    // The camera answers again.
    host.app.doc.camera.roll_radians += 0.1;
    assert!(step(&mut host, vec![]).drawn);
}

fn exhaust(host: &Headless) -> Vec<crate::budget::Lease> {
    let ledger = &host.app.doc.bridge.shared.host_budget;
    let mut held = Vec::new();
    while let Ok(lease) = ledger.reserve_kind(8 << 20, crate::budget::Kind::Preview) {
        held.push(lease);
    }
    held
}

#[test]
fn a_section_waits_for_the_ledger_instead_of_being_given_up() {
    for replaced in [false, true] {
        let mut host = with_block();
        if replaced {
            section(&mut host);
            step(&mut host, vec![]);
            settle(&mut host);
        }
        let held = exhaust(&host);
        if replaced {
            adopt(&mut host, vec![fillet_block()]);
        } else {
            section(&mut host);
        }
        let mut delay = Duration::ZERO;
        for _ in 0..20 {
            delay = step(&mut host, vec![]).delay;
        }
        assert!(sectioned(&host.app), "given up: {}", host.app.doc.status);
        assert!(delay < Duration::MAX, "nothing retries");
        assert!(
            delay >= Duration::from_millis(100),
            "a busy retry: {delay:?}"
        );
        drop(held);
        settle(&mut host);
        assert_shown(&host);
        assert_eq!(host.app.renderer.options().section, SECTION);
    }
}

/// Frames without input, enough to bring any retry to its longest delay.
fn idle_frames(host: &mut Headless) -> Vec<Frame> {
    (0..12).map(|_| step(host, vec![])).collect()
}

#[test]
fn the_picture_follows_the_camera_and_the_window_while_a_section_waits() {
    let mut host = with_block();
    let held = exhaust(&host);
    section(&mut host);
    idle_frames(&mut host);
    for turn in 1..6 {
        host.app.doc.camera.roll_radians = 0.1 * f64::from(turn);
        assert_eq!(drawn(&idle_frames(&mut host)), 1, "turn {turn}");
        assert_eq!(host.app.doc.view.unwrap().camera(), host.app.doc.camera);
    }
    host.size += egui::vec2(100.0, 40.0);
    assert!(drawn(&idle_frames(&mut host)) >= 1, "the old size stays");
    let shown = crate::viewport::test_support::viewport(&host).size();
    assert_eq!(
        host.app.renderer.size().map(|side| side as f32),
        <[f32; 2]>::from(shown)
    );
    let status = &host.app.doc.status;
    assert!(status.contains("waits"), "a silent wait: {status}");
    // The wait itself draws nothing and stays rare.
    let frames = idle_frames(&mut host);
    assert_eq!(drawn(&frames), 0, "{frames:?}");
    assert!(frames[11].delay >= Duration::from_millis(100), "{frames:?}");
    drop(held);
    settle(&mut host);
    assert_shown(&host);
    assert_eq!(host.app.renderer.options().section, SECTION);
    let status = &host.app.doc.status;
    assert!(!status.contains("waits"), "still waiting: {status}");
}

#[test]
fn a_full_ledger_does_not_hide_a_document_switched_to() {
    let mut host = with_block();
    let _held = exhaust(&host);
    section(&mut host);
    // As after a tab switch, once the scene is back but not its section: nothing is shown.
    host.app.doc.awaiting_scene = true;
    wait(&mut host, "a picture", |app| !app.doc.awaiting_scene);
    settle(&mut host);
    assert_shown(&host);
    assert!(!sectioned(&host.app), "picking follows what is drawn");
    let status = &host.app.doc.status;
    assert!(status.starts_with("Display: "), "{status}");
}

#[test]
fn an_abandoned_wait_does_not_delay_the_next_section() {
    let mut host = with_block();
    let _held = exhaust(&host);
    section(&mut host);
    let last = idle_frames(&mut host)[11].delay;
    assert!(last > Duration::from_secs(1), "{last:?}");
    host.app
        .doc
        .display_options
        .choose(RenderOptions::default());
    step(&mut host, vec![]);
    settle(&mut host);
    section(&mut host);
    let first = step(&mut host, vec![]).delay;
    assert!(first <= Duration::from_millis(100), "{first:?}");
}

#[test]
fn a_section_in_preparation_is_asked_for_at_the_next_frame() {
    let mut host = with_block();
    section(&mut host);
    for waited in 0.. {
        let frame = step(&mut host, vec![]);
        if !host.app.doc.display_options.pending() {
            break;
        }
        assert!(frame.delay <= Duration::from_millis(16), "{frame:?}");
        assert!(waited < 5000, "never prepared");
    }
    settle(&mut host);
    assert_shown(&host);
}
