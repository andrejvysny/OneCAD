use crate::{limits, MemoryEstimate, PreparationBudget, RenderError, RenderOptions, Renderer};

pub(crate) struct RetainedOutput {
    pub _texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub bytes: u64,
    pub size: [u32; 2],
}

impl RenderError {
    pub fn recoverable_target_refusal(&self) -> bool {
        matches!(self, Self::Budget(_) | Self::Allocation(_))
    }
    /// Whether the refusal counted the targets, so that smaller ones can make room. Other
    /// budgets (body count, upload staging, section winding) refuse at every scene scale.
    pub fn eased_by_smaller_targets(&self) -> bool {
        matches!(
            self,
            Self::Allocation(_)
                | Self::Budget(limits::GPU_OVERLAP | limits::TOTAL_OVERLAP | limits::DIMENSION)
        )
    }
}

impl Renderer {
    /// `preparation_budget` for a host that shrinks its targets to `smallest` when a scene
    /// does not fit beside the current ones. Upload still checks the targets it finds.
    pub fn preparation_budget_beside(
        &self,
        smallest: [u32; 2],
    ) -> Result<PreparationBudget, RenderError> {
        let options = RenderOptions {
            ssaa: 1.0,
            ..self.options
        };
        let bytes = limits::quality_target_bytes(smallest, options, self.profile)?;
        let mut budget = self.preparation_budget();
        budget.resident.target_bytes = budget.resident.target_bytes.min(bytes);
        Ok(budget)
    }

    /// Retry a target replacement after ALL host sampling and CAD fences have drained.
    /// Retains the previous output image, but retires intermediate attachments before
    /// allocating. A failed retry leaves that image available; no new capture is drawable.
    pub fn resize_reclaiming(&mut self, size: [u32; 2]) -> Result<(), RenderError> {
        self.require_idle()?;
        self.reclaim_targets(size, self.options)?;
        self.replace_targets(size, self.options)
    }

    /// Same retirement contract as `resize_reclaiming`; options publish only on success.
    pub fn set_options_reclaiming(&mut self, options: RenderOptions) -> Result<(), RenderError> {
        self.validate_options(options)?;
        if options.section != self.options.section {
            return Err(RenderError::CaptureMismatch);
        }
        self.require_idle()?;
        let size = self.size;
        self.reclaim_targets(size, options)?;
        self.replace_targets(size, options)?;
        self.options = options;
        Ok(())
    }

    fn reclaim_targets(
        &mut self,
        size: [u32; 2],
        options: RenderOptions,
    ) -> Result<(), RenderError> {
        self.limits
            .validate_size(options.render_size(size)?, &self.device)?;
        let bytes = self.retained_output.as_ref().map_or_else(
            || {
                if self.targets.is_some() {
                    u64::from(self.size[0]) * u64::from(self.size[1]) * 4
                } else {
                    0
                }
            },
            |output| output.bytes,
        );
        let next = MemoryEstimate {
            target_bytes: limits::quality_target_bytes(size, options, self.profile)?,
            cpu_prepared_bytes: 0,
            upload_bytes: 0,
            ..self.estimate
        };
        self.limits.check(
            next,
            MemoryEstimate {
                target_bytes: bytes,
                ..Default::default()
            },
        )?;
        if let Some(targets) = self.targets.take() {
            self.retained_output = Some(RetainedOutput {
                _texture: targets._output,
                view: targets.output_view,
                bytes,
                size: self.size,
            });
            self.estimate.target_bytes = bytes;
        }
        Ok(())
    }
}
