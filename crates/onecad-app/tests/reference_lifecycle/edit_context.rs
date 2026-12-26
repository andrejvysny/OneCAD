//! ONECAD-537 on the production worker: after an upstream content edit the
//! persisted-id rebind runs (an edit publish re-arms it) and resolves every
//! anchor that predates the edit under the SCHEMA §7.5 `editContext`. A uniquely
//! evidenced face keeps its id and exported colour; a congruent twin is refused
//! rather than decided by its stale anchor — on the edit's publish and on every
//! later lane (undo, redo, cold reopen), because the stale flag is persisted.

use super::*;
use onecad_app::export::{pending_step_attributes, resolve_face_colors};
use onecad_app::export_threemf::{build_bodies, raw_face_colors_by_body};
use onecad_core::document::refs::AnchorIntent;

#[path = "edit_context/component.rs"]
mod component;

const BLUE: [u8; 4] = [0, 0, 255, 255];

/// A U plate (30 × 20, notch 10 × 10). SketchPlane XY maps sketch X → world +Y
/// and sketch Y → world −X, so both prong tips and the notch floor face world −X:
/// congruent descriptor twins that only a stored anchor separates.
fn u_sketch(sid: SketchId) -> Sketch {
    shifted_u_sketch(sid, 0x5370, 0.0)
}

/// The U plate shifted by `dx` along sketch X (world +Y), with its own ids.
pub(super) fn shifted_u_sketch(sid: SketchId, base: u128, dx: f64) -> Sketch {
    let corners = [
        [0.0, 0.0],
        [30.0, 0.0],
        [30.0, 20.0],
        [20.0, 20.0],
        [20.0, 10.0],
        [10.0, 10.0],
        [10.0, 20.0],
        [0.0, 20.0],
    ];
    let e = |n: usize| EntityId(Uuid::from_u128(base + n as u128));
    let mut sk = Sketch::on_world_plane(sid, "U", WorldPlane::XY);
    for (i, [x, y]) in corners.iter().enumerate() {
        let point = SketchEntity::point(e(i), Vec2::new_unchecked(*x + dx, *y), false, false);
        sk.add_entity(point).unwrap();
    }
    for i in 0..corners.len() {
        let line = SketchEntity::line(e(0x40 + i), e(i), e((i + 1) % corners.len()), false);
        sk.add_entity(line).unwrap();
    }
    sk
}

/// Prong L's tip and the top cap, both picked at an on-face point at depth 25.
pub(super) const TIP: [f64; 3] = [-20.0, 5.0, 12.5];
const CAP: [f64; 3] = [-10.0, 15.0, 25.0];
const CAP_PICK: [f64; 3] = [-5.0, 5.0, 25.0];

struct Coloured {
    body: BodyId,
    tip: ElementId,
    cap: ElementId,
}

pub(super) async fn face_at(
    wm: &WorkerManager,
    rt: &DocumentRuntime,
    body: BodyId,
    at: [f64; 3],
) -> TopoKey {
    let snapshot = rt.head_snapshot_id().unwrap();
    for n in 1..=40 {
        let key = format!("f:{n}");
        let Some(info) = wm
            .query_element_by_topo_key(snapshot, body, &key)
            .await
            .unwrap()
        else {
            break;
        };
        if info
            .center
            .iter()
            .zip(at)
            .all(|(a, b)| (a - b).abs() < 1e-6)
        {
            return TopoKey::new(key);
        }
    }
    panic!("no face centred at {at:?}");
}

pub(super) async fn promote(
    rt: &mut DocumentRuntime,
    body: BodyId,
    key: TopoKey,
    pick: [f64; 3],
) -> ElementId {
    let anchor = AnchorIntent {
        world_point: Vec3::new_unchecked(pick[0], pick[1], pick[2]),
        surface_uv: None,
        local_frame: None,
        adjacency_hint: None,
        extra: Default::default(),
    };
    let snapshot = rt.head_snapshot_id().unwrap();
    let promoted = rt
        .promote_selection(snapshot, body, vec![(key, Some(anchor))])
        .await
        .unwrap();
    ElementId::new(promoted[0].element_id.clone())
}

async fn colour(rt: &mut DocumentRuntime, body: BodyId, key: TopoKey, pick: [f64; 3]) -> ElementId {
    let element = promote(rt, body, key, pick).await;
    rt.apply(EditCommand::SetFaceColor {
        body,
        element_id: element.clone(),
        color: Some(BLUE),
    })
    .unwrap();
    element
}

async fn coloured_u_prism(wm: &WorkerManager, rt: &mut DocumentRuntime) -> Coloured {
    let sid = SketchId(Uuid::from_u128(0x537));
    for record in [
        sketch_record(SK_A, &u_sketch(sid)),
        extrude_record(EX_A, sid, 25.0),
    ] {
        rt.apply(EditCommand::AddOperation {
            record,
            at_cursor: true,
        })
        .unwrap();
    }
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 0 }, CancelToken::new())
        .await;
    let body = published(&report, "U prism").bodies[0].body;
    let tip = face_at(wm, rt, body, TIP).await;
    let cap = face_at(wm, rt, body, CAP).await;
    let tip = colour(rt, body, tip, TIP).await;
    let cap = colour(rt, body, cap, CAP_PICK).await;
    Coloured { body, tip, cap }
}

/// The depth edit 25 → 26, published through the edit lane's own claim.
async fn edit_depth(rt: &mut DocumentRuntime) -> onecad_core::ids::SnapshotId {
    set_extrude_depth(rt, 26.0);
    let report = rt
        .run_regen(RegenRequest::ToEnd { from: 1 }, CancelToken::new())
        .await;
    published(&report, "depth edit").id
}

fn coloured_blue(rt: &DocumentRuntime, body: BodyId, element: &ElementId) -> bool {
    rt.body_meta(body)
        .is_some_and(|meta| meta.face_colors.get(element) == Some(&BLUE))
}

#[path = "../fixtures/replay.rs"]
mod fixture_replay;

#[tokio::test]
async fn canonical_resolve_refs_edit_context_fixture_replays_on_real_worker() {
    let Some(worker) = real_worker() else { return };
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let fixture = root.join("protocol/fixtures/resolve_refs_edit_context.ndjson");
    fixture_replay::replay(&worker, &fixture).await;
}

#[tokio::test]
async fn an_edit_publish_rebinds_the_unique_face_and_exports_its_colour() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let c = coloured_u_prism(&wm, &mut rt).await;
    assert!(replay(&mut rt).await.published());
    assert_eq!(
        rebind_if_owed(&mut rt).await,
        Some((2, 0)),
        "control: on a clean replay the on-face anchor decides the twin"
    );

    let snapshot = edit_depth(&mut rt).await;
    assert_eq!(
        rebind_if_owed(&mut rt).await,
        Some((1, 1)),
        "the edit publish re-arms the rebind: the cap binds, the twin is refused"
    );
    assert!(bound(&wm, &rt, c.body, &c.cap).await, "same id, same face");
    assert!(
        !bound(&wm, &rt, c.body, &c.tip).await,
        "a stale anchor must not decide the congruent twin"
    );
    assert!(coloured_blue(&rt, c.body, &c.cap) && coloured_blue(&rt, c.body, &c.tip));

    let (mut attributes, pending) = pending_step_attributes(&rt);
    assert_eq!(pending.len(), 2);
    let raw = raw_face_colors_by_body(&pending);
    let omitted = resolve_face_colors(&mut attributes, pending, Some(snapshot), &wm).await;
    assert_eq!(omitted, 1, "only the refused twin's colour is omitted");
    let meshes = rt.meshes_arc();
    let bodies = build_bodies(
        &[c.body],
        meshes.as_ref(),
        Some(snapshot),
        &attributes,
        &raw,
    )
    .await
    .unwrap();
    assert!(bodies[0].palette.contains(&BLUE), "{:?}", bodies[0].palette);
    assert!(
        bodies[0].triangle_colors.iter().any(Option::is_some),
        "the re-bound cap is exported with its colour"
    );
    wm.shutdown().await;
}

/// The persisted veto across every claim-free lane, including the hole a
/// restamp would open: an anchor picked AFTER the edit is stale once the undo
/// moves the geometry back, although the undo carries no `editedFrom`.
#[tokio::test]
async fn the_twin_stays_vetoed_through_undo_redo_and_a_cold_reopen() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let c = coloured_u_prism(&wm, &mut rt).await;
    edit_depth(&mut rt).await;
    assert_eq!(rt.document_notices(), Vec::<String>::new());
    assert_eq!(rebind_if_owed(&mut rt).await, Some((1, 1)));
    let told = |rt: &DocumentRuntime, id: &ElementId| {
        rt.document_notices()
            .iter()
            .any(|n| n.contains(id.as_str()))
    };
    assert!(told(&rt, &c.tip), "the user is told whose colour is lost");
    assert!(!told(&rt, &c.cap), "the bound face lost nothing");
    let tip = face_at(&wm, &rt, c.body, [-20.0, 5.0, 13.0]).await;
    // Promotion is not an undoable edit, so the undo below reverts the depth.
    let repick = promote(&mut rt, c.body, tip, [-20.0, 5.0, 13.0]).await;
    assert!(
        bound(&wm, &rt, c.body, &repick).await,
        "fresh evidence binds"
    );

    let undo = rt.undo().expect("undo").regen.expect("regen");
    let report = rt.run_regen(undo, CancelToken::new()).await;
    assert!(report.published());
    assert_eq!(
        rebind_if_owed(&mut rt).await,
        Some((1, 2)),
        "undo: both twins refused"
    );
    assert!(!bound(&wm, &rt, c.body, &repick).await);
    assert!(!bound(&wm, &rt, c.body, &c.tip).await);

    let redo = rt.redo().unwrap().expect("redo").regen.expect("regen");
    assert!(rt.run_regen(redo, CancelToken::new()).await.published());
    assert_eq!(
        rebind_if_owed(&mut rt).await,
        Some((1, 2)),
        "redo: still refused"
    );

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("edit-context.onecad");
    rt.save(&path, save_meta()).unwrap();
    let saved = ContainerReader::open(&path).unwrap();
    for id in [&c.tip, &repick] {
        assert!(
            saved
                .outcome
                .document
                .elements
                .get(id)
                .unwrap()
                .anchor_stale
        );
    }
    wm.shutdown().await;

    let (cold, _) = fresh(&bin).await;
    let mut reopened = reopen(&path, &cold);
    assert!(replay(&mut reopened).await.published());
    assert_eq!(
        rebind_if_owed(&mut reopened).await,
        Some((1, 2)),
        "reopen: still refused"
    );
    assert!(bound(&cold, &reopened, c.body, &c.cap).await);
    assert!(!bound(&cold, &reopened, c.body, &c.tip).await);
    assert!(!bound(&cold, &reopened, c.body, &repick).await);
    assert!(told(&reopened, &c.tip), "reopen: told again");
    assert!(!told(&reopened, &repick), "it carries no colour");
    cold.shutdown().await;
}

// ── ONECAD-542: staleness is per body and sees appended operations ───────────

const MOVE: u128 = 0x542;

fn transform_record(rec: u128, body: BodyId, dy: f64, angle: f64) -> OperationRecord {
    use onecad_core::document::record::{TransformBodyParams, TransformRotation};
    OperationRecord::new(
        RecordId(Uuid::from_u128(rec)),
        0,
        "Move",
        Operation::Known(KnownOperation::TransformBody(TransformBodyParams {
            targets: vec![body],
            translate: [Scalar::new(0.0), Scalar::new(dy), Scalar::new(0.0)],
            rotate: TransformRotation {
                center: Vec3::new_unchecked(-10.0, 20.0, 12.5),
                axis: Vec3::new_unchecked(0.0, 0.0, 1.0),
                angle_deg: Scalar::new(angle),
            },
            copy: false,
            extra: Default::default(),
        })),
    )
}

pub(super) async fn append(rt: &mut DocumentRuntime, records: Vec<OperationRecord>) {
    let from = rt.projection().features.len();
    for record in records {
        rt.apply(EditCommand::AddOperation {
            record,
            at_cursor: true,
        })
        .unwrap();
    }
    let report = rt
        .run_regen(RegenRequest::ToEnd { from }, CancelToken::new())
        .await;
    let snapshot = published(&report, "append");
    assert_eq!(
        snapshot.step_index,
        Some(rt.projection().features.len() - 1)
    );
}

pub(super) async fn revert(rt: &mut DocumentRuntime, redo: bool) {
    let report = if redo {
        rt.redo().unwrap().expect("redo")
    } else {
        rt.undo().expect("undo")
    };
    let request = report.regen.expect("regen");
    assert!(rt.run_regen(request, CancelToken::new()).await.published());
}

/// Where the element an id is bound to sits now.
async fn centre(
    wm: &WorkerManager,
    rt: &DocumentRuntime,
    body: BodyId,
    id: &ElementId,
) -> [f64; 3] {
    wm.query_element(rt.head_snapshot_id().unwrap(), body, id.as_str())
        .await
        .unwrap()
        .expect("bound")
        .center
}

/// The persisted flag of each id, read back from a real container.
fn saved_flags(rt: &mut DocumentRuntime, ids: &[&ElementId]) -> Vec<bool> {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("flags.onecad");
    rt.save(&path, save_meta()).unwrap();
    let saved = ContainerReader::open(&path).unwrap();
    let elements = &saved.outcome.document.elements;
    ids.iter()
        .map(|id| elements.get(id).unwrap().anchor_stale)
        .collect()
}

/// Prong R's tip lands exactly on prong L's stored anchor.
#[tokio::test]
async fn an_appended_move_never_binds_the_twin_and_neither_does_its_undo_or_redo() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let c = coloured_u_prism(&wm, &mut rt).await;
    append(&mut rt, vec![transform_record(MOVE, c.body, -20.0, 0.0)]).await;
    face_at(&wm, &rt, c.body, TIP).await; // the twin really is at the anchor
    assert_eq!(
        rebind_if_owed(&mut rt).await,
        Some((1, 1)),
        "append: the cap binds, the twin is refused"
    );
    assert!(bound(&wm, &rt, c.body, &c.cap).await);
    assert!(!bound(&wm, &rt, c.body, &c.tip).await);

    // Captured on the moved head, so the undo invalidates it in turn.
    let moved = [-20.0, -15.0, 12.5];
    let key = face_at(&wm, &rt, c.body, moved).await;
    let repick = promote(&mut rt, c.body, key, moved).await;
    for redo in [false, true] {
        revert(&mut rt, redo).await;
        assert_eq!(rebind_if_owed(&mut rt).await, Some((1, 2)), "redo={redo}");
        assert!(!bound(&wm, &rt, c.body, &c.tip).await, "redo={redo}");
        assert!(!bound(&wm, &rt, c.body, &repick).await, "redo={redo}");
        assert!(bound(&wm, &rt, c.body, &c.cap).await, "redo={redo}");
    }
    assert_eq!(saved_flags(&mut rt, &[&c.tip, &c.cap, &repick]), [true; 3]);
    wm.shutdown().await;
}

/// A half turn that maps the U onto itself and swaps its prongs: every normal,
/// count, bounding box and volume is unchanged, so no geometry signature sees it.
#[tokio::test]
async fn an_appended_symmetric_rotation_marks_the_body_stale() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let c = coloured_u_prism(&wm, &mut rt).await;
    let before = mass(&wm, c.body).await;
    let mut turn = transform_record(MOVE, c.body, 0.0, 180.0);
    let Operation::Known(KnownOperation::TransformBody(params)) = &mut turn.op else {
        unreachable!()
    };
    params.rotate.center = Vec3::new_unchecked(-10.0, 15.0, 12.5);
    params.rotate.axis = Vec3::new_unchecked(1.0, 0.0, 0.0);
    append(&mut rt, vec![turn]).await;
    assert!((mass(&wm, c.body).await - before).abs() < 1e-6);
    face_at(&wm, &rt, c.body, TIP).await; // now prong R's tip
    rebind_if_owed(&mut rt).await.expect("owed");
    assert!(!bound(&wm, &rt, c.body, &c.tip).await);
    assert_eq!(saved_flags(&mut rt, &[&c.tip]), [true]);
    wm.shutdown().await;
}

async fn mass(wm: &WorkerManager, body: BodyId) -> f64 {
    wm.query_mass_properties(body, body.to_string())
        .await
        .unwrap()
        .volume
}

/// Two U prisms: whatever happens to the first, the second's anchor is proven
/// current and still decides its own twin, across a checkpoint base and an
/// upstream content edit of the first.
#[tokio::test]
async fn an_untouched_body_keeps_its_fresh_anchor() {
    let Some(bin) = real_worker() else { return };
    let (wm, mut rt) = fresh(&bin).await;
    let c = coloured_u_prism(&wm, &mut rt).await;
    let second = SketchId(Uuid::from_u128(0x5422));
    append(
        &mut rt,
        vec![
            sketch_record(0xB00, &shifted_u_sketch(second, 0x54220, 100.0)),
            extrude_record(0xB01, second, 25.0),
        ],
    )
    .await;
    assert_eq!(
        rebind_if_owed(&mut rt).await,
        Some((2, 0)),
        "an appended new body changes no existing one"
    );
    let other = rt
        .head_body_ids()
        .into_iter()
        .find(|id| *id != c.body)
        .unwrap();
    let at = [-20.0, 105.0, 12.5];
    let key = face_at(&wm, &rt, other, at).await;
    let far = colour(&mut rt, other, key, at).await;
    assert_eq!(saved_flags(&mut rt, &[&c.tip, &far]), [false, false]);

    rt.take_checkpoint_at_head().await;
    append(&mut rt, vec![transform_record(MOVE, c.body, -20.0, 0.0)]).await;
    assert!(rt.last_regen_used_checkpoint());
    // The restored partition still tracks the tip and OCCT history follows it, so
    // the id is bound without the ladder: to the moved tip, never to the twin.
    assert_eq!(rebind_if_owed(&mut rt).await, Some((3, 0)));
    assert!(bound(&wm, &rt, other, &far).await);
    let moved = centre(&wm, &rt, c.body, &c.tip).await;
    assert!((moved[1] + 15.0).abs() < 1e-6, "{moved:?}");
    assert_eq!(saved_flags(&mut rt, &[&c.tip, &far]), [true, false]);

    edit_depth(&mut rt).await;
    assert_eq!(rebind_if_owed(&mut rt).await, Some((2, 1)));
    assert!(bound(&wm, &rt, other, &far).await);
    assert_eq!(saved_flags(&mut rt, &[&c.tip, &far]), [true, false]);

    // A worker that lost everything replays the same records: still proven.
    assert!(replay(&mut rt).await.published());
    assert_eq!(rebind_if_owed(&mut rt).await, Some((2, 1)));
    assert!(bound(&wm, &rt, other, &far).await);
    wm.shutdown().await;
}
