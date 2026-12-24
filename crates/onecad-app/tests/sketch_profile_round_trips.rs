//! What one display capture asks the worker for each drawn sketch.
//!
//! The plane is an in-memory read, and the region query syncs the sketch once before it
//! reads the regions back. So a capture already sends the fewest requests SCHEMA §7.4
//! allows without a cache; this pins that number.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use onecad_app::{
    api,
    document_runtime::DocumentRuntime,
    dto::{BeginGestureDto, DragSolveDto, FinishSketchDto, SketchSolveStatus, SketchUpsertDto},
    state::AppState,
    worker::{wire::GestureTarget, PendingBackend, SolverEngine},
};
use onecad_core::{
    edit::EditCommand,
    ids::{EntityId, SketchId},
    regen::EngineError,
    sketch::{Sketch, WorldPlane},
};
use uuid::Uuid;

/// Records every solver request as `(verb, sketch id)`.
#[derive(Default)]
struct CountingSolver(Mutex<Vec<(&'static str, String)>>);

impl CountingSolver {
    fn record(&self, verb: &'static str, sketch: String) {
        self.0.lock().unwrap().push((verb, sketch));
    }

    fn take(&self) -> Vec<(&'static str, String)> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

#[async_trait]
impl SolverEngine for CountingSolver {
    async fn sketch_upsert(&self, sketch: &Sketch) -> Result<SketchUpsertDto, EngineError> {
        self.record("SketchUpsert", sketch.id.to_string());
        Ok(SketchUpsertDto {
            sketch_id: sketch.id.to_string(),
            sketch_revision: 1,
            dof: 0,
            status: SketchSolveStatus::FullyConstrained,
            truth: Default::default(),
            conflicting: vec![],
            solved_positions: Default::default(),
            solved_curves: Default::default(),
            entity_states: Default::default(),
        })
    }

    async fn sketch_regions(&self, sketch_id: &str) -> Result<FinishSketchDto, EngineError> {
        self.record("SketchRegions", sketch_id.to_string());
        Ok(FinishSketchDto {
            region_identity_version: 3,
            regions: vec![],
            diagnostics: vec![],
        })
    }

    async fn begin_gesture(
        &self,
        _: &str,
        _: u64,
        _: u64,
        _: EntityId,
        _: GestureTarget,
        _: &str,
    ) -> Result<BeginGestureDto, EngineError> {
        unreachable!("a capture opens no gesture")
    }

    async fn solve_drag(
        &self,
        _: u64,
        _: u64,
        _: EntityId,
        _: [f64; 2],
    ) -> Result<DragSolveDto, EngineError> {
        unreachable!("a capture opens no gesture")
    }

    async fn end_gesture(
        &self,
        _: &str,
        _: u64,
        _: Option<[f64; 2]>,
    ) -> Result<SketchUpsertDto, EngineError> {
        unreachable!("a capture opens no gesture")
    }

    async fn cancel_gesture(&self, _: u64) -> Result<(), EngineError> {
        unreachable!("a capture opens no gesture")
    }
}

#[tokio::test]
async fn a_capture_upserts_each_sketch_once_and_reads_its_plane_without_the_worker() {
    let solver = Arc::new(CountingSolver::default());
    let backend = Arc::new(PendingBackend);
    let mut runtime = DocumentRuntime::new_blank(backend.clone(), backend, solver.clone());
    let sketches: Vec<_> = [WorldPlane::XY, WorldPlane::XZ, WorldPlane::YZ]
        .into_iter()
        .zip(1..)
        .map(|(plane, id)| Sketch::on_world_plane(SketchId(Uuid::from_u128(id)), "Drawn", plane))
        .collect();
    for sketch in &sketches {
        let sketch = sketch.clone();
        runtime.apply(EditCommand::AddSketch { sketch }).unwrap();
    }
    let state = AppState::default();
    *state.runtime.lock().await = Some(runtime);

    for sketch in &sketches {
        let plane = api::get_sketch_plane(&state, sketch.id).await.unwrap();
        assert_eq!(plane, sketch.effective_plane());
    }
    assert_eq!(solver.take(), [], "the plane never leaves the document");

    let mut expected = Vec::new();
    for sketch in &sketches {
        let id = sketch.id.to_string();
        api::get_sketch_regions(&state, id.clone()).await.unwrap();
        expected.extend([("SketchUpsert", id.clone()), ("SketchRegions", id)]);
    }
    assert_eq!(solver.take(), expected);
}
