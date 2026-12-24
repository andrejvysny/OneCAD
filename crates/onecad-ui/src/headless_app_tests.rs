//! The real `App` over wgpu's no-op device: document, tab and input state on hosts without
//! a GPU. Opening a document needs the geometry worker, as in the rest of this suite;
//! nothing drawn here is evidence of appearance.
use crate::{app::App, qa::QaPaths};
use std::sync::Arc;

pub(crate) struct Headless {
    pub app: App,
    pub ctx: egui::Context,
    pub size: egui::Vec2,
    pub dialogs: Arc<Dialogs>,
    _root: tempfile::TempDir,
}

impl Headless {
    /// An app on Desktop's render profile with one new, empty document.
    pub(crate) fn with_document() -> Self {
        Self::with_document_on(onecad_render::RenderProfile::Desktop)
    }

    pub(crate) fn with_document_on(profile: onecad_render::RenderProfile) -> Self {
        let mut host = app(profile);
        // Refreshes of all apps in a process queue up, so this one's could end, and wake the
        // UI, in the middle of any test that counts frames.
        host.app.ui.extensions.native.attempted = true;
        // The startup request ends without a document; only then can one be made.
        host.until("startup", |app| !app.doc.status.starts_with("Opening"));
        host.new_document();
        host
    }

    /// Opens a new document, in its own tab once one is already open.
    pub(crate) fn new_document(&mut self) {
        let session = |app: &App| {
            let state = app.doc.document_state.as_ref();
            state.map(|state| state.runtime_session.clone())
        };
        let before = session(&self.app);
        self.app
            .document_request(crate::document_flow::Request::New);
        self.until("a new document", |app| {
            app.document_open()
                && session(app) != before
                && !app.busy()
                && app.doc.display.is_some()
        });
    }

    /// One host frame, as eframe drives it.
    pub(crate) fn frame(&mut self, events: Vec<egui::Event>) -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.size)),
            focused: true,
            events,
            ..Default::default()
        };
        let mut output = self.app.frame(&self.ctx, raw);
        output.textures_delta.clear();
        output
    }

    /// Every text painted by a frame without input.
    pub(crate) fn texts(&mut self) -> Vec<String> {
        fn collect(shape: &egui::Shape, texts: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => texts.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, texts)),
                _ => {}
            }
        }
        let output = self.frame(vec![]);
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            collect(&clipped.shape, &mut texts);
        }
        texts
    }

    /// Frames until `done`, which must happen within ten seconds.
    pub(crate) fn until(&mut self, what: &str, done: impl Fn(&App) -> bool) {
        let start = std::time::Instant::now();
        while !done(&self.app) {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(10),
                "no {what}: {}",
                self.app.doc.status
            );
            self.frame(vec![]);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
}

/// Answers each file dialog with the path queued in it, else cancels.
#[derive(Default)]
pub(crate) struct Dialogs(pub std::sync::Mutex<Option<String>>);

#[async_trait::async_trait]
impl onecad_app::host::DialogPort for Dialogs {
    async fn pick(&self, _request: onecad_app::host::FileDialog) -> Vec<String> {
        self.0.lock().unwrap().take().into_iter().collect()
    }
}

pub(crate) fn app(profile: onecad_render::RenderProfile) -> Headless {
    let root = tempfile::tempdir().unwrap();
    let paths = QaPaths::from_args(
        ["--qa-root".into(), root.path().join("qa").into_os_string()].into_iter(),
    )
    .unwrap();
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    let instance = wgpu::Instance::new(descriptor);
    let mut configuration = crate::viewport_gpu_configuration();
    if let egui_wgpu::WgpuSetup::CreateNew(setup) = &mut configuration.wgpu_setup {
        setup.instance_descriptor.backends = wgpu::Backends::NOOP;
    }
    let gpu = block_on(egui_wgpu::RenderState::create(
        &configuration,
        &instance,
        None,
        Default::default(),
    ))
    .unwrap();
    assert_eq!(gpu.adapter.get_info().backend, wgpu::Backend::Noop);
    let ctx = egui::Context::default();
    let dialogs = Arc::new(Dialogs::default());
    let app = App::new_with(
        &ctx,
        gpu,
        paths,
        dialogs.clone(),
        onecad_app::worker::WorkerBackend::default(),
        profile,
    )
    .unwrap();
    Headless {
        app,
        ctx,
        size: egui::vec2(1200.0, 800.0),
        dialogs,
        _root: root,
    }
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}
