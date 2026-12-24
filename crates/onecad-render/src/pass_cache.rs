//! Contact shadow and ambient occlusion keep their result between frames and are redrawn only
//! when an input changed. Both draw committed bodies only: a preview reaches them through the
//! bodies it hides, never through its own geometry.
use crate::{pipelines::AoPipelines, BodyId, FrameU, RenderError, Renderer};

/// Every input of the last encoded ambient-occlusion chain. The frame carries camera, viewport,
/// scene bounds, section and display options; the epoch stands for the uploaded geometry.
pub(crate) struct AoKey {
    frame: FrameU,
    bodies: Vec<BodyId>,
    epoch: u64,
}

/// Passes one frame needs besides the CAD pass, resolved before anything is uploaded or recorded.
pub(crate) struct FramePasses<'a> {
    pub contact: bool,
    pub ao: Option<&'a AoPipelines>,
    pub downsample: Option<&'a wgpu::RenderPipeline>,
}

impl Renderer {
    pub(crate) fn frame_passes(&self, normal: &FrameU) -> Result<FramePasses<'_>, RenderError> {
        let studio = self.options.display_mode.studio();
        let ao = studio && self.profile.ambient_occlusion() && !self.ao_is_current(normal);
        let downsample = self.options.ssaa != 1.0;
        let missing = RenderError::MissingPipeline;
        Ok(FramePasses {
            contact: studio && (self.contact_dirty || !self.shows_exactly(&self.contact_bodies)),
            ao: ao
                .then(|| {
                    self.pipelines
                        .ao
                        .as_ref()
                        .ok_or(missing("ambient occlusion"))
                })
                .transpose()?,
            downsample: downsample
                .then(|| self.pipelines.compose.as_ref().ok_or(missing("downsample")))
                .transpose()?,
        })
    }

    /// Record which results now match their inputs. Call only once the passes are in the
    /// encoder; `abandon_frame` and a target replacement forget them again.
    pub(crate) fn remember_passes(&mut self, contact: bool, ao: bool, normal: FrameU) {
        if contact {
            self.contact_bodies = self.visible_committed().map(|body| body.id).collect();
            self.contact_dirty = false;
        }
        if ao {
            self.ao_key = Some(AoKey {
                frame: normal,
                bodies: self.visible_committed().map(|body| body.id).collect(),
                epoch: self.geometry_epoch,
            });
        }
    }

    fn ao_is_current(&self, normal: &FrameU) -> bool {
        self.ao_key.as_ref().is_some_and(|key| {
            key.epoch == self.geometry_epoch
                && bytemuck::bytes_of(&key.frame) == bytemuck::bytes_of(normal)
                && self.shows_exactly(&key.bodies)
        })
    }

    fn shows_exactly(&self, bodies: &[BodyId]) -> bool {
        self.visible_committed()
            .map(|body| &body.id)
            .eq(bodies.iter())
    }
}
