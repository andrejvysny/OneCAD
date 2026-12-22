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

const BLUE: [u8; 4] = [0, 0, 255, 255];

/// A U plate (30 × 20, notch 10 × 10). SketchPlane XY maps sketch X → world +Y
/// and sketch Y → world −X, so both prong tips and the notch floor face world −X:
/// congruent descriptor twins that only a stored anchor separates.
fn u_sketch(sid: SketchId) -> Sketch {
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
    let e = |n: usize| EntityId(Uuid::from_u128(0x5370 + n as u128));
    let mut sk = Sketch::on_world_plane(sid, "U", WorldPlane::XY);
    for (i, [x, y]) in corners.iter().enumerate() {
        let point = SketchEntity::point(e(i), Vec2::new_unchecked(*x, *y), false, false);
        sk.add_entity(point).unwrap();
    }
    for i in 0..corners.len() {
        let line = SketchEntity::line(e(0x40 + i), e(i), e((i + 1) % corners.len()), false);
        sk.add_entity(line).unwrap();
    }
    sk
}

/// Prong L's tip and the top cap, both picked at an on-face point at depth 25.
const TIP: [f64; 3] = [-20.0, 5.0, 12.5];
const CAP: [f64; 3] = [-10.0, 15.0, 25.0];
const CAP_PICK: [f64; 3] = [-5.0, 5.0, 25.0];

struct Coloured {
    body: BodyId,
    tip: ElementId,
    cap: ElementId,
}

async fn face_at(wm: &WorkerManager, rt: &DocumentRuntime, body: BodyId, at: [f64; 3]) -> TopoKey {
    let snapshot = rt.head_snapshot_id().unwrap();
    for n in 1..=16 {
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

async fn promote(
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
    assert_eq!(rebind_if_owed(&mut rt).await, Some((1, 1)));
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
    cold.shutdown().await;
}
