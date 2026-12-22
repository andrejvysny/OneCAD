//! Checkpoint integration gate (SCHEMA §7.7) against the REAL C++ OCCT worker,
//! driven through the app's [`DocumentRuntime`] like `wire_contract.rs`.
//!
//! Proves the checkpoint round-trip end-to-end:
//!   * a save mints a checkpoint of the head (SaveCheckpoint) into the cache;
//!   * a later edit at/after the checkpoint step regens **incrementally** — the
//!     planner selects the checkpoint, the executor drives RestoreCheckpoint + an
//!     incremental plan — and the final bodies/geometry-signature are **IDENTICAL**
//!     to a forced from-0 replay of the same document (the determinism cross-check);
//!   * checkpoints are **in-session only** (SCHEMA §7.7 V2): never written to the
//!     `.onecad` container, never loaded from one (legacy containers included), and a
//!     restore the worker cannot serve degrades to a from-0 replay that PUBLISHES;
//!   * the in-memory ladder is bounded and truncation-evicted on edit.
//!
//! REQUIRE_WORKER-guarded (CI hard-fails without a worker; local dev skips cleanly).

use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use onecad_core::document::record::{
    BooleanMode, ExtrudeMode, ExtrudeParams, KnownOperation, Operation, OperationRecord, PlaneKind,
    SketchOpParams, SketchPlaneRef,
};
use onecad_core::document::refs::SketchRegionRef;
use onecad_core::document::variables::Scalar;
use onecad_core::edit::EditCommand;
use onecad_core::ids::{ConstraintId, EntityId, RecordId, RegionId, SketchId};
use onecad_core::io::container::SaveMeta;
use onecad_core::math::{Vec2, Vec3};
use onecad_core::regen::{
    CancelToken, CheckpointId, CheckpointRef, GeometryEngine, Lod, ModelSnapshot, Outcome,
    RegenRequest, RestoreRequest,
};
use onecad_core::sketch::{Constraint, CurvePosition, Sketch, SketchEntity, WorldPlane};

use onecad_app::document_runtime::{DocumentRuntime, RegenReport};
use onecad_app::worker::manager::{SupervisorConfig, WorkerState};
use onecad_app::worker::{resolve_worker_path, MeshProvider, SolverEngine, WorkerManager};

#[path = "checkpoints/retention.rs"]
mod retention;
#[path = "checkpoints/status_retention.rs"]
mod status_retention;

// ─────────────────────────────────────────────────────────────────────────────
// Harness (mirrors wire_contract.rs)
// ─────────────────────────────────────────────────────────────────────────────

fn real_worker() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("ONECAD_WORKER_PATH") {
        let path = PathBuf::from(&p);
        assert!(
            path.is_file(),
            "ONECAD_WORKER_PATH={p:?} set but no binary there"
        );
        return Some(path);
    }
    if let Some(path) = resolve_worker_path() {
        return Some(path);
    }
    assert!(
        std::env::var("ONECAD_REQUIRE_WORKER").as_deref() != Ok("1"),
        "ONECAD_REQUIRE_WORKER=1 but no worker binary resolved (CI must hard-fail here)"
    );
    None
}

async fn spawn_worker(bin: PathBuf) -> WorkerManager {
    let wm = WorkerManager::spawn(SupervisorConfig::production(bin));
    assert!(
        wm.wait_ready(Duration::from_secs(10)).await,
        "worker must connect + OpenSession"
    );
    wm
}

fn runtime_over(wm: &WorkerManager) -> DocumentRuntime {
    let engine: Arc<dyn GeometryEngine> = Arc::new(wm.clone());
    let meshes: Arc<dyn MeshProvider> = Arc::new(wm.clone());
    let solver: Arc<dyn SolverEngine> = Arc::new(wm.clone());
    DocumentRuntime::new_blank(engine, meshes, solver)
}

fn add_op(rt: &mut DocumentRuntime, record: OperationRecord) {
    rt.apply(EditCommand::AddOperation {
        record,
        at_cursor: true,
    })
    .expect("AddOperation");
}

async fn regen(rt: &mut DocumentRuntime, from: usize) -> RegenReport {
    rt.run_regen(RegenRequest::ToEnd { from }, CancelToken::new())
        .await
}

fn published<'a>(report: &'a RegenReport, what: &str) -> &'a Arc<ModelSnapshot> {
    match &report.outcome {
        Outcome::Published(s) => s,
        other => panic!("{what}: expected Published, got {other:?}"),
    }
}

/// The (geometry signature, body count) a published regen settled on — the pair the
/// determinism cross-check compares.
fn head_geometry(report: &RegenReport, what: &str) -> (String, usize) {
    let snap = published(report, what);
    let sig = snap
        .signatures
        .as_ref()
        .map(|s| s.geometry.as_str().to_string())
        .unwrap_or_default();
    (sig, snap.bodies.len())
}

// ─────────────────────────────────────────────────────────────────────────────
// Sketch + op record builders (a fully-constrained rectangle, as wire_contract)
// ─────────────────────────────────────────────────────────────────────────────

fn xy_plane_ref() -> SketchPlaneRef {
    SketchPlaneRef {
        kind: PlaneKind::Xy,
        origin: Vec3::new_unchecked(0.0, 0.0, 0.0),
        x_axis: Vec3::new_unchecked(0.0, 1.0, 0.0),
        y_axis: Vec3::new_unchecked(-1.0, 0.0, 0.0),
        normal: Vec3::new_unchecked(0.0, 0.0, 1.0),
        extra: Default::default(),
    }
}

fn rect_sketch(sid: SketchId, base: u128, x0: f64, y0: f64, w: f64, h: f64) -> Sketch {
    let e = |n: u128| EntityId(Uuid::from_u128(base + n));
    let c = |n: u128| ConstraintId(Uuid::from_u128(base + 0x40 + n));
    let (p0s, p0e) = (e(0), e(1));
    let (p1s, p1e) = (e(2), e(3));
    let (p2s, p2e) = (e(4), e(5));
    let (p3s, p3e) = (e(6), e(7));
    let (l0, l1, l2, l3) = (e(0x10), e(0x11), e(0x12), e(0x13));
    let mut sk = Sketch::on_world_plane(sid, "Rect", WorldPlane::XY);
    let pt = |sk: &mut Sketch, id, x, y| {
        sk.add_entity(SketchEntity::point(
            id,
            Vec2::new_unchecked(x, y),
            false,
            false,
        ))
        .unwrap();
    };
    pt(&mut sk, p0s, x0, y0);
    pt(&mut sk, p0e, x0 + w, y0);
    pt(&mut sk, p1s, x0 + w, y0);
    pt(&mut sk, p1e, x0 + w, y0 + h);
    pt(&mut sk, p2s, x0 + w, y0 + h);
    pt(&mut sk, p2e, x0, y0 + h);
    pt(&mut sk, p3s, x0, y0 + h);
    pt(&mut sk, p3e, x0, y0);
    sk.add_entity(SketchEntity::line(l0, p0s, p0e, false))
        .unwrap();
    sk.add_entity(SketchEntity::line(l1, p1s, p1e, false))
        .unwrap();
    sk.add_entity(SketchEntity::line(l2, p2s, p2e, false))
        .unwrap();
    sk.add_entity(SketchEntity::line(l3, p3s, p3e, false))
        .unwrap();
    let coincident = |sk: &mut Sketch, id, a, b| {
        sk.add_constraint(Constraint::Coincident {
            id,
            point1: a,
            point2: b,
            point1_position: CurvePosition::Arbitrary,
            point2_position: CurvePosition::Arbitrary,
        })
        .unwrap();
    };
    coincident(&mut sk, c(1), p0e, p1s);
    coincident(&mut sk, c(2), p1e, p2s);
    coincident(&mut sk, c(3), p2e, p3s);
    coincident(&mut sk, c(4), p3e, p0s);
    sk.add_constraint(Constraint::Horizontal { id: c(5), line: l0 })
        .unwrap();
    sk.add_constraint(Constraint::Horizontal { id: c(6), line: l2 })
        .unwrap();
    sk.add_constraint(Constraint::Vertical { id: c(7), line: l1 })
        .unwrap();
    sk.add_constraint(Constraint::Vertical { id: c(8), line: l3 })
        .unwrap();
    sk.add_constraint(Constraint::Fixed {
        id: c(9),
        point: p0s,
        point_position: CurvePosition::Arbitrary,
        at: Vec2::new_unchecked(x0, y0),
    })
    .unwrap();
    sk.add_constraint(Constraint::HorizontalDistance {
        id: c(10),
        point1: p0s,
        point1_position: CurvePosition::Arbitrary,
        point2: p0e,
        point2_position: CurvePosition::Arbitrary,
        value: Scalar::new(w),
    })
    .unwrap();
    sk.add_constraint(Constraint::VerticalDistance {
        id: c(11),
        point1: p1s,
        point1_position: CurvePosition::Arbitrary,
        point2: p1e,
        point2_position: CurvePosition::Arbitrary,
        value: Scalar::new(h),
    })
    .unwrap();
    sk
}

fn sketch_record(rec: u128, sk: &Sketch) -> OperationRecord {
    let (_plane, entities, constraints) = onecad_app::worker::wire::sketch_wire(sk);
    let params = SketchOpParams {
        sketch: sk.id,
        plane: xy_plane_ref(),
        entities: entities.as_array().cloned().unwrap_or_default(),
        constraints: constraints.as_array().cloned().unwrap_or_default(),
        host_face: None,
        extra: Default::default(),
    };
    OperationRecord::new(
        RecordId(Uuid::from_u128(rec)),
        0,
        "Sketch",
        Operation::Known(KnownOperation::Sketch(params)),
    )
}

fn extrude_record(rec: u128, sketch: SketchId, dist: f64) -> OperationRecord {
    let params = ExtrudeParams {
        profile: Some(SketchRegionRef {
            sketch,
            region: RegionId::new(""),
            region_identity_version: None,
            region_anchor: None,
            extra: Default::default(),
        }),
        distance: Scalar::new(dist),
        draft_angle_deg: Scalar::new(0.0),
        mode: ExtrudeMode::Blind,
        boolean_mode: BooleanMode::NewBody,
        target_body: None,
        target_face: None,
        two_directions: false,
        mode2: ExtrudeMode::Blind,
        distance2: Scalar::new(0.0),
        target_face2: None,
        extra: Default::default(),
    };
    OperationRecord::new(
        RecordId(Uuid::from_u128(rec)),
        0,
        "Extrude",
        Operation::Known(KnownOperation::Extrude(params)),
    )
}

// Fixed record ids for the 4-op history: sketch A, extrude A, sketch B, extrude B.
const SK_A: u128 = 0xA00;
const EX_A: u128 = 0xA01;
const SK_B: u128 = 0xB00;
const EX_B: u128 = 0xB01;
const SK_C: u128 = 0xC00;
const EX_C: u128 = 0xC01;

/// Builds the box-A prefix (sketch + extrude) into `rt`.
fn build_prefix(rt: &mut DocumentRuntime) {
    let sa = SketchId(Uuid::from_u128(0xA));
    add_op(
        rt,
        sketch_record(SK_A, &rect_sketch(sa, 0x1000, 0.0, 0.0, 40.0, 20.0)),
    );
    add_op(rt, extrude_record(EX_A, sa, 25.0));
}

/// Appends the box-B suffix (a second independent NewBody).
fn build_suffix(rt: &mut DocumentRuntime) {
    let sb = SketchId(Uuid::from_u128(0xB));
    add_op(
        rt,
        sketch_record(SK_B, &rect_sketch(sb, 0x2000, 60.0, 0.0, 30.0, 15.0)),
    );
    add_op(rt, extrude_record(EX_B, sb, 25.0));
}

/// Appends a third independent NewBody (box C) — the "append after reopen" edit.
fn build_third(rt: &mut DocumentRuntime) {
    let sc = SketchId(Uuid::from_u128(0xC));
    add_op(
        rt,
        sketch_record(SK_C, &rect_sketch(sc, 0x3000, 120.0, 0.0, 20.0, 20.0)),
    );
    add_op(rt, extrude_record(EX_C, sc, 25.0));
}

/// The archive entry names of a `.onecad` container (zip order).
fn zip_entry_names(path: &Path) -> Vec<String> {
    let bytes = std::fs::read(path).unwrap();
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    (0..archive.len())
        .map(|i| archive.by_index(i).unwrap().name().to_string())
        .collect()
}

/// Asserts the container carries NO `checkpoints/` cache entries — the V2
/// in-session-only policy (SCHEMA §7.7): the app never WRITES the cache.
fn assert_no_checkpoint_entries(path: &Path, what: &str) {
    let names = zip_entry_names(path);
    let found: Vec<&String> = names
        .iter()
        .filter(|n| n.starts_with("checkpoints/"))
        .collect();
    assert!(
        found.is_empty(),
        "{what}: container must carry no checkpoint cache (in-session-only policy), got {found:?} \
         in {names:?}"
    );
}

/// `(vertexCount, bboxMaxZ)` off a MESH1 header (mesh_format.md §2: `vertexCount`
/// at 0x08, `bboxMaxZ` as an f32 at 0x34, all little-endian).
fn mesh_max_z(blob: &[u8]) -> f32 {
    assert!(
        blob.len() >= 64,
        "MESH1 header is 64 bytes, got {}",
        blob.len()
    );
    f32::from_le_bytes(blob[0x34..0x38].try_into().unwrap())
}

/// SCHEMA §7.7 (kernel-hardening WP-H): a `RestoreCheckpoint` installs its state
/// into the worker's RESTORED-BASE SLOT and leaves the head alone. The whole
/// lifetime of that slot, in one test:
///
///   * after the restore the head's `snapshotId` has NOT moved, `hasRestoredBase`
///     is true, and a reader still sees the head's geometry — before WP-H the
///     restore rolled the live head back, so a mesh request between the restore and
///     the plan served rolled-back geometry Rust did not believe was current
///     (finding session-executor-2);
///   * after the incremental plan that consumes the base is accepted, the slot is
///     empty and the head has moved to the plan's snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_leaves_head_untouched_until_the_plan() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let wm = spawn_worker(bin).await;
    let mut rt = runtime_over(&wm);

    // ── box A at head, then a checkpoint of it (step 1 = the extrude) ──────────
    build_prefix(&mut rt);
    let report = regen(&mut rt, 0).await;
    let snap = published(&report, "box A");
    assert_eq!(snap.bodies.len(), 1, "box A is one body");
    let body = snap.bodies[0].body;
    rt.take_checkpoint_at_head().await;
    assert_eq!(
        rt.checkpoint_count(),
        1,
        "a checkpoint was taken at the head"
    );

    let head_before = wm.get_worker_head().await.expect("head before the restore");
    assert!(
        !head_before.has_restored_base,
        "no restore has happened yet, so the slot must be empty"
    );
    let mesh_before = wm
        .fetch_mesh(body, Lod::Coarse, head_before.snapshot_id)
        .await
        .expect("Tessellate the head");
    assert!(
        (mesh_max_z(&mesh_before) - 25.0).abs() < 0.01,
        "sanity: box A is 25 mm tall, got bboxMaxZ={}",
        mesh_max_z(&mesh_before)
    );

    // ── the restore, and NOTHING else: no plan consumes it yet ─────────────────
    let artifacts = wm
        .save_checkpoint(1, &[])
        .await
        .expect("SaveCheckpoint at the box-A head");
    let restore = wm
        .restore_checkpoint(RestoreRequest {
            checkpoint: CheckpointRef {
                step_index: 1,
                checkpoint_id: CheckpointId::new("wp_h_slot_1"),
            },
            expected_history_prefix_hash: artifacts.history_prefix_hash.clone(),
            worker_epoch: wm.epoch(),
            artifacts: Some(artifacts),
        })
        .await
        .expect("RestoreCheckpoint");
    assert!(
        restore.restored && !restore.drift_detected,
        "precondition: the checkpoint must restore cleanly, got {restore:?}"
    );

    let head_after = wm.get_worker_head().await.expect("head after the restore");
    eprintln!(
        "restore slot: head snapshotId {} -> {} (restore echoed {}), hasRestoredBase {} -> {}",
        head_before.snapshot_id.0,
        head_after.snapshot_id.0,
        restore.snapshot_id.0,
        head_before.has_restored_base,
        head_after.has_restored_base
    );
    assert_eq!(
        head_after.snapshot_id, head_before.snapshot_id,
        "a restore installs a BASE; only AcceptPrepared moves the head"
    );
    assert_eq!(
        restore.snapshot_id, head_before.snapshot_id,
        "the restore result echoes the UNCHANGED head (SCHEMA §7.7, WP-H)"
    );
    assert!(
        head_after.has_restored_base,
        "the restored base is pending until the plan that names it"
    );
    let mesh_after = wm
        .fetch_mesh(body, Lod::Coarse, head_after.snapshot_id)
        .await
        .expect("Tessellate right after the restore");
    assert!(
        (mesh_max_z(&mesh_after) - mesh_max_z(&mesh_before)).abs() < 0.01,
        "a reader between the restore and the plan still sees the HEAD: bboxMaxZ {} vs {}",
        mesh_max_z(&mesh_after),
        mesh_max_z(&mesh_before)
    );

    // ── the incremental plan consumes the base; the accept publishes it ────────
    build_suffix(&mut rt);
    let inc = regen(&mut rt, 2).await;
    assert!(
        rt.last_regen_used_checkpoint(),
        "the incremental regen must take the RestoreCheckpoint + baseCheckpoint path"
    );
    let (_sig, bodies) = head_geometry(&inc, "incremental over the restored base");
    assert_eq!(bodies, 2, "box A + box B");

    let head_published = wm.get_worker_head().await.expect("head after the accept");
    eprintln!(
        "after the plan: head snapshotId {}, hasRestoredBase {}",
        head_published.snapshot_id.0, head_published.has_restored_base
    );
    assert!(
        !head_published.has_restored_base,
        "AcceptPrepared of the plan that used the base drops the slot"
    );
    assert_ne!(
        head_published.snapshot_id, head_before.snapshot_id,
        "the head moved at the accept, not at the restore"
    );

    wm.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_incremental_matches_from_zero_and_stays_in_session() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };

    // ── (1) Baseline: the from-0 replay of the FULL 4-op document (own worker, so
    //        the worker session never cross-contaminates the incremental path) ──────
    let (base_sig, base_bodies) = {
        let wm_base = spawn_worker(bin.clone()).await;
        let mut rt = runtime_over(&wm_base);
        build_prefix(&mut rt);
        build_suffix(&mut rt);
        let report = regen(&mut rt, 0).await;
        let g = head_geometry(&report, "from-0 baseline");
        wm_base.shutdown().await;
        g
    };
    assert_eq!(base_bodies, 2, "baseline: box A + box B");

    // ── (2) Incremental: box A → checkpoint (via save) → add box B → regen from 2 ──
    let wm = spawn_worker(bin.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("ckpt.onecad");
    let mut rt = runtime_over(&wm);
    build_prefix(&mut rt);
    let report = regen(&mut rt, 0).await; // publish box A at head (step 1)
    let _ = published(&report, "box A");

    // Save → mints a checkpoint of the head (step 1) into the IN-SESSION cache.
    rt.take_checkpoint_at_head().await;
    assert_eq!(
        rt.checkpoint_count(),
        1,
        "a checkpoint was taken at the head"
    );
    rt.save(&path, save_meta()).expect("save with checkpoint");

    // Add box B (steps 2,3) and regen from step 2 — the checkpoint at step 1 is
    // at/below the dirty floor, so the planner accelerates the base.
    build_suffix(&mut rt);
    let inc_report = regen(&mut rt, 2).await;
    assert!(
        rt.last_regen_used_checkpoint(),
        "the incremental regen selected the step-1 checkpoint (RestoreCheckpoint path)"
    );
    let (inc_sig, inc_bodies) = head_geometry(&inc_report, "incremental");
    assert!(
        rt.projection()
            .features
            .iter()
            .all(|feature| feature.status == onecad_app::dto::FeatureStatus::Ok),
        "checkpoint reuse must preserve every applied prefix feature status: {:?}",
        rt.projection().features
    );

    // ── (3) The determinism cross-check: incremental == forced from-0 ──────────
    assert_eq!(inc_bodies, base_bodies, "incremental body count == from-0");
    assert_eq!(
        inc_sig, base_sig,
        "incremental geometry signature IDENTICAL to the from-0 replay (RestoreCheckpoint + \
         incremental plan produce the same head)"
    );

    // ── (4) Policy: the checkpoint is IN-SESSION ONLY — never written to the
    //        container, never reloaded on open (SCHEMA §7.7 V2) ───────────────────
    assert_no_checkpoint_entries(&path, "save with an in-session checkpoint");
    let engine: Arc<dyn GeometryEngine> = Arc::new(wm.clone());
    let meshes: Arc<dyn MeshProvider> = Arc::new(wm.clone());
    let solver: Arc<dyn SolverEngine> = Arc::new(wm.clone());
    let reopened = DocumentRuntime::open(&path, engine, meshes, solver).expect("reopen container");
    assert!(reopened
        .projection()
        .features
        .iter()
        .all(|feature| feature.status == onecad_app::dto::FeatureStatus::Dirty));
    assert_eq!(
        reopened.checkpoint_count(),
        0,
        "a reopened document starts with an EMPTY cache — the worker's restore map is \
         in-session, so a persisted checkpoint could only ever answer restored:false"
    );

    wm.shutdown().await;
    eprintln!(
        "checkpoint PASS: incremental sig {inc_sig} == from-0 {base_sig}, {inc_bodies} bodies, \
         checkpoint stayed in-session"
    );
}

fn save_meta() -> SaveMeta {
    SaveMeta {
        app_version: "0.1.0-test".into(),
        occt_fingerprint: None,
        created: "2026-07-19T00:00:00Z".into(),
        modified: "2026-07-19T00:00:00Z".into(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// M5b drill 3a: worker restart with a checkpoint present → from-0 replay converges
// ─────────────────────────────────────────────────────────────────────────────

/// A checkpoint exists in the Rust cache when the worker is killed. The
/// [`WorkerManager`] restarts it (fresh process — its in-session checkpoint map is
/// now empty, `Session.h`), and the restart-hook replay (SCHEMA §8: from-0)
/// converges to the correct head. Per **Invariant 7** the from-0 replay does **not**
/// consult the now-worker-less checkpoint — correctness never depends on the cache —
/// yet the head is exactly right.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_present_worker_restart_replays_and_converges() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let wm = spawn_worker(bin.clone()).await;
    let mut rt = runtime_over(&wm);

    // Box A → regen → checkpoint at head (step 1): the checkpoint now lives in the
    // Rust cache AND the worker's in-session map.
    build_prefix(&mut rt);
    let r = regen(&mut rt, 0).await;
    let _ = published(&r, "box A");
    rt.take_checkpoint_at_head().await;
    assert_eq!(
        rt.checkpoint_count(),
        1,
        "checkpoint minted before the crash"
    );

    // Append box B — the head the post-restart replay must converge to.
    build_suffix(&mut rt);

    // Kill the worker: a graceful Shutdown makes the child exit; the supervisor
    // detects the death and restarts it (a brand-new process). The Rust checkpoint
    // cache survives; the worker's in-session checkpoint does not.
    let epoch_before = wm.epoch().0;
    wm.shutdown().await;
    let mut restarted = false;
    for _ in 0..200 {
        if wm.epoch().0 > epoch_before && wm.state() == WorkerState::Ready {
            restarted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        restarted,
        "worker restarted after the kill (epoch bumped + Ready)"
    );

    // Exactly what the WorkerManager restart hook does (SCHEMA §8 crash → restart +
    // replay): adopt the new epoch, then replay from 0.
    rt.on_worker_restart(wm.epoch());
    let replay = regen(&mut rt, 0).await;

    // Invariant 7: the from-0 restart replay rebuilds from the EMPTY base and never
    // touches the stale checkpoint, yet converges to the correct head.
    assert!(
        !rt.last_regen_used_checkpoint(),
        "the from-0 restart replay bypasses the stale checkpoint (Invariant 7)"
    );
    let snap = published(&replay, "post-restart replay");
    assert_eq!(
        snap.bodies.len(),
        2,
        "converged to the correct head (box A + box B) after the restart"
    );
    assert_eq!(
        rt.checkpoint_count(),
        1,
        "the Rust checkpoint cache survived the worker restart"
    );

    wm.shutdown().await;
    eprintln!(
        "restart drill PASS: from-0 replay converged to 2 bodies with a stale checkpoint present"
    );
}

/// Lowercase-hex SHA-256 (the container's content-hash convention).
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

// ─────────────────────────────────────────────────────────────────────────────
// VF-B3 — the reopen→append wedge and its in-session twin
// ─────────────────────────────────────────────────────────────────────────────

/// Injects a hand-authored `checkpoints/<step>.json` cache entry (plus its manifest
/// row) into an existing container — a **legacy** container written by the pre-V2
/// policy. Every other entry is preserved verbatim.
fn inject_checkpoint_cache(path: &Path, step: usize, json: &[u8]) {
    let bytes = std::fs::read(path).unwrap();
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut entries: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..archive.len() {
        let mut f = archive.by_index(i).unwrap();
        if f.is_dir() {
            continue;
        }
        let name = f.name().to_string();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        entries.push((name, buf));
    }
    drop(archive);

    let cp_name = format!("checkpoints/{step}.json");
    for (name, buf) in &mut entries {
        if name == "manifest.json" {
            let mut m: serde_json::Value = serde_json::from_slice(buf).unwrap();
            m["entries"]
                .as_array_mut()
                .expect("manifest entries")
                .push(serde_json::json!({
                    "path": cp_name,
                    "sha256": sha256_hex(json),
                }));
            *buf = serde_json::to_vec(&m).unwrap();
        }
    }
    entries.push((cp_name, json.to_vec()));

    let out = std::fs::File::create(path).unwrap();
    let mut zip = ZipWriter::new(out);
    for (name, buf) in entries {
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        zip.start_file(&name, opts).unwrap();
        zip.write_all(&buf).unwrap();
    }
    zip.finish().unwrap();
}

/// Worker checkpoint restore is **in-session-map only** (`Session.cpp`): a restarted
/// worker holds no checkpoints, answers `restored:false`, and the executor takes the
/// Invariant-7 `RetryFromZero` fallback. That retry replays the WHOLE prefix —
/// including the ops the narrow incremental plan never listed — so the D1 adoption
/// guard must derive its known-op set from the request it is validating, not from the
/// plan its engine was constructed for. Otherwise every pre-checkpoint `NewBody` id
/// reads as a "D1 malformation" and the regen hard-fails (VF-B3c).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_failure_retries_from_zero_and_publishes() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let wm = spawn_worker(bin.clone()).await;
    let mut rt = runtime_over(&wm);

    // Box A (steps 0,1) → regen → checkpoint at the head (step 1).
    build_prefix(&mut rt);
    let _ = published(&regen(&mut rt, 0).await, "box A");
    rt.take_checkpoint_at_head().await;
    assert_eq!(rt.checkpoint_count(), 1, "checkpoint minted at step 1");

    // Append box B (steps 2,3) — the incremental edit that will select the checkpoint.
    build_suffix(&mut rt);

    // Kill the worker: the restart is a brand-new process whose in-session checkpoint
    // map is EMPTY, so the restore below reports `restored:false`.
    let epoch_before = wm.epoch().0;
    wm.shutdown().await;
    let mut restarted = false;
    for _ in 0..200 {
        if wm.epoch().0 > epoch_before && wm.state() == WorkerState::Ready {
            restarted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(restarted, "worker restarted after the kill");
    // Adopt the new epoch first — otherwise the plan is rejected by fencing before it
    // ever reaches the restore path this test is about.
    rt.on_worker_restart(wm.epoch());

    // Regen from step 2: the planner SELECTS the step-1 checkpoint (its stored prefix
    // hash still matches), the worker cannot restore it, and the executor must retry
    // from 0 and PUBLISH.
    let report = regen(&mut rt, 2).await;
    assert!(
        rt.last_regen_used_checkpoint(),
        "precondition: the plan selected the checkpoint (the restore path is reached)"
    );
    let snap = published(&report, "restore-failure retry");
    assert_eq!(
        snap.bodies.len(),
        2,
        "the from-0 retry converged to box A + box B"
    );

    wm.shutdown().await;
    eprintln!("restore-failure PASS: restored:false → RetryFromZero → 2 bodies");
}

/// The VF-B3 headline: **save → reopen → add a feature** must regen. The container
/// carries no checkpoint cache at all under the V2 in-session-only policy, so the
/// fresh process plans from 0 and the append regens normally.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_then_append_regens_and_container_has_no_checkpoints() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("reopen.onecad");

    // ── Session 1: 4-op doc → regen → checkpoint at head → save ────────────────
    {
        let wm = spawn_worker(bin.clone()).await;
        let mut rt = runtime_over(&wm);
        build_prefix(&mut rt);
        build_suffix(&mut rt);
        let _ = published(&regen(&mut rt, 0).await, "boxes A+B");
        rt.take_checkpoint_at_head().await;
        assert_eq!(rt.checkpoint_count(), 1, "in-session checkpoint at step 3");
        rt.save(&path, save_meta()).expect("save");
        wm.shutdown().await;
    }
    assert_no_checkpoint_entries(&path, "explicit save");

    // ── Session 2: a fresh worker process reopens, replays, and APPENDS ────────
    let wm = spawn_worker(bin.clone()).await;
    let engine: Arc<dyn GeometryEngine> = Arc::new(wm.clone());
    let meshes: Arc<dyn MeshProvider> = Arc::new(wm.clone());
    let solver: Arc<dyn SolverEngine> = Arc::new(wm.clone());
    let mut rt = DocumentRuntime::open(&path, engine, meshes, solver).expect("reopen");
    assert_eq!(
        rt.checkpoint_count(),
        0,
        "a reopened document starts with an EMPTY checkpoint cache (in-session-only policy)"
    );

    let opened = regen(&mut rt, 0).await;
    assert_eq!(
        published(&opened, "open replay").bodies.len(),
        2,
        "the open replay rebuilds both boxes"
    );

    build_third(&mut rt);
    let appended = regen(&mut rt, 4).await;
    assert!(
        !rt.last_regen_used_checkpoint(),
        "nothing was loaded from the container, so the append plans from 0"
    );
    assert_eq!(
        published(&appended, "post-reopen append").bodies.len(),
        3,
        "the appended feature regens after a reopen (the VF-B3 wedge)"
    );

    wm.shutdown().await;
    eprintln!("reopen→append PASS: 3 bodies, container carries no checkpoint cache");
}

/// A **legacy** container (written before the in-session-only policy) still carries a
/// `checkpoints/` cache. Opening it must ignore that cache entirely — no restore of a
/// checkpoint no worker process holds, and therefore no wedge on the next append.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_container_checkpoint_cache_is_ignored() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("legacy.onecad");

    // ── Author a legacy container: a normal save + a hand-injected checkpoint cache
    //    built from a REAL SaveCheckpoint artifact set (exactly the V1 layout) ──────
    {
        let wm = spawn_worker(bin.clone()).await;
        let mut rt = runtime_over(&wm);
        build_prefix(&mut rt);
        build_suffix(&mut rt);
        let _ = published(&regen(&mut rt, 0).await, "boxes A+B");
        rt.save(&path, save_meta()).expect("save");
        let artifacts = wm
            .save_checkpoint(3, &[])
            .await
            .expect("SaveCheckpoint at head");
        let json = serde_json::to_vec(&artifacts).unwrap();
        wm.shutdown().await;
        inject_checkpoint_cache(&path, 3, &json);
    }
    let names = zip_entry_names(&path);
    assert!(
        names.iter().any(|n| n == "checkpoints/3.json"),
        "the legacy fixture really carries a checkpoint cache, got {names:?}"
    );

    // ── Open it: the cache is ignored, and the append regens ───────────────────
    let wm = spawn_worker(bin.clone()).await;
    let engine: Arc<dyn GeometryEngine> = Arc::new(wm.clone());
    let meshes: Arc<dyn MeshProvider> = Arc::new(wm.clone());
    let solver: Arc<dyn SolverEngine> = Arc::new(wm.clone());
    let mut rt = DocumentRuntime::open(&path, engine, meshes, solver).expect("reopen legacy");
    assert_eq!(
        rt.checkpoint_count(),
        0,
        "the legacy checkpoint cache is IGNORED, not adopted"
    );

    let _ = published(&regen(&mut rt, 0).await, "legacy open replay");
    build_third(&mut rt);
    let appended = regen(&mut rt, 4).await;
    assert_eq!(
        published(&appended, "legacy append").bodies.len(),
        3,
        "a legacy container appends + regens like any other"
    );

    // The next save drops the stale cache entry (the container shrinks).
    rt.save(&path, save_meta()).expect("resave");
    assert_no_checkpoint_entries(&path, "resave of a legacy container");

    wm.shutdown().await;
    eprintln!("legacy-container PASS: cache ignored, append regens, resave shrinks");
}

/// VF-B7 growth half: the in-memory ladder is **bounded** and the container never
/// grows a checkpoint section, no matter how many save cycles run. A rolled-back edit
/// then evicts the now-orphaned checkpoints above the dirty floor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_ladder_is_bounded_and_invalidated_on_edit() {
    let Some(bin) = real_worker() else {
        eprintln!("skip: no worker binary (set ONECAD_WORKER_PATH)");
        return;
    };
    let wm = spawn_worker(bin.clone()).await;
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("growth.onecad");
    let mut rt = runtime_over(&wm);

    // 12 × (append a feature → regen → checkpoint → save).
    for i in 0..12u128 {
        let sid = SketchId(Uuid::from_u128(0x100 + i));
        add_op(
            &mut rt,
            sketch_record(
                0x1_0000 + i * 2,
                &rect_sketch(
                    sid,
                    0x10_0000 + i * 0x100,
                    40.0 * (i as f64),
                    0.0,
                    10.0,
                    10.0,
                ),
            ),
        );
        add_op(&mut rt, extrude_record(0x1_0001 + i * 2, sid, 5.0));
        let from = (i as usize) * 2;
        let _ = published(&regen(&mut rt, from).await, "growth cycle");
        rt.take_checkpoint_at_head().await;
        rt.save(&path, save_meta()).expect("save");
        assert!(
            rt.checkpoint_count() <= 5,
            "cycle {i}: the ladder is bounded at 5, got {}",
            rt.checkpoint_count()
        );
        assert_no_checkpoint_entries(&path, &format!("cycle {i}"));
    }
    let steps = rt.checkpoint_steps();
    assert!(
        steps.contains(&23),
        "the head checkpoint (step 23) is always retained, got {steps:?}"
    );

    // Roll back 4 commands (the last two features), then branch with a new edit: the
    // checkpoints above the dirty floor are orphans and must be evicted.
    for _ in 0..4 {
        assert!(rt.undo().is_some(), "undo");
    }
    let sid = SketchId(Uuid::from_u128(0x200));
    add_op(
        &mut rt,
        sketch_record(
            0x2_0000,
            &rect_sketch(sid, 0x20_0000, 0.0, 200.0, 10.0, 10.0),
        ),
    );
    let steps = rt.checkpoint_steps();
    assert!(
        steps.iter().all(|&s| s < 20),
        "the branch edit at step 20 evicted every checkpoint at/above it, got {steps:?}"
    );

    wm.shutdown().await;
    eprintln!("bounded-growth PASS: ladder ≤5, container checkpoint-free, orphans evicted");
}
