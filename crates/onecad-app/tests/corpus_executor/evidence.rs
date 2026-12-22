// ─────────────────────────────────────────────────────────────────────────────
// Evidence: what one execution of a case actually produced
// ─────────────────────────────────────────────────────────────────────────────

/// One thing the worker (or the pure timeline) answered while a case ran. Values are
/// kept exact: a second run owes the same bits, not the same rounded number.
#[derive(Debug, Clone, PartialEq)]
enum Observation {
    Session {
        document: DocumentId,
        epoch: WorkerEpoch,
    },
    /// Stop reason, per-step bodies, lifecycle events, signatures, element deltas.
    Plan {
        steps: Vec<PlanStepEvent>,
        prepared: PlanPrepared,
    },
    /// A body of the accepted head.
    Body {
        body: BodyId,
        mass: MassPropertiesDto,
        topology: BodyTopologyDto,
        /// Face and edge ids in MESH1 row order.
        faces: Vec<String>,
        edges: Vec<String>,
        mesh_digest: Uuid,
    },
    Regions {
        sketch: String,
        found: FinishSketchDto,
    },
    Solve(SketchUpsertDto),
    Drag(DragSolveDto),
    Resolved(Vec<RefResolution>),
    Timeline {
        order: Vec<RecordId>,
        cursor: usize,
    },
}

impl Observation {
    /// The value without the ONLY fields two correct runs may disagree on:
    /// * `workerEpoch`, `snapshotId` and `sketchRevision` are session counters that
    ///   only grow, so a warm worker continues where the previous run stopped;
    /// * `solveMicros` is elapsed time.
    fn without_counters(&self) -> Self {
        let mut value = self.clone();
        match &mut value {
            Self::Session { epoch, .. } => *epoch = WorkerEpoch(0),
            Self::Plan { prepared, .. } => prepared.prepared_snapshot_id = SnapshotId(0),
            Self::Solve(solve) => solve.sketch_revision = 0,
            Self::Drag(drag) => drag.solve_micros = 0,
            Self::Resolved(rows) => {
                for row in rows {
                    row.snapshot_id = SnapshotId(0);
                }
            }
            Self::Body { .. } | Self::Regions { .. } | Self::Timeline { .. } => {}
        }
        value
    }
}

#[derive(Debug, Clone)]
struct CaseEvidence {
    case: String,
    observations: Vec<Observation>,
}

/// Every difference between two runs of the corpus, counters aside.
fn evidence_differences(first: &[CaseEvidence], second: &[CaseEvidence]) -> Vec<String> {
    let ids = |run: &[CaseEvidence]| run.iter().map(|e| e.case.clone()).collect::<Vec<_>>();
    if ids(first) != ids(second) {
        return vec![format!("cases {:?} versus {:?}", ids(first), ids(second))];
    }
    let mut differences = Vec::new();
    for (a, b) in first.iter().zip(second) {
        if a.observations.len() != b.observations.len() {
            differences.push(format!(
                "{}: {} observation(s) versus {}",
                a.case,
                a.observations.len(),
                b.observations.len()
            ));
        }
        for (index, (x, y)) in a.observations.iter().zip(&b.observations).enumerate() {
            let (x, y) = (x.without_counters(), y.without_counters());
            if x != y {
                differences.push(format!("{} #{index}:\n  {x:?}\n  {y:?}", a.case));
            }
        }
    }
    differences
}

#[derive(Default)]
struct SessionLog {
    observations: Vec<Observation>,
    /// Bodies the prepared plan leaves behind, and its snapshot; live on accept.
    prepared: Option<(BTreeSet<BodyId>, SnapshotId)>,
    live: BTreeSet<BodyId>,
}

/// A worker whose answers are recorded. The recording methods below shadow the
/// manager's own, so no runner can use one of those verbs unrecorded.
struct Session {
    manager: WorkerManager,
    log: std::sync::Mutex<SessionLog>,
}

impl std::ops::Deref for Session {
    type Target = WorkerManager;

    fn deref(&self) -> &WorkerManager {
        &self.manager
    }
}

impl Session {
    fn new(manager: WorkerManager) -> Self {
        Self {
            manager,
            log: std::sync::Mutex::default(),
        }
    }

    fn log(&self) -> std::sync::MutexGuard<'_, SessionLog> {
        self.log.lock().expect("session log")
    }

    fn record(&self, observation: Observation) {
        self.log().observations.push(observation);
    }

    /// Hands over what was recorded since the last call.
    fn take_observations(&self) -> Vec<Observation> {
        std::mem::take(&mut self.log().observations)
    }

    async fn reset(
        &self,
        document: DocumentId,
        epoch: WorkerEpoch,
    ) -> Result<WorkerEpoch, EngineError> {
        let epoch = self.manager.reset(document, epoch).await?;
        self.log().live.clear();
        self.record(Observation::Session { document, epoch });
        Ok(epoch)
    }

    fn record_plan(&self, stream: &[PlanEvent]) {
        let mut steps = Vec::new();
        let mut log = self.log();
        let mut bodies = log.live.clone();
        for event in stream {
            match event {
                PlanEvent::Step(step) => {
                    apply_lifecycle(&mut bodies, &step.body_events);
                    steps.push(step.clone());
                }
                PlanEvent::Prepared(prepared) => {
                    log.prepared = Some((bodies.clone(), prepared.prepared_snapshot_id));
                    let prepared = prepared.clone();
                    let steps = std::mem::take(&mut steps);
                    log.observations.push(Observation::Plan { steps, prepared });
                }
                PlanEvent::Failed(_) => {}
            }
        }
    }

    /// Records every body of the head an accept just published.
    async fn record_accepted_bodies(&self) -> Result<(), String> {
        let (bodies, snapshot) = {
            let mut log = self.log();
            let accepted = log.prepared.take().ok_or("accepted without a prepare")?;
            log.live = accepted.0.clone();
            accepted
        };
        for body in bodies {
            let label = format!("body_{}", body.0);
            let mass = self
                .query_mass_properties(body, label)
                .await
                .map_err(|e| format!("mass query of {body} failed: {e}"))?;
            let topology = topology_of(self, body).await?;
            let mesh = mesh_for(self, body, snapshot).await?;
            let view = validate_mesh_blob(&mesh).map_err(|e| format!("{body} MESH1: {e}"))?;
            let (faces, edges) = (view.face_count as usize, view.edge_count as usize);
            self.record(Observation::Body {
                body,
                mass,
                topology,
                faces: mesh_ids(&view, &mesh, SEC_FACE_ID_OFFS, SEC_FACE_ID_CHARS, faces),
                edges: mesh_ids(&view, &mesh, SEC_EDGE_ID_OFFS, SEC_EDGE_ID_CHARS, edges),
                mesh_digest: stable_uuid_of(&mesh),
            });
        }
        Ok(())
    }

    async fn sketch_upsert(&self, sketch: &Sketch) -> Result<SketchUpsertDto, EngineError> {
        let solve = self.manager.sketch_upsert(sketch).await?;
        self.record(Observation::Solve(solve.clone()));
        Ok(solve)
    }

    async fn sketch_regions(&self, sketch: &str) -> Result<FinishSketchDto, EngineError> {
        let found = self.manager.sketch_regions(sketch).await?;
        self.record(Observation::Regions {
            sketch: sketch.into(),
            found: found.clone(),
        });
        Ok(found)
    }

    async fn solve_drag(
        &self,
        gesture: u64,
        seq: u64,
        point: EntityId,
        target: [f64; 2],
    ) -> Result<DragSolveDto, EngineError> {
        let drag = self.manager.solve_drag(gesture, seq, point, target).await?;
        self.record(Observation::Drag(drag.clone()));
        Ok(drag)
    }

    async fn end_gesture(
        &self,
        sketch: &str,
        gesture: u64,
        target: Option<[f64; 2]>,
    ) -> Result<SketchUpsertDto, EngineError> {
        let solve = self.manager.end_gesture(sketch, gesture, target).await?;
        self.record(Observation::Solve(solve.clone()));
        Ok(solve)
    }

    async fn resolve_refs(
        &self,
        request: ResolveRequest,
    ) -> Result<Vec<RefResolution>, EngineError> {
        let rows = self.manager.resolve_refs(request).await?;
        self.record(Observation::Resolved(rows.clone()));
        Ok(rows)
    }
}

fn apply_lifecycle(bodies: &mut BTreeSet<BodyId>, events: &[BodyLifecycleEvent]) {
    for event in events {
        match event {
            BodyLifecycleEvent::Created { body } | BodyLifecycleEvent::Modified { body } => {
                bodies.insert(*body);
            }
            BodyLifecycleEvent::Split { parent, children } => {
                bodies.remove(parent);
                bodies.extend(children);
            }
            BodyLifecycleEvent::Merged { inputs, winner } => {
                bodies.retain(|body| !inputs.contains(body));
                bodies.insert(*winner);
            }
            BodyLifecycleEvent::Deleted { body } => {
                bodies.remove(body);
            }
        }
    }
}

/// Runs every case on one worker, each in its own reset session, threading the epoch
/// each reset hands back. Returns the evidence, the failures and the last epoch.
async fn run_corpus(
    wm: &Session,
    cases: &[CorpusCase],
    mut epoch: WorkerEpoch,
) -> (Vec<CaseEvidence>, Vec<String>, WorkerEpoch) {
    let mut evidence = Vec::new();
    let mut failures = Vec::new();
    for case in cases {
        wm.take_observations();
        epoch = match reset_document(wm, &case.id, epoch).await {
            Ok(next) => next,
            Err(e) => {
                failures.push(format!("{}: {e}", case.id));
                continue;
            }
        };
        match execute_case(wm, case, epoch).await {
            Ok(next) => {
                epoch = next;
                evidence.push(CaseEvidence {
                    case: case.id.clone(),
                    observations: wm.take_observations(),
                });
            }
            Err(e) => failures.push(format!("{}: {e}", case.id)),
        }
    }
    (evidence, failures, epoch)
}

/// A case that recorded nothing beyond its session, or planned bodies nobody
/// measured, would repeat perfectly and prove nothing.
fn assert_evidence_is_not_vacuous(run: &[CaseEvidence]) {
    for case in run {
        let has = |wanted: fn(&Observation) -> bool| case.observations.iter().any(wanted);
        let id = &case.case;
        assert!(
            has(|o| !matches!(o, Observation::Session { .. })),
            "{id}: no evidence"
        );
        if has(|o| matches!(o, Observation::Plan { .. })) {
            assert!(
                has(|o| matches!(o, Observation::Body { .. })),
                "{id}: no body"
            );
        }
    }
}

fn session_epochs(run: &[CaseEvidence]) -> Vec<u64> {
    run.iter()
        .flat_map(|case| &case.observations)
        .filter_map(|observation| match observation {
            Observation::Session { epoch, .. } => Some(epoch.0),
            _ => None,
        })
        .collect()
}

fn assert_same_evidence(name: &str, first: &[CaseEvidence], second: &[CaseEvidence]) {
    let differences = evidence_differences(first, second);
    assert!(
        differences.is_empty(),
        "{name}: {} difference(s)\n{}",
        differences.len(),
        differences.join("\n")
    );
}

/// Two fresh worker PROCESSES, so an outcome that depends on an address differs; then
/// the second one again while warm, so state that survives a reset differs too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_case_repeats_its_evidence_in_two_fresh_sessions() {
    let (paths, cases) = load_cases();
    let Some(first) = connected_worker().await else {
        return;
    };
    let second = connected_worker().await.expect("the worker resolved once");
    let (a, a_failures, _) = run_corpus(&first, &cases, WorkerEpoch(1)).await;
    first.shutdown().await;
    let (b, b_failures, next) = run_corpus(&second, &cases, WorkerEpoch(1)).await;
    let (warm, warm_failures, _) = run_corpus(&second, &cases, next).await;
    second.shutdown().await;

    let failures = [a_failures, b_failures, warm_failures].concat();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(a.len(), paths.len(), "every case leaves evidence");
    assert_evidence_is_not_vacuous(&a);
    assert_same_evidence("two fresh workers", &a, &b);
    assert_same_evidence("fresh and warm worker", &b, &warm);

    // Every reset fenced the next one: no epoch repeats or goes back, across runs too.
    assert_eq!(session_epochs(&a), session_epochs(&b));
    let epochs = [session_epochs(&b), session_epochs(&warm)].concat();
    assert!(
        epochs.windows(2).all(|pair| pair[0] < pair[1]),
        "{epochs:?}"
    );
}
