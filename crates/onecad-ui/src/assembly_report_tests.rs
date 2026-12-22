//! The Assembly panel shows a joint solve's numbers only while they describe the
//! displayed assembly.
use crate::{
    app::App,
    assembly_controls::{Action, submit},
    bridge::{Command, Message},
    headless_app_tests::Headless,
};
use onecad_assembly::{
    joint::{Joint, JointId, JointKind, JointLimits, JointOrigin},
    math::{Frame, RigidTransform, Vec3d},
    occurrence::{ComponentDefId, Occurrence, OccurrenceId},
};
use onecad_core::edit::AssemblyEdit;
use onecad_interaction::sketch::{SketchAction, SketchPhase};
use std::sync::{Arc, Mutex, MutexGuard};

/// The process has room for one component worker, which every occurrence here needs.
static COMPONENT_WORKER: Mutex<()> = Mutex::new(());

fn component_worker() -> MutexGuard<'static, ()> {
    COMPONENT_WORKER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

const FREE: &str = "remaining DOF: 1 ";
const DRIVEN: &str = "remaining DOF: 0 ";

fn occurrence(n: u128) -> OccurrenceId {
    OccurrenceId(uuid::Uuid::from_u128(0x62 + n))
}

fn slider() -> Joint {
    let origin = |n| JointOrigin {
        occurrence: occurrence(n),
        frame: Frame {
            origin: Vec3d::ZERO,
            x: Vec3d::X,
            z: Vec3d::Z,
        },
    };
    Joint {
        id: JointId(uuid::Uuid::from_u128(0x61)),
        name: "Slider".into(),
        kind: JointKind::Slider,
        a: origin(0),
        b: origin(1),
        limits: None,
        value: 0.0,
        suppressed: false,
    }
}

fn solve(joints: Vec<Joint>, drives: Vec<(JointId, f64)>) -> Action {
    Action::SolveBound {
        joints,
        drives,
        joint: slider().id,
        picks: vec![],
        unbound: vec![],
    }
}

fn run(host: &mut Headless, action: Action) {
    submit(&mut host.app, action);
    assert!(
        host.app.doc.assembly_controls.pending,
        "{}",
        host.app.doc.status
    );
    host.until("assembly reply", |app| !app.doc.assembly_controls.pending);
    settle(host);
}

fn generation(app: &App) -> u64 {
    let display = app.doc.display.as_ref().unwrap();
    display.assembly.persisted_generation
}

/// The reply and the refreshed display arrive separately.
fn settle(host: &mut Headless) {
    for _ in 0..5 {
        host.frame(vec![]);
    }
}

/// Runs a document edit that is no assembly command, until its display is shown.
fn edit(host: &mut Headless, what: &str, apply: impl FnOnce(&mut App)) {
    let before = generation(&host.app);
    apply(&mut host.app);
    host.until(what, |app| generation(app) != before && !app.busy());
    settle(host);
}

/// Two occurrences, the first grounded, joined by a solved slider with one free DOF.
fn solved() -> Headless {
    let mut host = Headless::with_document();
    host.size = egui::vec2(1200.0, 3000.0);
    host.app.ui.workbench = crate::workbench::Workbench::Assembly;
    host.app.ui.inspector_open = true;
    let definition = ComponentDefId(uuid::Uuid::from_u128(0x64));
    run(
        &mut host,
        Action::Edit(AssemblyEdit::CreateDefinition {
            id: definition,
            name: "Part".into(),
        }),
    );
    for n in 0..2 {
        run(
            &mut host,
            Action::Edit(AssemblyEdit::InsertOccurrence {
                occurrence: Occurrence {
                    id: occurrence(n),
                    def: definition,
                    parent: None,
                    local: RigidTransform::IDENTITY,
                    grounded: n == 0,
                    name: format!("Part {n}"),
                },
            }),
        );
    }
    run(&mut host, solve(vec![slider()], vec![]));
    assert_shown(&mut host, FREE);
    host
}

fn dof(host: &mut Headless) -> Vec<String> {
    let texts = host.texts();
    assert!(texts.iter().any(|text| text == "Occurrences"), "{texts:?}");
    let dof = texts.into_iter().filter(|text| text.contains("DOF"));
    dof.collect()
}

fn assert_shown(host: &mut Headless, value: &str) {
    let texts = dof(host);
    assert!(
        texts.iter().any(|text| text.contains(value)),
        "{texts:?}; {}",
        host.app.doc.status
    );
}

fn assert_not_current(host: &mut Headless, after: &str) {
    let texts = dof(host);
    assert!(
        !texts.iter().any(|text| text.contains("remaining DOF: ")),
        "after {after}: {texts:?}"
    );
}

#[test]
fn undo_and_redo_stop_an_old_solve_being_current() {
    let _worker = component_worker();
    let mut host = solved();
    edit(&mut host, "undo", |app| app.submit(Command::Undo));
    assert_not_current(&mut host, "undo");
    edit(&mut host, "redo", |app| app.submit(Command::Redo));
    assert_not_current(&mut host, "redo");
    // A new solve shows its own values, not the old ones.
    let mut moved = slider();
    moved.value = 2.0;
    run(&mut host, solve(vec![moved], vec![(slider().id, 2.0)]));
    assert_shown(&mut host, DRIVEN);
}

#[test]
fn grounding_and_joint_deletion_stop_an_old_solve_being_current() {
    let _worker = component_worker();
    let mut host = solved();
    run(
        &mut host,
        Action::Edit(AssemblyEdit::SetGrounded {
            occurrence: occurrence(1),
            grounded: true,
        }),
    );
    assert_not_current(&mut host, "grounding");

    let mut host = solved();
    run(
        &mut host,
        Action::Edit(AssemblyEdit::SetGrounded {
            occurrence: occurrence(1),
            grounded: true,
        }),
    );
    run(&mut host, solve(vec![], vec![]));
    // Deleting a joint solves the rest: only that solve's own numbers may be shown.
    let texts = dof(&mut host);
    assert!(texts.iter().all(|text| !text.contains(FREE)), "{texts:?}");
    assert_shown(&mut host, DRIVEN);
}

#[test]
fn a_root_part_edit_stops_an_old_solve_being_current() {
    let _worker = component_worker();
    let mut host = solved();
    edit(&mut host, "a root sketch", |app| {
        app.new_sketch_on_plane(onecad_core::sketch::WorldPlane::XY);
    });
    host.until("the open sketch", |app| {
        let session = app.doc.sketch.session.as_ref();
        session.is_some_and(|session| session.phase == SketchPhase::Active)
    });
    host.app.sketch_dispatch(SketchAction::Finish);
    host.until("the finished sketch", |app| {
        !app.sketch_active() && !app.busy()
    });
    settle(&mut host);
    assert_not_current(&mut host, "root part edit");
}

#[test]
fn a_failed_solve_leaves_no_earlier_result_current() {
    let _worker = component_worker();
    let mut host = solved();
    let mut invalid = slider();
    invalid.limits = Some(JointLimits { min: 1.0, max: 0.0 });
    let before = generation(&host.app);
    run(&mut host, solve(vec![invalid], vec![]));
    assert!(host.app.doc.status.contains("invalid limits"));
    assert_eq!(generation(&host.app), before, "nothing was committed");
    assert_not_current(&mut host, "a failed solve");
}

#[test]
fn a_cancelled_solve_leaves_no_earlier_result_current() {
    let _worker = component_worker();
    let mut host = solved();
    let session = crate::component_instances::scope(&host.app)
        .unwrap()
        .runtime_session;
    let state = &mut host.app.doc.assembly_controls;
    state.sequence += 1;
    state.pending = true;
    state.pending_session = Some(session.clone());
    state.cancellation = Some(Default::default());
    let sequence = state.sequence;
    let permit = Arc::new(tokio::sync::Semaphore::new(1));
    host.app.message(
        Message::Assembly {
            sequence,
            session,
            result: Err("stale preview: joint solve cancelled".into()),
            _permit: permit.try_acquire_owned().unwrap(),
        },
        &host.ctx.clone(),
    );
    assert_not_current(&mut host, "a cancelled solve");
}
