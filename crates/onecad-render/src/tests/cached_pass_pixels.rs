//! A renderer that keeps its contact shadow and ambient occlusion shows the same bytes as one
//! that redraws both every frame, through a scripted session in every display mode.
use super::{analytic_fixture::sphere_body, quality_acceptance::idle, *};

const SIZE: [u32; 2] = [256, 192];
const OBLIQUE: [f32; 4] = [0.0, 0.6, 0.8, 22.0];
const FROM_BELOW: [f32; 4] = [0.0, 0.0, -1.0, -12.0];

struct Session<'a> {
    device: &'a wgpu::Device,
    queue: &'a wgpu::Queue,
    renderer: Renderer,
    scene: SceneSnapshot,
    /// Forget every kept pass result before each frame.
    uncached: bool,
    frames: Vec<Vec<u8>>,
}

fn device() -> (wgpu::Device, wgpu::Queue) {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&Default::default()))
        .expect("real GPU required");
    pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        required_features: required_device_features(adapter.features()),
        ..Default::default()
    }))
    .unwrap()
}

fn bodies() -> Vec<SceneBody> {
    [[-34.0, 0.0, 22.0], [0.0; 3], [30.0, 8.0, 24.0]]
        .map(|center| sphere_body(center, 20.0))
        .into()
}

fn scene(scene: u64, bodies: Vec<SceneBody>) -> SceneSnapshot {
    let identity = SceneIdentity { session: 72, scene };
    SceneSnapshot::new(identity, bodies, SceneLimits::default()).unwrap()
}

impl Session<'_> {
    fn shot(&mut self, yaw: f64) {
        self.prepare();
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let view = self.view(yaw);
        assert!(self
            .renderer
            .encode(&mut encoder, &view, RenderStyle::default())
            .unwrap());
        self.queue.submit([encoder.finish()]);
        self.renderer.after_submit(|| {}).unwrap();
        self.frames.push(self.read());
    }

    fn prepare(&mut self) {
        idle(self.device, &mut self.renderer);
        if self.uncached {
            self.renderer.contact_dirty = true;
            self.renderer.ao_key = None;
        }
    }

    fn view(&self, yaw: f64) -> ViewSnapshot {
        let [width, height] = self.renderer.size().map(f64::from);
        ViewSnapshot::new(
            self.scene.identity(),
            1,
            Camera {
                target: DVec3::new(0.0, 0.0, 10.0),
                offset: DVec3::new(120.0 * yaw.cos(), 120.0 * yaw.sin(), 70.0),
                ..Default::default()
            },
            Viewport {
                width,
                height,
                scale_factor: 1.0,
            },
        )
        .unwrap()
    }

    fn preview(&mut self, generation: u64, hidden: &[usize]) {
        idle(self.device, &mut self.renderer);
        let identity = PreviewIdentity {
            base: self.scene.identity(),
            generation,
        };
        let body = sphere_body([generation as f32 * 6.0, -12.0, 30.0], 17.0);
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
        idle(self.device, &mut self.renderer);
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

    fn read(&self) -> Vec<u8> {
        let [width, height] = self.renderer.size();
        let output = &self.renderer.targets.as_ref().unwrap()._output;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("cached pass comparison only"),
            size: u64::from(width * height * 4),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            output.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
            },
            output.size(),
        );
        self.queue.submit([encoder.finish()]);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, |result| result.unwrap());
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: None,
            })
            .unwrap();
        buffer.slice(..).get_mapped_range().unwrap().to_vec()
    }

    fn run(&mut self) {
        self.shot(0.5);
        self.shot(0.5);
        self.hover(0);
        self.shot(0.5);
        let selected = self.scene.bodies()[2].body_id();
        self.renderer
            .set_body_style(selected, BodyStyle { selected: true });
        self.shot(0.5);
        self.shot(1.1);
        for (generation, hidden) in [(1, &[0][..]), (2, &[0]), (3, &[1]), (4, &[])] {
            self.preview(generation, hidden);
            self.shot(1.1);
        }
        self.preview(5, &[0, 1]);
        self.shot(1.1);
        idle(self.device, &mut self.renderer);
        self.renderer.clear_preview().unwrap();
        self.shot(1.1);
        self.abandon(2.0);
        self.shot(2.0);
        self.renderer.resize([SIZE[0] + 64, SIZE[1] + 32]).unwrap();
        self.shot(2.0);
        idle(self.device, &mut self.renderer);
        self.renderer
            .resize_reclaiming(self.renderer.size())
            .unwrap();
        self.shot(2.0);
        let mut bodies = self.scene.bodies().to_vec();
        // Same id and scene bounds: the frame uniforms cannot reveal this change.
        let moved = sphere_body([5.0, 0.0, 0.0], 20.0);
        let id = bodies[1].body_id();
        bodies[1] = SceneBody::new(id, 2, Arc::from(moved.bytes()), Default::default()).unwrap();
        let rebuilt = scene(2, bodies.clone());
        assert_eq!(rebuilt.bounds(), self.scene.bounds());
        self.show(rebuilt);
        self.shot(2.0);
        self.show(scene(3, bodies[1..].to_vec()));
        self.shot(2.0);
    }

    fn show(&mut self, scene: SceneSnapshot) {
        idle(self.device, &mut self.renderer);
        self.renderer.replace_scene(&scene).unwrap();
        self.scene = scene;
    }

    fn abandon(&mut self, yaw: f64) {
        self.prepare();
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let view = self.view(yaw);
        self.renderer
            .encode(&mut encoder, &view, RenderStyle::default())
            .unwrap();
        drop(encoder);
        self.renderer.abandon_frame(|| {}).unwrap();
        idle(self.device, &mut self.renderer);
    }
}

fn session(
    (device, queue): &(wgpu::Device, wgpu::Queue),
    profile: RenderProfile,
    options: RenderOptions,
    bodies: &[SceneBody],
    uncached: bool,
) -> Vec<Vec<u8>> {
    let limits = RenderLimits::default();
    let mut renderer = Renderer::with_profile(device, queue, SIZE, limits, profile).unwrap();
    idle(device, &mut renderer);
    renderer.set_options(options).unwrap();
    let scene = scene(1, bodies.to_vec());
    renderer.replace_scene(&scene).unwrap();
    let mut session = Session {
        device,
        queue,
        renderer,
        scene,
        uncached,
        frames: Vec::new(),
    };
    session.run();
    session.frames
}

#[test]
#[ignore = "requires real GPU; run explicitly with ONECAD_REQUIRE_GPU=1"]
fn kept_contact_shadow_and_ambient_occlusion_match_redrawn_ones() {
    let gpu = device();
    let errors = gpu.0.push_error_scope(wgpu::ErrorFilter::Validation);
    let bodies = bodies();
    for profile in [RenderProfile::Desktop, RenderProfile::Mobile] {
        for section in [[0.0; 4], OBLIQUE, FROM_BELOW] {
            for display_mode in [
                DisplayMode::ShadedEdges,
                DisplayMode::Shaded,
                DisplayMode::Wireframe,
                DisplayMode::Xray,
            ] {
                let options = RenderOptions {
                    section,
                    display_mode,
                    ..Default::default()
                };
                let kept = session(&gpu, profile, options, &bodies, false);
                let redrawn = session(&gpu, profile, options, &bodies, true);
                assert_eq!(kept.len(), redrawn.len());
                for (step, (kept, redrawn)) in kept.iter().zip(&redrawn).enumerate() {
                    assert!(
                        kept == redrawn,
                        "{profile:?} {section:?} {display_mode:?} step {step}"
                    );
                }
                assert!(kept.windows(2).any(|pair| pair[0] != pair[1]));
            }
        }
    }
    let validation = pollster::block_on(errors.pop());
    assert!(validation.is_none(), "{validation:?}");
}
