//! Deterministic admission mutations; not a replacement for a coverage-guided campaign.
use onecad_assembly::{
    joint::{Joint, JointId, JointKind, JointOrigin},
    math::{Frame, Vec3d},
    occurrence::OccurrencePath,
};
use onecad_core::{
    document::{
        component::{
            ComponentDef, ComponentDefId, JointBinding, JointSide, JointSurface, Occurrence,
            OccurrenceId, RigidTransform,
        },
        element_index::{ElementBindingState, ElementEntry},
        modules::{ModuleId, ModuleState},
        refs::{AnchorIntent, ElementKind, ElementRef, IntentQuery, PrimaryRef},
        Document, DOCUMENT_SCHEMA_VERSION,
    },
    ids::{BodyId, DocumentId, ElementId},
    io::{
        container::{ContainerCaches, ContainerReader, ContainerWriter, SaveMeta},
        document_io,
    },
    math::Vec3,
    regen::PolicyVersions,
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

const SEED: u64 = 0x4220_3390_3940_0002;

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn mutate(seed: &[u8], state: &mut u64, iteration: usize) -> Vec<u8> {
    let mut bytes = seed.to_vec();
    match iteration % 4 {
        0 => {
            let length = next(state) as usize % (bytes.len() + 1);
            bytes.truncate(length);
        }
        1 | 2 if !bytes.is_empty() => {
            for _ in 0..1 + iteration % 8 {
                let index = next(state) as usize % bytes.len();
                bytes[index] ^= (next(state) as u8) | 1;
            }
        }
        _ => bytes.extend_from_slice(b"\0{\"schemaVersion\":999999999999999999999}"),
    }
    bytes
}

/// What admission must decide about an UNMUTATED seed. Without it a seed that no
/// longer reaches its boundary still "passes" every mutation.
enum Expected {
    Accepted,
    /// Refused, and for this reason rather than an incidental one.
    Refused(String),
}

struct DocumentSeed {
    name: &'static str,
    bytes: Vec<u8>,
    expected: Expected,
}

impl DocumentSeed {
    fn new(name: &'static str, value: &serde_json::Value, expected: Expected) -> Self {
        Self {
            name,
            bytes: serde_json::to_vec_pretty(value).unwrap(),
            expected,
        }
    }

    /// The seed's admission disagreement, if any.
    fn misjudged(&self) -> Option<String> {
        let admitted =
            document_io::parse_value(&self.bytes).and_then(document_io::document_from_value);
        match (&self.expected, admitted) {
            (Expected::Accepted, Ok(_)) => None,
            (Expected::Accepted, Err(e)) => Some(format!("{}: refused: {e}", self.name)),
            (Expected::Refused(_), Ok(_)) => Some(format!("{}: accepted", self.name)),
            (Expected::Refused(why), Err(e)) => (!e.to_string().contains(why))
                .then(|| format!("{}: refused for another reason: {e}", self.name)),
        }
    }
}

const DEFINITION: ComponentDefId = ComponentDefId(Uuid::from_u128(0x394));

fn occurrence(id: u128, name: &str) -> Occurrence {
    Occurrence {
        id: OccurrenceId(Uuid::from_u128(id)),
        def: DEFINITION,
        parent: None,
        local: RigidTransform::IDENTITY,
        grounded: true,
        name: name.into(),
    }
}

fn embedded_document() -> Document {
    let mut doc = Document::new(DocumentId(Uuid::from_u128(0x422)));
    doc.definitions
        .insert(DEFINITION, ComponentDef::new(DEFINITION, "Embedded"));
    doc.assembly
        .occurrences
        .insert(occurrence(0x4222, "Embedded occurrence"))
        .unwrap();
    doc
}

fn opaque_document() -> Document {
    let mut doc = embedded_document();
    doc.modules.insert(
        ModuleId::parse("org.example.unknown").unwrap(),
        ModuleState::new(77, serde_json::json!({"opaque": [1, "retain", null]})),
    );
    doc.timeline
        .insert_at_cursor(onecad_core::document::record::OperationRecord::new(
            onecad_core::ids::RecordId(Uuid::from_u128(0x4221)),
            0,
            "Unknown feature",
            serde_json::from_value(
                serde_json::json!({"type":"FutureFeature", "params":{"opaque":[1,2,3]}}),
            )
            .unwrap(),
        ));
    doc
}

/// Two occurrences joined by a rigid joint whose A side is bound to a face.
fn bound_joint_document() -> Document {
    let mut doc = embedded_document();
    let (a, b) = (0x4222, 0x4223);
    doc.assembly
        .occurrences
        .insert(occurrence(b, "Joined occurrence"))
        .unwrap();
    let origin = |id| JointOrigin {
        occurrence: OccurrenceId(Uuid::from_u128(id)),
        frame: Frame {
            origin: Vec3d::ZERO,
            x: Vec3d::X,
            z: Vec3d::Z,
        },
    };
    let joint = JointId(Uuid::from_u128(0x4224));
    doc.assembly.joints.push(Joint {
        id: joint,
        name: "Bound joint".into(),
        kind: JointKind::Rigid,
        a: origin(a),
        b: origin(b),
        limits: None,
        value: 0.0,
        suppressed: false,
    });
    let body = BodyId(Uuid::from_u128(0x4225));
    doc.assembly.joint_bindings.push(JointBinding {
        joint,
        side: JointSide::A,
        path: OccurrencePath(vec![OccurrenceId(Uuid::from_u128(a))]),
        definition: DEFINITION,
        body,
        element: bound_face(body),
        surface: JointSurface::Plane,
        radius: None,
        orientation_x: Vec3d::X,
        needs_repair: false,
    });
    doc
}

fn bound_face(body: BodyId) -> ElementRef {
    ElementRef {
        import_source_identity: None,
        primary: Some(PrimaryRef {
            body,
            element: ElementId::new("el_00000000000000000000000000004226"),
            kind: ElementKind::Face,
            extra: Default::default(),
        }),
        intent: Some(IntentQuery {
            version: PolicyVersions::default().descriptor,
            kind: ElementKind::Face,
            descriptor: serde_json::json!({"surfaceType": 0}),
            extra: Default::default(),
        }),
        anchor: Some(AnchorIntent {
            world_point: Vec3::new(0.0, 0.0, 0.0).unwrap(),
            surface_uv: None,
            local_frame: None,
            adjacency_hint: None,
            extra: Default::default(),
        }),
        extra: Default::default(),
    }
}

/// The same joint after its face was lost: the identity is quarantined and only the
/// explicit repair binding may still name it.
fn quarantined_document() -> Document {
    let mut doc = bound_joint_document();
    let binding = &mut doc.assembly.joint_bindings[0];
    binding.needs_repair = true;
    let face = binding.element.clone();
    let mut entry = ElementEntry::new(binding.body, ElementKind::Face)
        .with_evidence(face.anchor, face.intent.map(|intent| intent.descriptor));
    entry.binding_state = Some(ElementBindingState::Quarantined);
    doc.definitions
        .get_mut(&DEFINITION)
        .unwrap()
        .elements
        .insert(face.primary.unwrap().element, entry);
    doc
}

fn document_seeds() -> Vec<DocumentSeed> {
    let value = |doc: &Document| -> serde_json::Value {
        serde_json::from_slice(&document_io::serialize_document(doc).unwrap()).unwrap()
    };
    let current = value(&opaque_document());
    assert_eq!(current["schemaVersion"], DOCUMENT_SCHEMA_VERSION);

    let mut future = current.clone();
    future["schemaVersion"] = (DOCUMENT_SCHEMA_VERSION + 1).into();

    // Differs from the accepted current seed in the rotation alone.
    let mut invalid = current.clone();
    let rotation = invalid
        .pointer_mut("/assembly/occurrences/occurrences/0/local/rotation/w")
        .expect("the embedded occurrence has a rotation");
    *rotation = 2.0.into();

    // Quarantine without its repair flag is a live consumer of a reserved identity.
    let quarantined = value(&quarantined_document());
    let mut consumed = quarantined.clone();
    consumed["assembly"]["jointBindings"][0]["needsRepair"] = false.into();

    vec![
        DocumentSeed::new("current", &current, Expected::Accepted),
        DocumentSeed::new(
            "future",
            &future,
            Expected::Refused(format!(
                "unsupported document schema {}",
                DOCUMENT_SCHEMA_VERSION + 1
            )),
        ),
        DocumentSeed::new(
            "invalid-rotation",
            &invalid,
            Expected::Refused("quaternion must be a finite unit rotation".into()),
        ),
        DocumentSeed::new(
            "joint-binding",
            &value(&bound_joint_document()),
            Expected::Accepted,
        ),
        DocumentSeed::new("quarantine", &quarantined, Expected::Accepted),
        DocumentSeed::new(
            "quarantine-consumed",
            &consumed,
            Expected::Refused("unchanged explicit repair binding".into()),
        ),
    ]
}

#[test]
fn every_document_seed_reaches_its_intended_admission_boundary() {
    let wrong: Vec<String> = document_seeds()
        .iter()
        .filter_map(DocumentSeed::misjudged)
        .collect();
    assert!(wrong.is_empty(), "misjudged seeds:\n{}", wrong.join("\n"));
}

const LEGACY_CONTAINERS: [(&str, &[u8]); 2] = [
    (
        "qa_plate_hole",
        include_bytes!("../../onecad-app/tests/fixtures/qa_plate_hole.onecad"),
    ),
    (
        "legacy_component_baseline",
        include_bytes!("../../onecad-app/tests/fixtures/legacy_component_baseline.onecad"),
    ),
];

#[test]
fn legacy_container_seeds_migrate_without_touching_their_source() {
    let area = tempfile::tempdir().unwrap();
    for (name, bytes) in LEGACY_CONTAINERS {
        let path = area.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        let loaded = ContainerReader::open(&path).unwrap_or_else(|e| panic!("{name}: {e}"));
        let outcome = &loaded.outcome;
        let report = outcome.migration_report.as_ref().expect(name);
        let plan = report.plan.as_ref().expect(name);
        assert!(plan.from_version < DOCUMENT_SCHEMA_VERSION, "{name}");
        assert!(report.applied && plan.is_lossless(), "{name}: {report:?}");
        assert!(!outcome.read_only, "{name}");
        assert_eq!(
            outcome.document.schema_version, DOCUMENT_SCHEMA_VERSION,
            "{name}"
        );
        assert!(!outcome.document.timeline.is_empty(), "{name}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "{name}");
    }
}

#[test]
fn bounded_fuzz_document_and_container_admission() {
    let started = std::time::Instant::now();
    let area = tempfile::tempdir().unwrap();
    let saved = area.path().join("original.onecad");
    let candidate = area.path().join("candidate.onecad");
    let doc = Document::new(DocumentId(Uuid::from_u128(0x422)));
    ContainerWriter::save(&saved, &doc, &ContainerCaches::none(), &SaveMeta::default()).unwrap();
    let original = std::fs::read(&saved).unwrap();
    let digest = Sha256::digest(&original);
    let mut state = SEED;
    let mut count = 0;
    for seed in document_seeds() {
        assert_eq!(seed.misjudged(), None);
        let seed = &seed.bytes;
        eprintln!(
            "document-seed sha256={:x} bytes={}",
            Sha256::digest(seed),
            seed.len()
        );
        for iteration in 0..512 {
            let bytes = mutate(seed, &mut state, iteration);
            if let Ok(value) = document_io::parse_value(&bytes) {
                let _ = document_io::document_from_value(value);
            }
            count += 1;
        }
    }
    let containers = std::iter::once(&original[..]).chain(LEGACY_CONTAINERS.map(|(_, b)| b));
    for seed in containers {
        assert!(seed.len() < 4 * 1024 * 1024);
        eprintln!(
            "container-seed sha256={:x} bytes={}",
            Sha256::digest(seed),
            seed.len()
        );
        for iteration in 0..256 {
            std::fs::write(&candidate, mutate(seed, &mut state, iteration)).unwrap();
            let before = std::fs::read(&candidate).unwrap();
            let _ = ContainerReader::open(&candidate);
            assert_eq!(std::fs::read(&candidate).unwrap(), before);
            count += 1;
        }
    }
    assert_eq!(Sha256::digest(std::fs::read(saved).unwrap()), digest);
    eprintln!(
        "bounded-admission-fuzz seed={SEED:016x} cases={count} maxSeedBytes=4194304 elapsedMs={}",
        started.elapsed().as_millis()
    );
}
