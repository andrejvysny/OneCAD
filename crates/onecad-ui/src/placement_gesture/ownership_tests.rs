//! An edited instance never picks or mates to its own geometry: what the hover skips is
//! what the commit refuses, and both follow the projection's `created_by`.
use super::{ComponentPlacement, ParamDraft, Phase, hover, send, stub_component};
use crate::{bridge::Display, headless_app_tests::Headless};
use onecad_app::dto::BodyDto;
use onecad_core::{
    document::{
        record::*,
        refs::{ElementKind, ElementRef, PrimaryRef},
        variables::Scalar,
    },
    ids::{BodyId, ElementId, RecordId},
};
use onecad_interaction::{Action, ModelingOptions, Readiness, modeling_records};
use onecad_scene::{
    Camera, DVec2, DVec3, SceneBody, SceneIdentity, SceneLimits, SceneSnapshot, ViewSnapshot,
    Viewport,
};
use std::{collections::BTreeMap, sync::Arc};

const CENTRE: DVec2 = DVec2::new(400.0, 300.0);

fn placement() -> PlaceComponentParams {
    PlaceComponentParams {
        component_id: "onecad.std.iso4762".into(),
        component_version: "1.0.0".into(),
        component_revision: format!("sha256:{}", "0".repeat(64)),
        params: BTreeMap::new(),
        source: ComponentSourceRef::Generator {
            generator_id: "iso4762".into(),
            generator_version: 1,
            params: BTreeMap::new(),
            extra: Default::default(),
        },
        mate: None,
        placement: FrozenPlacement {
            translate: [0.0; 3].map(Scalar::new),
            rotate: TransformRotation::default(),
        },
        extra: Default::default(),
    }
}

fn mate(body: BodyId) -> ComponentMate {
    ComponentMate {
        self_attachment: "shankAxis".into(),
        target: ElementRef {
            import_source_identity: None,
            primary: Some(PrimaryRef {
                body,
                element: ElementId::new("el_top"),
                kind: ElementKind::Face,
                extra: Default::default(),
            }),
            intent: None,
            anchor: None,
            extra: Default::default(),
        },
        kind: MateKind::Coincident,
        flipped: false,
        self_frame: None,
        target_axis: None,
        target_sidedness: None,
        extra: Default::default(),
    }
}

/// The open document showing `shown` at one place, all listed in its projection except
/// those without a producer.
fn show(host: &mut Headless, shown: &[(BodyId, Option<RecordId>)]) {
    let old = host.app.doc.display.clone().unwrap();
    let identity = SceneIdentity {
        scene: old.scene.identity().scene + 1,
        ..old.scene.identity()
    };
    let bytes: Arc<[u8]> = Arc::from(
        include_bytes!(
            "../../../../fixtures/render/fillet-block/00000000-0000-0000-0000-00000000f101.mesh1"
        )
        .as_slice(),
    );
    let bodies = shown
        .iter()
        .map(|(id, _)| SceneBody::new(*id, 1, bytes.clone(), Default::default()).unwrap())
        .collect();
    let mut projection = old.projection.clone();
    projection.bodies = shown
        .iter()
        .filter_map(|(id, producer)| {
            let body = BodyDto {
                id: id.to_string(),
                created_by: producer.as_ref()?.to_string(),
                name: "Body".into(),
                visible: true,
                health: Default::default(),
                color: None,
                face_colors: Default::default(),
            };
            Some((id.to_string(), body))
        })
        .collect();
    host.app.adopt_display(Arc::new(Display {
        epoch: old.epoch,
        projection,
        assembly: old.assembly.clone(),
        context: old.context.clone(),
        scene: Arc::new(SceneSnapshot::new(identity, bodies, SceneLimits::default()).unwrap()),
        profiles: Vec::new(),
        profile_anchors: Vec::new(),
        profile_failures: Vec::new(),
        prepared: Default::default(),
        records: Vec::new(),
        render_receipt: None,
        _lease: old._lease.clone(),
    }));
}

/// Opens Edit placement on `id` as the definition's arrival does.
fn edit(host: &mut Headless, id: RecordId) {
    let record = modeling_records::component(id, 0, "Bolt", placement());
    let app = &mut host.app;
    let draft = ParamDraft::new(Vec::new(), None);
    let mut state = ComponentPlacement::new(stub_component(&placement()), draft, false).unwrap();
    state.editing = Some(record.clone());
    super::start_record(app, &mut state, record, true).unwrap();
    assert_eq!(state.phase, Phase::Armed { record: id });
    app.doc.placement = Some(state);
}

fn hovered(host: &mut Headless) -> Option<BodyId> {
    let display = host.app.doc.display.clone().unwrap();
    let bounds = display.scene.bodies()[0].bounds();
    let view = ViewSnapshot::new(
        display.scene.identity(),
        1,
        Camera {
            target: (bounds.min + bounds.max) / 2.0,
            offset: DVec3::new(70.0, -110.0, 90.0),
            ..Default::default()
        },
        Viewport {
            width: CENTRE.x * 2.0,
            height: CENTRE.y * 2.0,
            scale_factor: 1.0,
        },
    )
    .unwrap();
    hover::track(&mut host.app, &view, &display, CENTRE, &host.ctx);
    let placement = host.app.doc.placement.as_ref().unwrap();
    placement.hover.target.as_ref().map(|target| target.body)
}

/// Why a mate to `body` is refused, if it is.
fn refusal(host: &mut Headless, body: BodyId) -> Option<String> {
    let snap = ModelingOptions::ComponentSnap {
        translate: [1.0, 2.0, 3.0],
        rotate: TransformRotation::default(),
        mate: Some(Box::new(mate(body))),
    };
    send(&mut host.app, snap);
    match host.app.doc.interaction.tool.as_ref()?.params.readiness() {
        Readiness::Invalid { message, .. } => Some(message),
        _ => None,
    }
}

#[test]
fn hover_and_commit_agree_on_the_edited_instances_own_bodies() {
    let mut host = Headless::with_document();
    // The bodies coincide and a pick breaks the tie by the lowest id, so both own outputs
    // sort before the lookalike: only skipping them can reach it.
    let outputs = [1, 2].map(|n| BodyId(uuid::Uuid::from_u128(n)));
    let [own, other] = [3, 4].map(|n| RecordId(uuid::Uuid::from_u128(n)));
    // Ids are no evidence of the producer, in either direction.
    let lookalike = BodyId(own.0);
    show(
        &mut host,
        &[
            (outputs[0], Some(own)),
            (outputs[1], Some(own)),
            (lookalike, Some(other)),
        ],
    );
    edit(&mut host, other);
    assert_eq!(hovered(&mut host), Some(outputs[0]), "nearest to others");
    host.app.dispatch(Action::Cancel);
    edit(&mut host, own);
    assert_eq!(hovered(&mut host), Some(lookalike), "falls through its own");
    for body in outputs {
        let reason = refusal(&mut host, body).expect("its own output is refused");
        assert!(reason.contains("its own geometry"), "{reason}");
    }
    assert_eq!(refusal(&mut host, lookalike), None);
    host.app.dispatch(Action::Cancel);
}

#[test]
fn a_shown_body_the_projection_no_longer_lists_is_refused() {
    let mut host = Headless::with_document();
    let (own, gone) = (RecordId::new(), BodyId::new());
    show(&mut host, &[(gone, None)]);
    edit(&mut host, own);
    let reason = refusal(&mut host, gone).expect("a stale target is refused");
    assert!(reason.contains("no longer in the model"), "{reason}");
    host.app.dispatch(Action::Cancel);
}
