//! ONECAD-372: a rename follows its variable into sketch dimensions.

use super::*;

const BASE: u128 = 0x6000;

fn dimension(sketch: &Sketch) -> Scalar {
    let width = ConstraintId(Uuid::from_u128(BASE + 0x40 + 10));
    let value = sketch.get_constraint(width).unwrap().value();
    value.unwrap().clone()
}

fn live(rt: &DocumentRuntime, sid: SketchId) -> Scalar {
    dimension(&rt.sketch_snapshot(sid, "test").unwrap())
}

fn rename(rt: &mut DocumentRuntime, from: &str, to: &str) -> Result<(), String> {
    let variable = rt.variables_table().get(from).unwrap().id;
    rt.apply(EditCommand::RenameVariable {
        variable,
        name: to.into(),
    })
    .map(drop)
    .map_err(|error| error.to_string())
}

/// A 20 x 20 profile whose width is `width * 2`, extruded by `width`.
async fn bound_model(wm: &WorkerManager) -> (DocumentRuntime, SketchId) {
    let mut rt = runtime_over(wm);
    let sid = SketchId(Uuid::from_u128(0xBEF));
    let (_, width) = var("width", 10.0);
    rt.apply(EditCommand::AddVariable { variable: width })
        .unwrap();
    let sketch = rect_sketch(sid, BASE, 0.0, 0.0, 15.0, 20.0);
    rt.apply(EditCommand::AddSketch { sketch }).unwrap();
    rt.enter_sketch(sid).await.unwrap();
    let dimension = ConstraintId(Uuid::from_u128(BASE + 0x40 + 10));
    let (admission, _) = rt
        .set_sketch_dimension_with_outcome(sid, dimension, Scalar::with_expr(0.0, "width * 2"))
        .await
        .unwrap();
    assert!(admission.accepted);
    rt.finish_sketch(sid).await.unwrap();
    add_op(
        &mut rt,
        extrude_record_bound(EXTRUDE_REC, sid, 10.0, "width"),
    );
    let _ = published(&regen_all(&mut rt).await, "bound model");
    (rt, sid)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_keeps_sketch_and_feature_bound_through_history_and_reopen() {
    let Some(bin) = real_worker() else { return };
    let wm = spawn_worker(bin).await;
    let (mut rt, sid) = bound_model(&wm).await;
    let body = body_of(EXTRUDE_REC);
    let volume = exact_volume(&wm, body).await;
    assert!((volume - 4000.0).abs() < 1e-6, "{volume}");
    let solve = |rt: &DocumentRuntime| {
        let row = rt.projection().sketches[&sid.to_string()].clone();
        assert!(row
            .solve_geometry_token
            .is_none_or(|t| t == row.geometry_token));
        (row.dof, row.status)
    };
    let solved = solve(&rt);
    assert_eq!(solved.0, Some(0));

    rename(&mut rt, "width", "w").unwrap();
    let bound = |text| Scalar::with_expr(20.0, text);
    assert_eq!(live(&rt, sid), bound("w * 2"));
    assert_eq!(solve(&rt), solved, "a rename moves no solved geometry");
    let _ = published(&regen_all(&mut rt).await, "renamed");
    assert!((exact_volume(&wm, body).await - volume).abs() < 1e-9);

    rt.undo().unwrap();
    assert_eq!(live(&rt, sid), bound("width * 2"));
    assert_eq!(solve(&rt), solved);
    rt.redo().unwrap().unwrap();
    assert_eq!(live(&rt, sid), bound("w * 2"));

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("renamed.onecad");
    rt.save(&path, save_meta()).unwrap();
    let saved = ContainerReader::open(&path).unwrap();
    assert_eq!(
        dimension(saved.document().sketch(sid).unwrap()),
        bound("w * 2")
    );
    assert_eq!(saved_extrude_distance(&path), (10.0, Some("w".into())));
    wm.shutdown().await;
}

/// The open visit holds its entry snapshot and squashes only its own edits, so a
/// rename in between would leave Cancel unable to discard. It is refused instead.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rename_waits_for_the_open_sketch() {
    let Some(bin) = real_worker() else { return };
    let wm = spawn_worker(bin).await;
    let (mut rt, sid) = bound_model(&wm).await;
    rt.enter_sketch(sid).await.unwrap();
    let before = (
        rt.sketch_snapshot(sid, "test").unwrap(),
        rt.revision(),
        rt.undo_depth(),
    );
    let error = rename(&mut rt, "width", "w").unwrap_err();
    assert!(error.contains("open sketch"), "{error}");
    let variable = rt.variables_table().get("width").unwrap().id;
    let name = "w".to_string();
    rt.apply_transaction(
        "Rename",
        vec![EditCommand::RenameVariable { variable, name }],
    )
    .expect_err("a transaction is no way around it");
    assert_eq!(
        (
            rt.sketch_snapshot(sid, "test").unwrap(),
            rt.revision(),
            rt.undo_depth()
        ),
        before
    );

    assert!(rt.cancel_sketch(sid, true).await.unwrap().discarded);
    rename(&mut rt, "width", "w").unwrap();
    assert_eq!(live(&rt, sid), Scalar::with_expr(20.0, "w * 2"));
    wm.shutdown().await;
}
