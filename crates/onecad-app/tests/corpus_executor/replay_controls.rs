// Negative controls for the replay comparison. Synthetic evidence, no worker.

fn sample_body(n: u128) -> BodyId {
    BodyId(Uuid::from_u128(0xE0 + n))
}

fn sample_region(id: &str) -> SketchRegionDto {
    SketchRegionDto {
        region_id: id.into(),
        outer_loop: vec!["l1".into(), "l2".into()],
        holes: Vec::new(),
        preview_triangles: None,
    }
}

fn sample_plan() -> Observation {
    let (one, two) = (sample_body(1), sample_body(2));
    let Observation::Plan { prepared, .. } = plan_of(prepared_terminal(3)) else {
        unreachable!("plan_of builds a plan");
    };
    Observation::Plan {
        steps: vec![PlanStepEvent {
            step_index: 0,
            body_events: vec![
                BodyLifecycleEvent::Created { body: one },
                BodyLifecycleEvent::Created { body: two },
            ],
            body_rank_keys: BTreeMap::new(),
            body_health: BTreeMap::new(),
            element_map_delta: ElementMapDelta::default(),
            needs_repair: Vec::new(),
            signatures: StepSignatures {
                geometry: Signature::new("aaaaaaaaaaaaaaaa"),
                body_lifecycle: Signature::new("bbbbbbbbbbbbbbbb"),
                referenced_binding: Signature::new("cccccccccccccccc"),
            },
            diagnostics: Vec::new(),
            mate_placement: None,
            mate_resolved: None,
            sketch_placement: None,
        }],
        prepared: PlanPrepared {
            per_step: vec![StepResult {
                step_index: 0,
                status: StepStatus::Ok,
                body_ids: vec![one, two],
                message: String::new(),
                diagnostics: Vec::new(),
            }],
            ..prepared
        },
    }
}

fn plan_of(terminal: PlanEvent) -> Observation {
    match terminal {
        PlanEvent::Prepared(prepared) => Observation::Plan {
            steps: Vec::new(),
            prepared,
        },
        other => panic!("not a prepare: {other:?}"),
    }
}

fn sample_run() -> Vec<CaseEvidence> {
    let body = sample_body(1);
    vec![CaseEvidence {
        case: "sample".into(),
        observations: vec![
            Observation::Session {
                document: DocumentId(stable_uuid("sample")),
                epoch: WorkerEpoch(2),
            },
            sample_plan(),
            Observation::Body {
                body,
                mass: MassPropertiesDto {
                    body_id: "body1".into(),
                    volume: 2000.0,
                    surface_area: 1000.0,
                    centroid: [0.0; 3],
                    principal_moments: [1.0; 3],
                    principal_axes: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
                },
                topology: BodyTopologyDto {
                    body_id: "body1".into(),
                    solid_count: 1,
                    face_count: 6,
                },
                faces: vec!["f:0".into(), "f:1".into()],
                edges: vec!["e:0".into()],
                mesh_digest: stable_uuid("mesh"),
            },
            Observation::Regions {
                sketch: "sketch".into(),
                found: FinishSketchDto {
                    region_identity_version: 3,
                    regions: vec![sample_region("r_1"), sample_region("r_2")],
                    diagnostics: Vec::new(),
                },
            },
            Observation::Timeline {
                order: ["op1", "op2"].map(|id| RecordId(stable_uuid(id))).to_vec(),
                cursor: 2,
            },
        ],
    }]
}

type Drift = fn(&mut Observation);

#[test]
fn a_drifted_order_identity_or_measurement_is_a_difference() {
    let drifts: [(&str, Drift); 13] = [
        ("body order in a step", |o| {
            if let Observation::Plan { prepared, .. } = o {
                prepared.per_step[0].body_ids.swap(0, 1);
            }
        }),
        ("lifecycle event order", |o| {
            if let Observation::Plan { steps, .. } = o {
                steps[0].body_events.swap(0, 1);
            }
        }),
        ("signature", |o| {
            if let Observation::Plan { steps, .. } = o {
                steps[0].signatures.referenced_binding = Signature::new("dddddddddddddddd");
            }
        }),
        ("stop reason", |o| {
            if let Observation::Plan { prepared, .. } = o {
                prepared.stopped_reason = StoppedReason::NeedsRepair;
            }
        }),
        ("volume by one ulp", |o| {
            if let Observation::Body { mass, .. } = o {
                mass.volume = f64::from_bits(mass.volume.to_bits() + 1);
            }
        }),
        ("solid count", |o| {
            if let Observation::Body { topology, .. } = o {
                topology.solid_count = 2;
            }
        }),
        ("face id order", |o| {
            if let Observation::Body { faces, .. } = o {
                faces.swap(0, 1);
            }
        }),
        ("mesh bytes", |o| {
            if let Observation::Body { mesh_digest, .. } = o {
                *mesh_digest = stable_uuid("another mesh");
            }
        }),
        ("body id", |o| {
            if let Observation::Body { body, .. } = o {
                *body = sample_body(2);
            }
        }),
        ("one region id", |o| {
            if let Observation::Regions { found, .. } = o {
                found.regions[1].region_id = "r_3".into();
            }
        }),
        ("region order", |o| {
            if let Observation::Regions { found, .. } = o {
                found.regions.swap(0, 1);
            }
        }),
        ("record order", |o| {
            if let Observation::Timeline { order, .. } = o {
                order.swap(0, 1);
            }
        }),
        ("document", |o| {
            if let Observation::Session { document, .. } = o {
                *document = DocumentId(stable_uuid("another"));
            }
        }),
    ];
    let frozen = sample_run();
    assert_eq!(
        evidence_differences(&frozen, &sample_run()),
        Vec::<String>::new()
    );
    let mut wrong = Vec::new();
    for (name, drift) in drifts {
        let mut drifted = sample_run();
        drifted[0].observations.iter_mut().for_each(drift);
        let differences = evidence_differences(&frozen, &drifted);
        if differences.len() != 1 {
            wrong.push(format!("{name}: {differences:?}"));
        }
    }
    assert!(wrong.is_empty(), "misjudged drifts:\n{}", wrong.join("\n"));

    let mut shorter = sample_run();
    shorter[0].observations.pop();
    assert_eq!(evidence_differences(&frozen, &shorter).len(), 1);
    assert_eq!(evidence_differences(&frozen, &[]).len(), 1);
}

#[test]
fn only_the_listed_counters_may_differ() {
    let mut later = sample_run();
    for observation in &mut later[0].observations {
        match observation {
            Observation::Session { epoch, .. } => *epoch = WorkerEpoch(40),
            Observation::Plan { prepared, .. } => prepared.prepared_snapshot_id = SnapshotId(41),
            _ => {}
        }
    }
    assert_ne!(sample_run()[0].observations, later[0].observations);
    assert_eq!(
        evidence_differences(&sample_run(), &later),
        Vec::<String>::new()
    );
}
