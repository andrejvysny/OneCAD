//! Off-thread section preparation keeps the last drawable publication intact.
use crate::{app::App, bridge::Display, viewport::scale::Canvas};
use onecad_render::{
    DisplayMode, PreparationBudget, PreparedScene, PreparedSectionContours, PreviewIdentity,
    RenderError, RenderOptions, SectionContourKey, SectionContourWorker,
};
use onecad_scene::{SceneIdentity, SceneSnapshot};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// Whether the renderer holds what the document asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Update {
    Ready,
    /// Work is on its way; ask again after this delay and draw nothing until then.
    Waiting(Duration),
    /// The ledger has no room for a section, maybe for long. Ask again after this delay; what
    /// the renderer holds keeps following the camera and the window size meanwhile.
    Deferred(Duration),
    /// Nothing changes until the scene, the size, the options or the document does.
    Refused,
}

/// How soon to look again for a worker's result or a finished GPU pass.
pub(crate) const NEXT_FRAME: Duration = Duration::from_millis(16);

#[derive(Clone, Debug)]
pub struct Source {
    pub scene: Arc<SceneSnapshot>,
    pub lease: Arc<crate::budget::Lease>,
}

pub(crate) struct Preview {
    pub prepared: PreparedScene,
    pub source: Source,
    pub suppressed: Vec<onecad_scene::BodyId>,
}

struct Job {
    worker: Arc<SectionContourWorker>,
    active: Arc<Mutex<Option<SectionContourKey>>>,
    key: Option<SectionContourKey>,
    ready: Option<PreparedSectionContours>,
    error: Option<String>,
    reservation: Option<Arc<crate::budget::Lease>>,
    /// Reservations the ledger refused for one section, one after another.
    refused: Option<(SectionContourKey, u32)>,
}

impl Job {
    fn new(
        worker: Arc<SectionContourWorker>,
        active: Arc<Mutex<Option<SectionContourKey>>>,
    ) -> Self {
        Self {
            worker,
            active,
            key: None,
            ready: None,
            error: None,
            reservation: None,
            refused: None,
        }
    }

    /// `Ready` once `ready` holds the contours. An error is final for this scene, preview and
    /// plane.
    fn prepare(
        &mut self,
        source: Source,
        preview: Option<PreviewIdentity>,
        budget: PreparationBudget,
        section: [f32; 4],
        host: &Arc<crate::budget::HostBudget>,
    ) -> Result<Update, String> {
        let key = SectionContourKey {
            scene: source.scene.identity(),
            preview,
            section: section.map(f32::to_bits),
        };
        if self.key == Some(key) && self.ready.is_some() {
            return Ok(Update::Ready);
        }
        let current = *self
            .active
            .lock()
            .map_err(|_| "section scheduling poisoned")?;
        if self.key != Some(key) || (current != Some(key) && self.error.is_none()) {
            self.cancel();
            let Ok(reservation) = host.reserve_kind(
                crate::budget::MAX_PREPARED_BYTES as usize,
                crate::budget::Kind::Contour,
            ) else {
                // Says nothing about the section: the ledger is busy with something else.
                let refused = self.refused.filter(|(refused, _)| *refused == key);
                let refusals = refused.map_or(0, |(_, count)| count);
                self.refused = Some((key, refusals.saturating_add(1)));
                return Ok(Update::Deferred(crate::budget::retry_delay(refusals)));
            };
            self.refused = None;
            self.key = Some(key);
            let reservation = Arc::new(reservation);
            if let Err(error) = self.worker.submit_retained(
                source.scene,
                preview,
                budget,
                section,
                Arc::new((source.lease, reservation.clone())),
            ) {
                self.error = Some(error.to_string());
            }
            self.reservation = Some(reservation);
            *self
                .active
                .lock()
                .map_err(|_| "section scheduling poisoned")? = Some(key);
        }
        if let Some(result) = self.worker.poll(key) {
            match result {
                Ok(contours) => self.ready = Some(contours),
                Err(error) => self.error = Some(error.to_string()),
            }
        }
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        Ok(match self.ready {
            Some(_) => Update::Ready,
            None => Update::Waiting(NEXT_FRAME),
        })
    }

    fn cancel(&mut self) {
        self.worker.cancel();
        self.key = None;
        self.ready = None;
        self.error = None;
        self.reservation = None;
        if let Ok(mut active) = self.active.lock() {
            *active = None;
        }
    }
}

pub(crate) struct Sections {
    committed: Job,
    preview: Job,
    retained_preview: Option<(PreviewIdentity, Source)>,
    refused_scene: Option<RefusedScene>,
}

/// A committed scene the renderer has no room for at any scale of this size. It stays
/// prepared, so a change that may help can try it again.
struct RefusedScene {
    scene: SceneIdentity,
    size: [u32; 2],
    error: String,
}

impl Sections {
    pub fn new() -> Result<Self, String> {
        let worker = Arc::new(SectionContourWorker::new().map_err(|error| error.to_string())?);
        let active = Arc::new(Mutex::new(None));
        Ok(Self {
            committed: Job::new(worker.clone(), active.clone()),
            preview: Job::new(worker, active),
            retained_preview: None,
            refused_scene: None,
        })
    }

    pub fn cancel(&mut self) {
        self.cancel_jobs();
        self.retained_preview = None;
        self.refused_scene = None;
    }

    /// No section is waited for any more.
    fn cancel_jobs(&mut self) {
        for job in [&mut self.committed, &mut self.preview] {
            job.cancel();
            job.refused = None;
        }
    }

    pub fn cancel_preview(&mut self) {
        self.preview.cancel();
    }
}

fn committed_source(display: &Display) -> Source {
    Source {
        scene: display.scene.clone(),
        lease: display._lease.clone(),
    }
}

fn sectioned(section: [f32; 4]) -> bool {
    section[..3].iter().any(|value| *value != 0.0)
}

/// Why the shown document's scene is not displayed, once that is final.
pub(crate) fn refused_scene(app: &App) -> Option<&str> {
    let shown = app.doc.display.as_ref()?.scene.identity();
    let refused = app.doc.sections.refused_scene.as_ref();
    refused
        .filter(|refused| refused.scene == shown)
        .map(|refused| refused.error.as_str())
}

/// Replaces what differs from the wanted scene, preview, options and size. Called only when
/// something does, after CAD completion and the host sampling fence have drained; a camera
/// or highlight redraw keeps every resource and needs only CAD completion.
pub(crate) fn apply(app: &mut App, display: &Display, canvas: Canvas) -> Result<Update, String> {
    if display
        .scene
        .bodies()
        .iter()
        .any(|body| body.occurrence_path().is_some())
    {
        let mut options = *app.doc.display_options.wanted();
        if sectioned(options.section) {
            options.section = [0.0; 4];
            app.doc.display_options.choose(options);
            app.doc.status = "Section views are unavailable for occurrences".into();
        }
    }
    clear_foreign_section(app, display)?;
    if app.renderer.scene_identity() != Some(display.scene.identity()) {
        if app.doc.display_options.pending() && !sectioned(app.doc.display_options.wanted().section)
        {
            apply_options(app, display, canvas)?;
        }
        let scene = replace_scene(app, display, canvas)?;
        if scene != Update::Ready {
            return Ok(scene);
        }
    }
    if app.doc.clear_preview {
        clear_preview(app)?;
    }
    let update = match replace_preview(app, display, canvas)? {
        Update::Ready => apply_options(app, display, canvas)?,
        wait => wait,
    };
    if !matches!(update, Update::Ready | Update::Deferred(_)) {
        return Ok(update);
    }
    Ok(match canvas.resize(app)? {
        Update::Ready => update,
        refused => refused,
    })
}

/// A section left by another document must neither clip this one nor be prepared for it.
fn clear_foreign_section(app: &mut App, display: &Display) -> Result<(), String> {
    let foreign = app
        .renderer
        .scene_identity()
        .is_some_and(|scene| scene.session != display.scene.identity().session);
    let options = *app.renderer.options();
    if foreign && sectioned(options.section) {
        app.renderer
            .set_options(RenderOptions {
                section: [0.0; 4],
                ..options
            })
            .map_err(|error| error.to_string())?;
        app.doc.display_options.reapply();
    }
    Ok(())
}

/// Retire cancelled preview payloads even when occlusion suppresses viewport drawing.
pub(crate) fn retire_cancelled_preview(app: &mut App, ctx: &egui::Context) -> Result<(), String> {
    if app.parked || !app.doc.clear_preview {
        return Ok(());
    }
    if !app
        .renderer
        .poll_idle()
        .map_err(|error| error.to_string())?
        || !app.sampling_done.load(std::sync::atomic::Ordering::Acquire)
    {
        ctx.request_repaint_after(NEXT_FRAME);
        return Ok(());
    }
    clear_preview(app)
}
fn clear_preview(app: &mut App) -> Result<(), String> {
    app.renderer
        .clear_preview()
        .map_err(|error| error.to_string())?;
    app.doc.sections.preview.cancel();
    app.doc.sections.retained_preview = None;
    app.doc.clear_preview = false;
    app.draw_dirty = true;
    Ok(())
}

/// Contours of the drawn section for geometry about to be replaced.
enum Contours {
    /// `None` without a section.
    Ready(Option<PreparedSectionContours>),
    Pending(Update),
}

fn contours(
    app: &mut App,
    source: Source,
    preview: Option<PreviewIdentity>,
    canvas: Canvas,
) -> Result<Contours, String> {
    let section = app.renderer.options().section;
    if !sectioned(section) {
        return Ok(Contours::Ready(None));
    }
    let budget = canvas.preparation_budget(app);
    let job = match preview {
        Some(_) => &mut app.doc.sections.preview,
        None => &mut app.doc.sections.committed,
    };
    let host = &app.doc.bridge.shared.host_budget;
    match job.prepare(source, preview, budget, section, host) {
        Ok(Update::Ready) => Ok(Contours::Ready(job.ready.take())),
        Ok(pending) => {
            if !waits_for_memory(app, pending) {
                give_up_section(app, NO_MEMORY)?;
                return Ok(Contours::Ready(None));
            }
            Ok(Contours::Pending(pending))
        }
        Err(error) => {
            give_up_section(app, &error)?;
            Ok(Contours::Ready(None))
        }
    }
}

const NO_MEMORY: &str = "no memory is free for it";
const SECTION_WAITS: &str = "The section waits until memory is free";

/// Says why a deferred section is missing; `false` when it is not worth waiting for any more.
/// Nothing of a document just switched to is shown before its own section, so a ledger that
/// stays full must not hide that document.
fn waits_for_memory(app: &mut App, pending: Update) -> bool {
    let Update::Deferred(delay) = pending else {
        return true;
    };
    if delay == crate::budget::retry_delay(0) {
        app.doc.status = SECTION_WAITS.into();
    }
    !(app.doc.awaiting_scene && delay == crate::budget::retry_delay(u32::MAX))
}

fn waited_for_memory(app: &mut App) {
    if app.doc.status == SECTION_WAITS {
        app.doc.status.clear();
    }
}

/// A section that cannot be drawn is given up, since picking must follow what is on screen.
/// Another plane that is already asked for stays wanted.
fn give_up_section(app: &mut App, error: &str) -> Result<(), String> {
    app.doc.status = format!("Section switched off: {error}");
    app.doc.sections.cancel_jobs();
    let drawn = *app.renderer.options();
    app.renderer
        .set_options(RenderOptions {
            section: [0.0; 4],
            ..drawn
        })
        .map_err(|error| error.to_string())?;
    let wanted = *app.doc.display_options.wanted();
    if wanted.section == drawn.section {
        app.doc.display_options.choose(RenderOptions {
            section: [0.0; 4],
            ..wanted
        });
    }
    Ok(())
}

fn replace_scene(app: &mut App, display: &Display, canvas: Canvas) -> Result<Update, String> {
    let scene = display.scene.identity();
    let size = canvas.size(app);
    let refused = app.doc.sections.refused_scene.as_ref();
    if refused.is_some_and(|refused| refused.scene == scene && refused.size == size) {
        return Ok(Update::Refused);
    }
    let contours = match contours(app, committed_source(display), None, canvas)? {
        Contours::Ready(contours) => contours,
        Contours::Pending(pending) => return Ok(pending),
    };
    let mut slot = display
        .prepared
        .lock()
        .map_err(|_| "scene handoff poisoned")?;
    let prepared = slot.as_ref().ok_or("prepared scene already consumed")?;
    if let Some(contours) = contours {
        let result = app
            .renderer
            .replace_prepared_scene_with_section_contours(prepared.clone(), contours);
        match result {
            Ok(()) => {
                *slot = None;
                scene_replaced(app, scene);
                return Ok(Update::Ready);
            }
            Err(error) if canvas.make_room(app, &error)? => {
                // The contours went with the refused upload; prepare them again.
                app.doc.sections.committed.cancel();
                return Ok(Update::Waiting(NEXT_FRAME));
            }
            Err(error) => give_up_section(app, &error.to_string())?,
        }
    }
    let result = canvas.admit(app, |app| {
        app.renderer.replace_prepared_scene(prepared.clone())
    })?;
    if let Err(error) = result {
        let error = error.to_string();
        app.doc.status = format!("Scene display: {error}");
        app.doc.sections.refused_scene = Some(RefusedScene { scene, size, error });
        return Ok(Update::Refused);
    }
    *slot = None;
    scene_replaced(app, scene);
    Ok(Update::Ready)
}

fn scene_replaced(app: &mut App, scene: SceneIdentity) {
    waited_for_memory(app);
    app.doc.sections.refused_scene = None;
    app.doc.sections.cancel_jobs();
    app.doc.clear_preview = true;
    app.doc.topology.invalidate(scene);
}

fn replace_preview(app: &mut App, display: &Display, canvas: Canvas) -> Result<Update, String> {
    let Some((tag, preview)) = app.doc.pending_preview.take() else {
        return Ok(Update::Ready);
    };
    if tag.context.scene != display.scene.identity()
        || app.doc.interaction.context.as_ref() != Some(&tag.context)
        || !app
            .doc
            .interaction
            .tool
            .as_ref()
            .is_some_and(|tool| tool.displays_preview(&tag))
    {
        app.doc.sections.preview.cancel();
        return Ok(Update::Ready);
    }
    let identity = PreviewIdentity {
        base: tag.context.scene,
        generation: tag.sequence,
    };
    let contours = match contours(app, preview.source.clone(), Some(identity), canvas)? {
        Contours::Ready(contours) => contours,
        Contours::Pending(pending) => {
            app.doc.pending_preview = Some((tag, preview));
            return Ok(pending);
        }
    };
    let session = tag.context.scene.session;
    let metadata = [tag.sequence, tag.context.scene.scene, tag.gesture];
    let upload =
        crate::performance::span(crate::performance::Stage::PreviewUpload, session, metadata);
    let result = upload_preview(app, identity, &preview.prepared, contours, canvas)?;
    drop(upload);
    let result = match result {
        Some(result) => result.and_then(|()| {
            app.renderer
                .suppress_preview_bodies(identity, &preview.suppressed)
        }),
        None => {
            // Draws the emptied targets meanwhile; the frame after that comes back here.
            app.doc.pending_preview = Some((tag, preview));
            return Ok(Update::Ready);
        }
    };
    match result {
        Ok(()) => {
            crate::performance::record(
                crate::performance::Stage::PreviewDisplayed,
                session,
                metadata,
            );
            app.doc.sections.retained_preview = Some((identity, preview.source));
            waited_for_memory(app);
        }
        Err(error) => app.doc.status = format!("Preview display: {error}"),
    }
    app.doc.sections.preview.cancel();
    Ok(Update::Ready)
}

/// `None` when room was made but the section contours must be prepared again first.
fn upload_preview(
    app: &mut App,
    identity: PreviewIdentity,
    prepared: &PreparedScene,
    contours: Option<PreparedSectionContours>,
    canvas: Canvas,
) -> Result<Option<Result<(), RenderError>>, String> {
    if let Some(contours) = contours {
        let result = app.renderer.replace_prepared_preview_with_section_contours(
            identity,
            prepared.clone(),
            contours,
        );
        match result {
            Ok(()) => return Ok(Some(Ok(()))),
            Err(error) if canvas.make_room(app, &error)? => {
                app.doc.sections.preview.cancel();
                return Ok(None);
            }
            Err(error) => give_up_section(app, &error.to_string())?,
        }
    }
    let result = canvas.admit(app, |app| {
        app.renderer
            .replace_prepared_preview(identity, prepared.clone())
    })?;
    Ok(Some(result))
}

fn apply_options(app: &mut App, display: &Display, canvas: Canvas) -> Result<Update, String> {
    if !app.doc.display_options.pending() {
        return Ok(Update::Ready);
    }
    let options = crate::viewport_options::shown(app);
    let changed_section = options.section != app.renderer.options().section;
    let result = if sectioned(options.section) {
        match prepare_options(app, display, options.section, canvas) {
            Ok(Update::Ready) => {}
            Ok(pending) if waits_for_memory(app, pending) => return Ok(pending),
            Ok(_) => {
                refuse_options(app, NO_MEMORY, false);
                return Ok(Update::Ready);
            }
            Err(error) => {
                refuse_options(app, &error, false);
                return Ok(Update::Ready);
            }
        }
        let contours = app
            .doc
            .sections
            .committed
            .ready
            .take()
            .ok_or("missing section contours")?;
        app.renderer.set_options_with_section_contours(
            options,
            contours,
            app.doc.sections.preview.ready.take(),
        )
    } else {
        app.renderer.set_options(options).or_else(|error| {
            if error.recoverable_target_refusal() && !changed_section {
                app.renderer.set_options_reclaiming(options)
            } else {
                Err(error)
            }
        })
    };
    let error = match result {
        Ok(()) => {
            app.doc.display_options.settled();
            app.doc.sections.cancel_jobs();
            waited_for_memory(app);
            app.doc.sections.refused_scene = None;
            app.resize_refusal = None;
            crate::viewport::replace_texture(app);
            section_changed(app, options.section);
            return Ok(Update::Ready);
        }
        Err(error) => error,
    };
    let recoverable = error.recoverable_target_refusal();
    // A better quality is given up first, then resolution, and only then the section.
    let drawn = app.renderer.options();
    let better = options.ssaa > drawn.ssaa
        || (options.display_mode == DisplayMode::Xray && drawn.display_mode != DisplayMode::Xray);
    if !(recoverable && better) && canvas.make_room(app, &error)? {
        // The options stay pending; the drawn ones fill the new targets meanwhile.
        app.doc.sections.cancel_jobs();
        return Ok(Update::Ready);
    }
    let error = error.to_string();
    if !app.renderer.has_targets() && recoverable {
        app.resize_refusal = Some((app.renderer.size(), error.clone()));
        app.doc.view = None;
    }
    refuse_options(app, &error, recoverable);
    Ok(Update::Ready)
}

/// Sectioned geometry is not pickable: when this document's own section changes, drop its
/// model picks and keep rows. Switching documents changes only what the renderer holds.
fn section_changed(app: &mut App, section: [f32; 4]) {
    if app.doc.display_options.picked_section == section {
        return;
    }
    app.doc.display_options.picked_section = section;
    crate::item_selection::retain(app, |item| {
        matches!(
            item,
            onecad_interaction::selection_set::SelectionItem::Feature(_)
                | onecad_interaction::selection_set::SelectionItem::Sketch(_)
        )
    });
    app.doc.interaction.selection = None;
}

/// The options could not be shown. A refused quality stays this document's choice and is
/// asked for one step lower; a section that cannot be drawn is given up, since picking must
/// follow what is on screen.
fn refuse_options(app: &mut App, error: &str, recoverable: bool) {
    app.doc.status = format!("Display: {error}");
    app.doc.sections.committed.cancel();
    app.doc.sections.preview.cancel();
    if !(recoverable && app.doc.display_options.downgrade()) {
        let drawn = app.renderer.options().section;
        let options = RenderOptions {
            section: drawn,
            ..*app.doc.display_options.wanted()
        };
        let given_up = options != *app.doc.display_options.wanted();
        app.doc.display_options.choose(options);
        // Without a section left to prepare, the rest of the choice can still apply.
        if !given_up || sectioned(drawn) {
            app.doc.display_options.settled();
        }
    }
    app.draw_dirty = true;
    app.doc.bridge.shared.context.request_repaint();
}

/// `Ready` once the contours of `section` are.
fn prepare_options(
    app: &mut App,
    display: &Display,
    section: [f32; 4],
    canvas: Canvas,
) -> Result<Update, String> {
    let budget = canvas
        .preparation_budget(app)
        .limit_cpu_prepared_bytes(crate::budget::MAX_PREPARED_BYTES);
    let committed = app.doc.sections.committed.prepare(
        committed_source(display),
        None,
        budget,
        section,
        &app.doc.bridge.shared.host_budget,
    )?;
    if committed != Update::Ready {
        return Ok(committed);
    }
    let retained = app
        .doc
        .sections
        .committed
        .ready
        .as_ref()
        .map_or(0, |ready| ready.cpu_bytes());
    let budget =
        budget.limit_cpu_prepared_bytes(crate::budget::MAX_PREPARED_BYTES.saturating_sub(retained));
    match &app.doc.sections.retained_preview {
        Some((identity, source)) => app.doc.sections.preview.prepare(
            source.clone(),
            Some(*identity),
            budget,
            section,
            &app.doc.bridge.shared.host_budget,
        ),
        None => Ok(Update::Ready),
    }
}

#[cfg(all(test, feature = "desktop"))]
#[path = "viewport_refusal_tests.rs"]
mod refusal_tests;
