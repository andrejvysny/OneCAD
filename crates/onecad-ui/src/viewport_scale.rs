//! The largest scene scale whose targets fit the GPU budget beside the scene. Caps never
//! move: what they refuse at full resolution is drawn smaller and composited up.
use super::{physical_size, replace_texture, scale_factor};
use crate::{app::App, viewport_updates::Update};
use onecad_render::{MIN_SCENE_SCALE, PreparationBudget, RenderError, RenderOptions};
use onecad_scene::Viewport;

/// Scene scale found by stepping down after refusals at one native viewport size. Kept while
/// that size and the document last, so the picture never flips between resolutions; the ceiling
/// a memory warning sets (`App::render_scale_limit`) is separate and holds at every size.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FittedScale {
    native: [u32; 2],
    limit: f64,
}

impl Default for FittedScale {
    fn default() -> Self {
        Self {
            native: [0, 0],
            limit: 1.0,
        }
    }
}

/// The viewport as laid out, before any scene scale.
#[derive(Clone, Copy)]
pub(crate) struct Canvas {
    rect: egui::Rect,
    pixels_per_point: f32,
}

impl Canvas {
    pub(crate) fn new(rect: egui::Rect, ctx: &egui::Context) -> Self {
        Self {
            rect,
            pixels_per_point: ctx.pixels_per_point(),
        }
    }

    /// Picking, the camera and egui overlays work in points, so only the scene image's
    /// resolution changes; it is composited up to the native rect.
    fn at(&self, scale_factor: f64) -> Viewport {
        Viewport {
            width: f64::from(self.rect.width()),
            height: f64::from(self.rect.height()),
            scale_factor,
        }
    }

    /// The viewport the scene is drawn for: native unless the render profile, a memory
    /// warning or the GPU budget lowers it.
    pub(crate) fn viewport(&self, app: &mut App) -> Viewport {
        let native = physical_size(self.at(f64::from(self.pixels_per_point)));
        if app.fitted_scale.native != native {
            app.fitted_scale = FittedScale { native, limit: 1.0 };
        }
        let limit = app.render_scale_limit.min(app.fitted_scale.limit);
        let profile = app.renderer.profile();
        let (factor, scale) = scale_factor(profile, limit, self.rect, self.pixels_per_point);
        app.scene_scale = scale;
        self.at(factor)
    }

    pub(crate) fn size(&self, app: &mut App) -> [u32; 2] {
        physical_size(self.viewport(app))
    }

    /// What a service may prepare: anything that fits beside the smallest targets this canvas
    /// can fall back to. The upload checks the real ones and makes the room.
    pub(crate) fn preparation_budget(&self, app: &App) -> PreparationBudget {
        let smallest = self.at(f64::from(self.pixels_per_point) * MIN_SCENE_SCALE);
        app.renderer
            .preparation_budget_beside(physical_size(smallest))
            .unwrap_or_else(|_| app.renderer.preparation_budget())
    }

    /// Runs `upload`, making room for it as long as smaller targets can help.
    pub(crate) fn admit(
        &self,
        app: &mut App,
        mut upload: impl FnMut(&mut App) -> Result<(), RenderError>,
    ) -> Result<Result<(), RenderError>, String> {
        let before = app.fitted_scale;
        loop {
            let error = match upload(app) {
                Ok(()) => return Ok(Ok(())),
                Err(error) => error,
            };
            if !self.make_room(app, &error)? {
                // Drawing smaller did not help, so it is not worth keeping.
                app.fitted_scale = before;
                return Ok(Err(error));
            }
        }
    }

    /// Shrinks the targets by one step for an upload they refused; `false` when that cannot
    /// help. The host's sampling and the CAD flight must be over.
    pub(crate) fn make_room(&self, app: &mut App, error: &RenderError) -> Result<bool, String> {
        if !error.eased_by_smaller_targets() || !app.renderer.has_targets() {
            return Ok(false);
        }
        if drop_supersampling(app) {
            return Ok(true);
        }
        let pixels = |[width, height]: [u32; 2]| u64::from(width) * u64::from(height);
        while pixels(self.size(app)) >= pixels(app.renderer.size()) {
            if !lower(app) {
                return Ok(false);
            }
        }
        Ok(matches!(self.resize(app)?, Update::Ready))
    }

    /// Gives the renderer targets for this canvas, at the largest scale that fits.
    pub(crate) fn resize(&self, app: &mut App) -> Result<Update, String> {
        let mut restored = false;
        loop {
            let size = self.size(app);
            match &app.resize_refusal {
                Some((refused, _)) if *refused == size => return Ok(Update::Refused),
                None if app.renderer.size() == size && app.renderer.has_targets() => {
                    return Ok(Update::Ready);
                }
                _ => {}
            }
            let error = match replace_targets(app, size) {
                Ok(()) => {
                    app.resize_refusal = None;
                    if !std::mem::replace(&mut restored, true) {
                        restore_supersampling(app);
                    }
                    if !app.renderer.has_targets() {
                        continue;
                    }
                    replace_texture(app);
                    return Ok(Update::Ready);
                }
                Err(error) => error,
            };
            if !error.recoverable_target_refusal() {
                return Err(error.to_string());
            }
            if error.eased_by_smaller_targets() && (drop_supersampling(app) || lower(app)) {
                continue;
            }
            app.resize_refusal = Some((size, error.to_string()));
            app.doc.view = None;
            return Ok(Update::Refused);
        }
    }
}

fn replace_targets(app: &mut App, size: [u32; 2]) -> Result<(), RenderError> {
    app.renderer.resize(size).or_else(|error| {
        if error.recoverable_target_refusal() {
            app.renderer.resize_reclaiming(size)
        } else {
            Err(error)
        }
    })
}

/// One scene scale step down for this native size; `false` at the minimum.
fn lower(app: &mut App) -> bool {
    let Some(limit) = app.renderer.profile().lower_scale(app.scene_scale) else {
        return false;
    };
    app.fitted_scale.limit = limit;
    true
}

/// Supersampling given up in a larger viewport comes back with a size that has room for it.
fn restore_supersampling(app: &mut App) {
    let drawn = *app.renderer.options();
    let choice = &app.doc.display_options;
    let options = RenderOptions {
        ssaa: choice.wanted().ssaa,
        ..drawn
    };
    if options.ssaa <= drawn.ssaa
        || choice.pending()
        || app.fitted_scale.limit < 1.0
        || !app.renderer.profile().supersampling()
    {
        return;
    }
    let restored = app
        .renderer
        .set_options(options)
        .or_else(|_| app.renderer.set_options_reclaiming(options));
    if restored.is_ok() {
        app.doc.display_options.reapply();
    }
}

/// Supersampling costs more than any scale step and gives less, so it goes first, as when it
/// is refused on its own. The document keeps the choice.
fn drop_supersampling(app: &mut App) -> bool {
    let options = *app.renderer.options();
    if options.ssaa <= 1.0 {
        return false;
    }
    // Else the renderer still shows another document's choice.
    if crate::viewport_options::shown(app).ssaa > 1.0 {
        app.doc.display_options.downgrade();
    }
    let dropped = app.renderer.set_options_reclaiming(RenderOptions {
        ssaa: 1.0,
        ..options
    });
    replace_texture(app);
    if dropped.is_err() {
        // Ask again with the next frame's options.
        let wanted = *app.doc.display_options.wanted();
        app.doc.display_options.choose(wanted);
    }
    dropped.is_ok()
}
