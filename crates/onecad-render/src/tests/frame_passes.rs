//! Which passes a frame records and which pipelines a profile builds, on a device without a GPU:
//! cached results are redrawn exactly when an input changed, and an attachment is stored only
//! when a later pass reads it.
use super::{analytic_fixture::sphere_body, quality_acceptance::idle, *};
use onecad_scene::instances::{OccurrenceKey, OccurrencePath};
use std::cell::RefCell;

/// Label and the depth and stencil store ops of one recorded pass.
type Pass = (String, Option<[wgpu::StoreOp; 2]>);

thread_local! {
    static PASSES: RefCell<Vec<Pass>> = const { RefCell::new(Vec::new()) };
    static PIPELINES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

pub(crate) fn record_pass(label: &str, depth: &Option<wgpu::RenderPassDepthStencilAttachment<'_>>) {
    let store = depth.as_ref().map(|depth| {
        [
            depth.depth_ops.unwrap().store,
            depth.stencil_ops.unwrap().store,
        ]
    });
    PASSES.with(|passes| passes.borrow_mut().push((label.into(), store)));
}

pub(crate) fn record_pipeline(label: &str) {
    PIPELINES.with(|pipelines| pipelines.borrow_mut().push(label.into()));
}

const CONTACT: [&str; 4] = [
    "contact height",
    "postprocess",
    "postprocess",
    "postprocess",
];
const AO: [&str; 4] = ["depth/normal", "postprocess", "postprocess", "postprocess"];
const CAD: [&str; 1] = ["CAD quality"];
const SIZE: [u32; 2] = [320, 240];

pub(super) struct Host {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pub renderer: Renderer,
    pub scene: SceneSnapshot,
    yaw: f64,
    size: [u32; 2],
    style: RenderStyle,
}

impl Host {
    pub(super) fn new(profile: RenderProfile) -> Self {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop.enable = true;
        let instance = wgpu::Instance::new(descriptor);
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        assert_eq!(adapter.get_info().backend, wgpu::Backend::Noop);
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: required_device_features(adapter.features()),
            ..Default::default()
        }))
        .unwrap();
        PIPELINES.with(|pipelines| pipelines.borrow_mut().clear());
        let limits = RenderLimits::default();
        let mut renderer = Renderer::with_profile(&device, &queue, SIZE, limits, profile).unwrap();
        idle(&device, &mut renderer);
        let scene = three_spheres();
        renderer.replace_scene(&scene).unwrap();
        Self {
            device,
            queue,
            renderer,
            scene,
            yaw: 0.0,
            size: SIZE,
            style: RenderStyle::default(),
        }
    }

    fn view(&self) -> ViewSnapshot {
        ViewSnapshot::new(
            self.scene.identity(),
            1,
            Camera {
                target: DVec3::ZERO,
                offset: DVec3::new(150.0 * self.yaw.cos(), 150.0 * self.yaw.sin(), 90.0),
                ..Default::default()
            },
            Viewport {
                width: f64::from(self.size[0]),
                height: f64::from(self.size[1]),
                scale_factor: 1.0,
            },
        )
        .unwrap()
    }

    fn encode(&mut self) -> Result<Vec<Pass>, RenderError> {
        idle(&self.device, &mut self.renderer);
        PASSES.with(|passes| passes.borrow_mut().clear());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        assert!(self
            .renderer
            .encode(&mut encoder, &self.view(), self.style)?);
        self.queue.submit([encoder.finish()]);
        Ok(PASSES.with(|passes| passes.take()))
    }

    fn frame(&mut self) -> Vec<Pass> {
        let passes = self.encode().unwrap();
        self.renderer.after_submit(|| {}).unwrap();
        passes
    }

    #[track_caller]
    fn expect(&mut self, event: &str, groups: &[&[&str]]) {
        let labels: Vec<_> = self.frame().into_iter().map(|pass| pass.0).collect();
        assert_eq!(labels, groups.concat(), "{event}");
        let repeated: Vec<_> = self.frame().into_iter().map(|pass| pass.0).collect();
        assert_eq!(repeated, CAD, "nothing changed since: {event}");
    }

    fn show(&mut self, bodies: Vec<SceneBody>) {
        idle(&self.device, &mut self.renderer);
        let identity = SceneIdentity {
            scene: self.scene.identity().scene + 1,
            ..self.scene.identity()
        };
        self.scene = SceneSnapshot::new(identity, bodies, SceneLimits::default()).unwrap();
        self.renderer.replace_scene(&self.scene).unwrap();
    }

    fn preview(&mut self, generation: u64, hidden: &[usize]) {
        idle(&self.device, &mut self.renderer);
        let identity = PreviewIdentity {
            base: self.scene.identity(),
            generation,
        };
        let body = sphere_body([generation as f32 * 10.0, 20.0, 30.0], 20.0);
        let preview =
            SceneSnapshot::new(identity.base, vec![body], SceneLimits::default()).unwrap();
        self.renderer.replace_preview(identity, &preview).unwrap();
        let hidden: Vec<_> = hidden
            .iter()
            .map(|index| self.scene.bodies()[*index].body_id())
            .collect();
        self.renderer
            .suppress_preview_bodies(identity, &hidden)
            .unwrap();
    }

    fn hover(&mut self, index: usize) {
        idle(&self.device, &mut self.renderer);
        let target = HighlightTarget {
            scene: self.scene.identity(),
            body_id: self.scene.bodies()[index].body_id(),
            mesh_revision: 1,
            kind: HighlightKind::Face,
            topology_id: "f:1",
        };
        let budget = self.renderer.preparation_budget();
        let highlights = PreparedHighlights::new(&self.scene, &[], Some(target), budget).unwrap();
        self.renderer.replace_highlights(highlights).unwrap();
    }

    fn set_mode(&mut self, display_mode: DisplayMode) {
        idle(&self.device, &mut self.renderer);
        let options = RenderOptions {
            display_mode,
            ..*self.renderer.options()
        };
        self.renderer.set_options(options).unwrap();
    }

    fn set_section(&mut self, section: [f32; 4]) {
        idle(&self.device, &mut self.renderer);
        let options = RenderOptions {
            section,
            ..*self.renderer.options()
        };
        let budget = self.renderer.preparation_budget();
        let contours = PreparedSectionContours::new(&self.scene, budget, section).unwrap();
        self.renderer
            .set_options_with_section_contours(options, contours, None)
            .unwrap();
    }
}

fn three_spheres() -> SceneSnapshot {
    let bodies = [[-40.0, 0.0, 25.0], [0.0; 3], [40.0, 0.0, 25.0]]
        .map(|center| sphere_body(center, 18.0))
        .into();
    let identity = SceneIdentity {
        session: 71,
        scene: 1,
    };
    SceneSnapshot::new(identity, bodies, SceneLimits::default()).unwrap()
}

/// The ambient-occlusion passes, or none on a profile without them.
fn ao(profile: RenderProfile) -> &'static [&'static str] {
    if profile.ambient_occlusion() {
        &AO
    } else {
        &[]
    }
}

const PROFILES: [RenderProfile; 2] = [RenderProfile::Desktop, RenderProfile::Mobile];

#[test]
fn hover_selection_and_repeated_frames_redraw_only_the_cad_pass() {
    for profile in PROFILES {
        let mut host = Host::new(profile);
        host.expect("first frame", &[&CONTACT, ao(profile), &CAD]);
        host.yaw = 0.4;
        host.expect("orbit", &[ao(profile), &CAD]);
        for index in [0, 2] {
            host.hover(index);
            host.expect("hover", &[&CAD]);
        }
        let id = host.scene.bodies()[1].body_id();
        for selected in [true, false] {
            assert!(host.renderer.set_body_style(id, BodyStyle { selected }));
            host.expect("selection", &[&CAD]);
        }
    }
}

#[test]
fn preview_revisions_redraw_cached_passes_only_when_other_bodies_are_hidden() {
    for profile in PROFILES {
        let mut host = Host::new(profile);
        host.frame();
        host.preview(1, &[]);
        host.expect("preview beside every body", &[&CAD]);
        host.preview(2, &[0]);
        host.expect("first hidden body", &[&CONTACT, ao(profile), &CAD]);
        for generation in 3..6 {
            host.preview(generation, &[0]);
            host.expect("revision hiding the same body", &[&CAD]);
        }
        host.preview(6, &[2]);
        host.expect("another hidden body", &[&CONTACT, ao(profile), &CAD]);
        host.preview(7, &[0, 2]);
        host.expect("one more hidden body", &[&CONTACT, ao(profile), &CAD]);
        host.renderer.clear_preview().unwrap();
        host.expect("cancelled preview", &[&CONTACT, ao(profile), &CAD]);
    }
}

#[test]
fn section_target_and_theme_changes_redraw_what_they_feed() {
    for profile in PROFILES {
        let mut host = Host::new(profile);
        host.frame();
        let all: &[&[&str]] = &[&CONTACT, ao(profile), &CAD];

        host.set_section([0.0, 0.6, 0.8, 20.0]);
        host.expect("section on", all);
        host.set_section([0.0, 0.6, 0.8, 21.0]);
        host.expect("section moved", all);
        host.set_section([0.0; 4]);
        host.expect("section off", all);

        host.size = [400, 300];
        host.renderer.resize(host.size).unwrap();
        host.expect("resize", all);
        // The frame uniforms stay equal here, but the new textures hold nothing yet.
        host.renderer.resize_reclaiming(host.size).unwrap();
        host.expect("targets rebuilt at the same size", all);

        host.style.theme = Theme::Light;
        host.expect("theme", &[ao(profile), &CAD]);
    }
}

#[test]
fn scene_changes_redraw_the_cached_passes() {
    for profile in PROFILES {
        let mut host = Host::new(profile);
        host.frame();
        let all: &[&[&str]] = &[&CONTACT, ao(profile), &CAD];

        // Same ids and scene bounds, so only the uploaded geometry tells the frames apart.
        let bounds = host.scene.bounds().unwrap();
        let mut bodies = host.scene.bodies().to_vec();
        let moved = sphere_body([3.0, 0.0, 0.0], 18.0);
        bodies[1] = SceneBody::new(
            bodies[1].body_id(),
            2,
            Arc::from(moved.bytes()),
            Default::default(),
        )
        .unwrap();
        host.show(bodies);
        assert_eq!(host.scene.bounds(), Some(bounds));
        host.expect("one body rebuilt", all);

        host.show(host.scene.bodies()[1..].to_vec());
        host.expect("one body removed", all);

        let source = sphere_body([0.0; 3], 18.0);
        let ids = [(); 3].map(|()| BodyId::new());
        for (event, x, visible) in [
            ("occurrences", 0.0, true),
            ("one occurrence moved", 5.0, true),
            ("one occurrence hidden", 5.0, false),
        ] {
            let place = |index: usize, x, visible| {
                let path = OccurrencePath(vec![OccurrenceKey(index as u128 + 1)]);
                let model = onecad_scene::DMat4::from_translation(DVec3::new(x, 0.0, 25.0));
                source.instance(ids[index], path, model, visible).unwrap()
            };
            host.show(vec![
                place(0, -40.0, true),
                place(1, x, visible),
                place(2, 40.0, true),
            ]);
            host.expect(event, all);
        }
    }
}

#[test]
fn an_abandoned_frame_forgets_the_passes_it_never_ran() {
    for profile in PROFILES {
        let mut host = Host::new(profile);
        host.frame();
        // The moved camera and hidden body are encoded once, but that encoder never runs.
        host.yaw = 0.7;
        host.preview(1, &[1]);
        idle(&host.device, &mut host.renderer);
        let mut encoder = host.device.create_command_encoder(&Default::default());
        let view = host.view();
        host.renderer
            .encode(&mut encoder, &view, host.style)
            .unwrap();
        drop(encoder);
        host.renderer.abandon_frame(|| {}).unwrap();
        host.expect("abandoned frame", &[&CONTACT, ao(profile), &CAD]);
    }
}

#[test]
fn modes_without_studio_shading_never_claim_the_cached_passes() {
    for profile in PROFILES {
        let mut host = Host::new(profile);
        host.frame();
        let xray: &[&str] = &["Xray all surface layers"];
        for (mode, extra) in [(DisplayMode::Wireframe, &[][..]), (DisplayMode::Xray, xray)] {
            host.set_mode(mode);
            // Changed while no studio pass runs: the return to shading must notice both.
            host.yaw += 0.3;
            host.preview(
                host.renderer.latest_preview_generation.unwrap_or(0) + 1,
                &[1],
            );
            for _ in 0..2 {
                let labels: Vec<_> = host.frame().into_iter().map(|pass| pass.0).collect();
                assert_eq!(labels, [extra, &CAD].concat(), "{mode:?}");
            }
            host.set_mode(DisplayMode::ShadedEdges);
            host.expect("back to shading", &[&CONTACT, ao(profile), &CAD]);
        }
    }
}

#[test]
fn supersampling_adds_only_the_downsample_to_a_repeated_frame() {
    let mut host = Host::new(RenderProfile::Desktop);
    host.frame();
    let options = RenderOptions {
        ssaa: 2.0,
        ..Default::default()
    };
    host.renderer.set_options(options).unwrap();
    let downsample: &[&str] = &["CAD downsample"];
    for groups in [
        &[&CONTACT[..], &AO, &CAD, downsample][..],
        &[&CAD, downsample],
    ] {
        let labels: Vec<_> = host.frame().into_iter().map(|pass| pass.0).collect();
        assert_eq!(labels, groups.concat());
    }
}

#[test]
fn only_attachments_read_by_a_later_pass_are_stored() {
    use wgpu::StoreOp::{Discard, Store};
    for profile in PROFILES {
        let mut host = Host::new(profile);
        let mut passes = host.frame();
        host.set_section([0.0, 0.6, 0.8, 20.0]);
        passes.extend(host.frame());
        host.set_mode(DisplayMode::Xray);
        passes.extend(host.frame());
        let expected = |label: &str| match label {
            // Sampled by the contact and ambient-occlusion passes that follow. The unread
            // stencil stays stored too: discarding one aspect costs an extra wgpu pass.
            "contact height" | "depth/normal" => Some([Store; 2]),
            "CAD quality" | "Xray all surface layers" => Some([Discard; 2]),
            "postprocess" => None,
            other => panic!("unexpected pass {other}"),
        };
        for (label, store) in &passes {
            assert_eq!(*store, expected(label), "{label}");
        }
        let count = |name: &str| passes.iter().filter(|pass| pass.0 == name).count();
        assert_eq!(count("CAD quality"), 3);
        assert_eq!(count("Xray all surface layers"), 1);
    }
}

#[test]
fn mobile_builds_no_ambient_occlusion_or_supersampling_pipelines() {
    let built = |profile| {
        let mut host = Host::new(profile);
        assert_eq!(host.renderer.profile(), profile);
        let pipelines = PIPELINES.with(|pipelines| pipelines.take());
        // Neither frames nor thumbnails miss what was left out; a thumbnail brings its own.
        host.frame();
        let (device, queue) = (&host.device, &host.queue);
        assert!(host
            .renderer
            .snapshot_thumbnail(device, queue, [64, 64])
            .is_some());
        assert_eq!(
            PIPELINES.with(|pipelines| pipelines.take()),
            ["thumbnail blit"]
        );
        pipelines
    };
    let desktop = built(RenderProfile::Desktop);
    let mobile = built(RenderProfile::Mobile);
    assert_eq!([desktop.len(), mobile.len()], [39, 32]);
    let mut skipped = desktop;
    skipped.retain(|label| !mobile.contains(label));
    skipped.sort_unstable();
    assert_eq!(
        skipped,
        [
            "AO h",
            "AO v",
            "composition",
            "gtao",
            "prepass",
            "prepass section cap",
            "prepass section winding",
        ]
    );
}

#[test]
fn a_missing_pipeline_refuses_the_frame_before_recording_anything() {
    let mut host = Host::new(RenderProfile::Desktop);
    host.frame();
    let stats = host.renderer.frame_stats();
    let ao = host.renderer.pipelines.ao.take();
    host.yaw = 0.5;
    assert!(matches!(
        host.encode(),
        Err(RenderError::MissingPipeline("ambient occlusion"))
    ));
    assert_eq!(PASSES.with(|passes| passes.take()), []);
    assert_eq!(host.renderer.frame_stats(), stats);
    host.renderer.pipelines.ao = ao;
    host.expect("restored", &[&AO, &CAD]);

    host.renderer.pipelines.compose = None;
    host.renderer
        .set_options(RenderOptions {
            ssaa: 2.0,
            ..Default::default()
        })
        .unwrap();
    let error = host.encode().unwrap_err();
    assert!(matches!(error, RenderError::MissingPipeline("downsample")));
    assert!(!error.recoverable_target_refusal());
    assert_eq!(PASSES.with(|passes| passes.take()), []);
}
