//! Congruent faces in isolated component workers must obey the same veto as the root.
use super::super::refused_inputs::{shelled_prong, shift, sid};
use super::*;
use onecad_app::{api, error::ApiError};
use onecad_assembly::occurrence::ComponentDefId;
use onecad_core::edit::AssemblyEdit;

#[allow(dead_code)]
#[path = "../../native_plate_support/host.rs"]
mod host;

// The component API has one process-wide auxiliary worker slot.
static COMPONENT_LANE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn copy_root(rt: &mut DocumentRuntime) -> ComponentDefId {
    let id = ComponentDefId(Uuid::from_u128(0x547));
    rt.apply_assembly_edit(AssemblyEdit::CopyRoot {
        id,
        name: "U plate".into(),
    })
    .unwrap();
    id
}

async fn replay_component(path: &Path, id: ComponentDefId) -> Result<(), ApiError> {
    replay_with_root(path, id, None).await
}

async fn replay_with_root(
    path: &Path,
    id: ComponentDefId,
    repair: Option<RecordId>,
) -> Result<(), ApiError> {
    let _lane = COMPONENT_LANE.lock().await;
    let area = tempfile::tempdir().unwrap();
    let h = host::Harness::new(area.path()).await;
    let opened = api::open_assembly_document(
        &h.state,
        h.host.clone(),
        path.to_string_lossy().into_owned(),
        None,
    )
    .await
    .unwrap();
    assert!(
        h.state
            .readiness()
            .wait_ready(Duration::from_secs(15))
            .await
    );
    let root = h.projection().await;
    if let Some(record) = repair {
        let report = h.terminal(&root).await;
        assert_eq!(report.outcome, "published");
        assert!(report.failed_steps.is_empty());
        assert_eq!(report.repair_steps, [record.to_string()]);
    } else {
        h.settled(&root).await;
    }
    let result = api::regenerate_component(&h.state, &opened.runtime_session, id).await;
    h.close().await;
    result.map(|_| ())
}

fn stale(path: &Path, id: ComponentDefId, tip: &ElementId) -> bool {
    let file = ContainerReader::open(path).unwrap();
    file.document().definitions[&id]
        .elements
        .get(tip)
        .unwrap()
        .anchor_stale
}

#[tokio::test]
async fn embedded_move_cannot_rebind_the_opposite_tip_after_reopen() {
    let Some(bin) = real_worker() else { return };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("embedded.onecad");
    let (wm, mut root) = fresh(&bin).await;
    let c = coloured_u_prism(&wm, &mut root).await;
    root.save(&path, save_meta()).unwrap();
    wm.shutdown().await;
    let (worker, _) = fresh(&bin).await;
    let mut rt = reopen(&path, &worker);
    assert!(replay(&mut rt).await.published());
    let id = copy_root(&mut rt);
    rt.apply_assembly_edit(AssemblyEdit::EditDefinition {
        id,
        command: Box::new(EditCommand::AddOperation {
            record: transform_record(MOVE, c.body, -20.0, 0.0),
            at_cursor: true,
        }),
    })
    .unwrap();
    // Saving before the first replay loses the live translation proof. The
    // other prong is exactly at TIP and only an explicit refusal is safe.
    rt.save(&path, save_meta()).unwrap();
    let undo = dir.path().join("undo.onecad");
    rt.undo().unwrap();
    rt.save(&undo, save_meta()).unwrap();
    rt.redo().unwrap().unwrap();
    let redo = dir.path().join("redo.onecad");
    rt.save(&redo, save_meta()).unwrap();
    worker.shutdown().await;
    replay_component(&undo, id)
        .await
        .expect("fresh symmetric part");
    assert!(!stale(&undo, id, &c.tip));
    for edited in [&path, &redo] {
        let result = replay_component(edited, id).await;
        assert!(
            matches!(result, Err(ApiError::UnresolvedTopology(_))),
            "{result:?}"
        );
        assert!(stale(edited, id, &c.tip));
    }
}

#[tokio::test]
async fn copy_root_preserves_live_anchor_evidence_even_before_publication() {
    let Some(bin) = real_worker() else { return };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copy.onecad");
    let (wm, mut rt) = fresh(&bin).await;
    let c = coloured_u_prism(&wm, &mut rt).await;
    rt.apply(EditCommand::AddOperation {
        record: transform_record(MOVE, c.body, -20.0, 0.0),
        at_cursor: true,
    })
    .unwrap();
    let id = copy_root(&mut rt);
    rt.save(&path, save_meta()).unwrap();
    wm.shutdown().await;
    assert!(stale(&path, id, &c.tip));
    let result = replay_component(&path, id).await;
    assert!(
        matches!(result, Err(ApiError::UnresolvedTopology(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_shell_on_the_wrong_prong_is_refused_before_component_rebind() {
    let Some(bin) = real_worker() else { return };
    for edit_in_copy in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shell.onecad");
        let (wm, mut rt) = fresh(&bin).await;
        shelled_prong(&wm, &mut rt).await;
        if !edit_in_copy {
            shift(&mut rt, -20.0);
        }
        let id = copy_root(&mut rt);
        if edit_in_copy {
            rt.apply_assembly_edit(AssemblyEdit::EditDefinition {
                id,
                command: Box::new(EditCommand::UpdateOperationParams {
                    record: RecordId(Uuid::from_u128(SK_A)),
                    op: sketch_record(SK_A, &shifted_u_sketch(sid(), 0x5370, -20.0)).op,
                }),
            })
            .unwrap();
        }
        rt.undo().unwrap();
        rt.redo().unwrap().unwrap();
        rt.save(&path, save_meta()).unwrap();
        wm.shutdown().await;
        let file = ContainerReader::open(&path).unwrap();
        let shell = &file.document().definitions[&id].timeline.records()[2];
        assert!(
            shell.refused_inputs.is_some(),
            "edit in copy: {edit_in_copy}"
        );
        let root_repair = (!edit_in_copy).then_some(shell.record_id);
        let result = replay_with_root(&path, id, root_repair).await;
        assert!(
            matches!(&result, Err(ApiError::InvalidCommand(message))
            if message == "component replay did not produce valid geometry"),
            "{result:?}"
        );
    }
}
